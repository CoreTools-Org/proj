// per-project timing history: the last runs of each task, for ETA estimates, sparklines and cache hit rates

use crate::config;
use serde::{Deserialize, Serialize};
use std::{
    io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub const FILE: &str = "runs.json";
pub const RUNS_PER_TASK: usize = 10;
pub const TASKS_MAX: usize = 100;
// the least successful runs before an ETA is shown
pub const ETA_MIN_RUNS: usize = 2;
const FILE_MAX: u64 = 4 << 20;
const KEY_MAX: usize = 300;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Run {
    pub ms: u64,
    #[serde(default)]
    pub units: u64,
    pub ok: bool,
    #[serde(default)]
    pub cache_hits: u64,
    #[serde(default)]
    pub cache_misses: u64,
    pub ts: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Entry {
    key: String,
    runs: Vec<Run>,
}

#[derive(Serialize, Deserialize)]
struct Doc {
    version: u32,
    tasks: Vec<Entry>,
}

#[derive(Clone, Debug, Default)]
pub struct History {
    dir: Option<PathBuf>,
    tasks: Vec<Entry>,
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// the key a task is filed under: its command, prefixed with its directory below the project root when it runs elsewhere
pub fn task_key(root: &Path, cwd: &Path, argv: &[String]) -> String {
    let cmd = argv.join(" ");
    let mut key = match cwd.strip_prefix(root) {
        Ok(rel) if !rel.as_os_str().is_empty() => {
            let rel: Vec<_> = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect();
            format!("{}: {cmd}", rel.join("/"))
        }
        _ => cmd,
    };
    if key.len() > KEY_MAX {
        let mut cut = KEY_MAX;
        while !key.is_char_boundary(cut) {
            cut -= 1;
        }
        key.truncate(cut);
    }
    key
}

fn median(mut v: Vec<u64>) -> Option<u64> {
    if v.is_empty() {
        return None;
    }
    v.sort_unstable();
    let n = v.len();
    Some(if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2
    })
}

impl History {
    pub fn in_memory() -> Self {
        Self::default()
    }

    // a missing or unreadable file is an empty history: timings are a convenience, never an error
    pub fn load(dir: &Path) -> Self {
        let tasks = config::read_private(&dir.join(FILE), FILE_MAX)
            .ok()
            .and_then(|raw| serde_json::from_slice::<Doc>(&raw).ok())
            .map(|d| d.tasks)
            .unwrap_or_default();
        let mut h = Self {
            dir: Some(dir.to_path_buf()),
            tasks,
        };
        h.trim();
        h
    }

    pub fn save(&self) -> io::Result<()> {
        let Some(dir) = &self.dir else { return Ok(()) };
        let doc = Doc {
            version: 1,
            tasks: self.tasks.clone(),
        };
        let bytes = serde_json::to_vec(&doc).map_err(io::Error::other)?;
        config::write_private(dir, FILE, &bytes)
    }

    fn trim(&mut self) {
        for e in &mut self.tasks {
            if e.runs.len() > RUNS_PER_TASK {
                e.runs.drain(..e.runs.len() - RUNS_PER_TASK);
            }
        }
        if self.tasks.len() > TASKS_MAX {
            self.tasks.drain(..self.tasks.len() - TASKS_MAX);
        }
    }

    // the most recently used task moves to the end, so the oldest are the ones dropped at the cap
    pub fn record(&mut self, key: &str, run: Run) {
        let mut entry = match self.tasks.iter().position(|e| e.key == key) {
            Some(i) => self.tasks.remove(i),
            None => Entry {
                key: key.to_owned(),
                runs: Vec::new(),
            },
        };
        entry.runs.push(run);
        self.tasks.push(entry);
        self.trim();
    }

    pub fn runs(&self, key: &str) -> &[Run] {
        match self.tasks.iter().find(|e| e.key == key) {
            Some(e) => &e.runs,
            None => &[],
        }
    }

    pub fn task_count(&self) -> usize {
        self.tasks.len()
    }

    fn ok_runs(&self, key: &str) -> impl Iterator<Item = &Run> {
        self.runs(key).iter().filter(|r| r.ok)
    }

    pub fn prior_runs(&self, key: &str) -> usize {
        self.ok_runs(key).count()
    }

    // failed runs are left out: they usually stop early and would drag the estimate down
    pub fn median_ms(&self, key: &str) -> Option<u64> {
        median(self.ok_runs(key).map(|r| r.ms).collect())
    }

    pub fn median_units(&self, key: &str) -> Option<u64> {
        median(
            self.ok_runs(key)
                .map(|r| r.units)
                .filter(|u| *u > 0)
                .collect(),
        )
    }

    // oldest to newest, every run
    pub fn durations(&self, key: &str) -> Vec<u64> {
        self.runs(key).iter().map(|r| r.ms).collect()
    }

    pub fn hit_rate(&self, key: &str) -> Option<f64> {
        let (h, m) = self.runs(key).iter().fold((0u64, 0u64), |a, r| {
            (a.0 + r.cache_hits, a.1 + r.cache_misses)
        });
        (h + m > 0).then(|| h as f64 / (h + m) as f64)
    }

    // hits and misses over every task, for the overview card
    pub fn cache_totals(&self) -> (u64, u64) {
        self.tasks
            .iter()
            .flat_map(|e| &e.runs)
            .fold((0, 0), |a, r| (a.0 + r.cache_hits, a.1 + r.cache_misses))
    }

    // the share of the planned work still ahead: from the parser's total, else from the usual unit count, else from the usual time
    pub fn eta(
        &self,
        key: &str,
        elapsed: Duration,
        done: u64,
        total: Option<u64>,
    ) -> Option<Duration> {
        if self.prior_runs(key) < ETA_MIN_RUNS {
            return None;
        }
        let scale = |frac: f64| {
            let frac = frac.clamp(0.01, 1.0);
            Some(elapsed.mul_f64((1.0 - frac) / frac))
        };
        if let Some(t) = total.filter(|t| *t > 0)
            && done > 0
        {
            return scale(done as f64 / t as f64);
        }
        if let Some(u) = self.median_units(key)
            && done > 0
        {
            return scale(done as f64 / u as f64);
        }
        let med = self.median_ms(key)?;
        Some(Duration::from_millis(med).saturating_sub(elapsed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn run(ms: u64, units: u64, ok: bool) -> Run {
        Run {
            ms,
            units,
            ok,
            cache_hits: 0,
            cache_misses: 0,
            ts: 1,
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("proj-history-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn keys_are_relative_to_the_root() {
        let root = Path::new("/p");
        let argv = vec!["cargo".to_owned(), "test".to_owned()];
        assert_eq!(task_key(root, root, &argv), "cargo test");
        assert_eq!(
            task_key(root, Path::new("/p/web"), &argv),
            "web: cargo test"
        );
        assert_eq!(task_key(root, Path::new("/elsewhere"), &argv), "cargo test");
    }

    #[test]
    fn median_uses_successful_runs_only() {
        let mut h = History::in_memory();
        for ms in [10_000, 30_000, 20_000] {
            h.record("t", run(ms, 5, true));
        }
        h.record("t", run(100, 1, false));
        assert_eq!(h.median_ms("t"), Some(20_000));
        assert_eq!(h.prior_runs("t"), 3);
        h.record("e", run(10, 0, true));
        h.record("e", run(30, 0, true));
        assert_eq!(h.median_ms("e"), Some(20));
        assert_eq!(h.median_ms("none"), None);
    }

    #[test]
    fn eta_needs_two_prior_runs() {
        let mut h = History::in_memory();
        h.record("t", run(10_000, 10, true));
        assert_eq!(h.eta("t", Duration::from_secs(1), 1, None), None);
        h.record("t", run(10_000, 10, true));
        assert!(h.eta("t", Duration::from_secs(1), 1, None).is_some());
    }

    #[test]
    fn eta_prefers_the_parser_total_then_units_then_time() {
        let mut h = History::in_memory();
        h.record("t", run(10_000, 100, true));
        h.record("t", run(10_000, 100, true));
        let by_total = h.eta("t", Duration::from_secs(5), 50, Some(100)).unwrap();
        assert_eq!(by_total, Duration::from_secs(5));
        let by_units = h.eta("t", Duration::from_secs(2), 25, None).unwrap();
        assert_eq!(by_units, Duration::from_secs(6));
        let by_time = h.eta("t", Duration::from_secs(4), 0, None).unwrap();
        assert_eq!(by_time, Duration::from_secs(6));
        let overdue = h.eta("t", Duration::from_secs(40), 0, None).unwrap();
        assert_eq!(overdue, Duration::ZERO);
        let done = h.eta("t", Duration::from_secs(9), 100, Some(100)).unwrap();
        assert_eq!(done, Duration::ZERO);
    }

    #[test]
    fn runs_and_tasks_are_capped_and_oldest_dropped() {
        let mut h = History::in_memory();
        for i in 0..(RUNS_PER_TASK as u64 + 5) {
            h.record("t", run(i, 0, true));
        }
        assert_eq!(h.runs("t").len(), RUNS_PER_TASK);
        assert_eq!(h.runs("t")[0].ms, 5);
        for i in 0..(TASKS_MAX + 7) {
            h.record(&format!("k{i}"), run(1, 0, true));
        }
        assert_eq!(h.task_count(), TASKS_MAX);
        assert!(h.runs("t").is_empty());
        assert_eq!(h.runs(&format!("k{}", TASKS_MAX + 6)).len(), 1);
    }

    #[test]
    fn recording_refreshes_a_task_so_it_outlives_idle_ones() {
        let mut h = History::in_memory();
        h.record("keep", run(1, 0, true));
        for i in 0..TASKS_MAX {
            h.record(&format!("k{i}"), run(1, 0, true));
            h.record("keep", run(1, 0, true));
        }
        assert!(!h.runs("keep").is_empty());
    }

    #[test]
    fn history_round_trips_through_the_file() {
        let dir = scratch("roundtrip");
        let mut h = History::load(&dir);
        assert_eq!(h.task_count(), 0);
        h.record(
            "cargo test",
            Run {
                ms: 4200,
                units: 9,
                ok: true,
                cache_hits: 3,
                cache_misses: 1,
                ts: 7,
            },
        );
        h.save().unwrap();
        let back = History::load(&dir);
        assert_eq!(back.runs("cargo test"), h.runs("cargo test"));
        assert_eq!(back.hit_rate("cargo test"), Some(0.75));
        assert_eq!(back.cache_totals(), (3, 1));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_file_is_an_empty_history() {
        let dir = scratch("corrupt");
        config::write_private(&dir, FILE, b"{not json").unwrap();
        assert_eq!(History::load(&dir).task_count(), 0);
        let _ = fs::remove_dir_all(&dir);
    }
}
