// hit and miss counts for sccache and ccache builds: the tools print nothing per file, so the run diffs their counters

use super::{RunLog, parse::Ev};
use crossbeam_channel::{Receiver, bounded};
use serde_json::Value;
use std::{
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::Duration,
};

const QUERY_TIMEOUT: Duration = Duration::from_secs(5);
const OUTPUT_MAX: u64 = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Sccache,
    Ccache,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Sccache => "sccache",
            Kind::Ccache => "ccache",
        }
    }

    fn argv(self) -> &'static [&'static str] {
        match self {
            Kind::Sccache => &["sccache", "--show-stats", "--stats-format=json"],
            Kind::Ccache => &["ccache", "--print-stats"],
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub hits: u64,
    pub misses: u64,
}

fn total(v: &Value) -> u64 {
    match v {
        Value::Number(n) => n.as_u64().unwrap_or(0),
        Value::Object(m) => match m.get("counts") {
            Some(c) => total(c),
            None => m.values().map(total).sum(),
        },
        _ => 0,
    }
}

pub fn parse_sccache(text: &str) -> Option<Stats> {
    let v: Value = serde_json::from_str(text).ok()?;
    let s = v.get("stats").unwrap_or(&v);
    Some(Stats {
        hits: total(s.get("cache_hits")?),
        misses: total(s.get("cache_misses")?),
    })
}

pub fn parse_ccache(text: &str) -> Option<Stats> {
    let (mut hits, mut misses, mut seen) = (0, 0, false);
    for l in text.lines() {
        let Some((k, v)) = l.split_once('\t') else {
            continue;
        };
        let Ok(n) = v.trim().parse::<u64>() else {
            continue;
        };
        match k {
            "direct_cache_hit" | "preprocessed_cache_hit" => hits += n,
            "cache_miss" => misses += n,
            _ => continue,
        }
        seen = true;
    }
    seen.then_some(Stats { hits, misses })
}

fn query(kind: Kind, env: &[(String, String)], cwd: &Path) -> Option<Stats> {
    let argv = kind.argv();
    let mut child = Command::new(argv[0])
        .args(&argv[1..])
        .envs(env.iter().map(|(k, v)| (k, v)))
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut pipe = child.stdout.take()?;
    let (tx, rx) = bounded::<String>(1);
    thread::Builder::new()
        .name("proj-cachestat".into())
        .spawn(move || {
            let mut text = String::new();
            let _ = (&mut pipe).take(OUTPUT_MAX).read_to_string(&mut text);
            let _ = tx.send(text);
        })
        .ok()?;
    let text = match rx.recv_timeout(QUERY_TIMEOUT) {
        Ok(t) => t,
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
    };
    let _ = child.wait();
    match kind {
        Kind::Sccache => parse_sccache(&text),
        Kind::Ccache => parse_ccache(&text),
    }
}

fn kind_of(env: &[(String, String)]) -> Option<Kind> {
    let has = |k: &str, v: &str| env.iter().any(|(ek, ev)| ek == k && ev == v);
    if has("RUSTC_WRAPPER", "sccache") || has("CMAKE_C_COMPILER_LAUNCHER", "sccache") {
        Some(Kind::Sccache)
    } else if has("CMAKE_C_COMPILER_LAUNCHER", "ccache")
        || env.iter().any(|(k, _)| k == "CCACHE_REMOTE_STORAGE")
    {
        Some(Kind::Ccache)
    } else {
        None
    }
}

// the counters before the run, read while the command starts; `finish` reads them again and logs the difference
pub struct Probe {
    kind: Kind,
    env: Vec<(String, String)>,
    cwd: PathBuf,
    before: Receiver<Option<Stats>>,
}

impl Probe {
    pub fn start(env: &[(String, String)], cwd: &Path) -> Option<Probe> {
        let kind = kind_of(env)?;
        let (tx, before) = bounded(1);
        let (e, c) = (env.to_vec(), cwd.to_path_buf());
        thread::Builder::new()
            .name("proj-cachestat".into())
            .spawn(move || {
                let _ = tx.send(query(kind, &e, &c));
            })
            .ok()?;
        Some(Probe {
            kind,
            env: env.to_vec(),
            cwd: cwd.to_path_buf(),
            before,
        })
    }

    pub fn finish(self, log: &RunLog) {
        let before = self.before.recv_timeout(QUERY_TIMEOUT * 2).ok().flatten();
        let after = query(self.kind, &self.env, &self.cwd);
        let (Some(b), Some(a)) = (before, after) else {
            return;
        };
        let (hits, misses) = (
            a.hits.saturating_sub(b.hits),
            a.misses.saturating_sub(b.misses),
        );
        if hits + misses > 0 {
            log.push_ev(Ev::Cache {
                tool: self.kind.name(),
                hits,
                misses,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sccache_json_sums_per_language_counts() {
        let json = r#"{"stats":{"compile_requests":9,"cache_hits":{"counts":{"Rust":3,"C/C++":4},"adv_counts":{}},"cache_misses":{"counts":{"Rust":2},"adv_counts":{}}}}"#;
        assert_eq!(parse_sccache(json), Some(Stats { hits: 7, misses: 2 }));
    }

    #[test]
    fn sccache_older_flat_counters_parse() {
        let json = r#"{"cache_hits":5,"cache_misses":1}"#;
        assert_eq!(parse_sccache(json), Some(Stats { hits: 5, misses: 1 }));
        assert_eq!(parse_sccache("not json"), None);
        assert_eq!(parse_sccache("{}"), None);
    }

    #[test]
    fn ccache_machine_readable_stats() {
        let text = "stats_updated_timestamp\t1\ndirect_cache_hit\t10\npreprocessed_cache_hit\t2\ncache_miss\t4\n";
        assert_eq!(
            parse_ccache(text),
            Some(Stats {
                hits: 12,
                misses: 4
            })
        );
        assert_eq!(parse_ccache("nothing\there\n"), None);
    }

    #[test]
    fn the_cache_tool_is_picked_from_the_wiring_env() {
        let env = |k: &str, v: &str| vec![(k.to_owned(), v.to_owned())];
        assert_eq!(
            kind_of(&env("RUSTC_WRAPPER", "sccache")),
            Some(Kind::Sccache)
        );
        assert_eq!(
            kind_of(&env("CMAKE_C_COMPILER_LAUNCHER", "ccache")),
            Some(Kind::Ccache)
        );
        assert_eq!(
            kind_of(&env("CCACHE_REMOTE_STORAGE", "x")),
            Some(Kind::Ccache)
        );
        assert_eq!(kind_of(&env("GOCACHEPROG", "proj gocache")), None);
        assert!(Probe::start(&env("GOCACHEPROG", "x"), Path::new(".")).is_none());
    }
}
