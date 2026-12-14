// `proj exec --on auto`: which online machine takes a job, from the advisory beacons; the target still decides
use crate::peer::LiveNode;
use std::cmp::Reverse;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Want<'a> {
    pub os: Option<&'a str>,
    pub arch: Option<&'a str>,
    // this machine may take the job too
    pub include_self: bool,
}

// the words other tools use for the same os or architecture
pub fn os_word(s: &str) -> String {
    let s = s.trim().to_ascii_lowercase();
    match s.as_str() {
        "darwin" | "mac" | "osx" => "macos".into(),
        "win" | "win32" | "win64" => "windows".into(),
        _ => s,
    }
}

pub fn arch_word(s: &str) -> String {
    let s = s.trim().to_ascii_lowercase();
    match s.as_str() {
        "amd64" | "x64" => "x86_64".into(),
        "arm64" => "aarch64".into(),
        _ => s,
    }
}

// a fresh beacon from a machine that takes exec requests, has a job slot free and matches the constraints
pub fn eligible(n: &LiveNode, want: &Want<'_>) -> bool {
    let Some(b) = &n.view.beacon else {
        return false;
    };
    let fits = |have: &str, w: Option<&str>, word: fn(&str) -> String| {
        w.is_none_or(|w| word(w) == word(have))
    };
    !n.view.stale
        && (!n.this || want.include_self)
        && b.exec_mode != "off"
        && (b.jobs_max == 0 || b.jobs_running < b.jobs_max)
        && fits(n.view.os.as_str(), want.os, os_word)
        && fits(n.view.arch.as_str(), want.arch, arch_word)
}

// the most free cpu, then the most available memory; ties go to the lowest machine id so the choice is stable
pub fn place<'a>(nodes: &'a [LiveNode], want: &Want<'_>) -> Option<&'a LiveNode> {
    nodes.iter().filter(|n| eligible(n, want)).min_by_key(|n| {
        let b = n
            .view
            .beacon
            .as_ref()
            .expect("eligible nodes have a beacon");
        (
            Reverse(b.cpu_free_milli),
            Reverse(b.mem_avail),
            n.machine.as_str(),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{
        Name,
        peer::{Access, Beacon, NodeView},
    };

    fn node(machine: &str, os: &str, arch: &str, free: u32, mem: u64) -> LiveNode {
        LiveNode {
            machine: machine.into(),
            this: false,
            view: NodeView {
                key: [machine.len() as u8; 32],
                name: Name::new(machine).unwrap(),
                os: Name::new(os).unwrap(),
                arch: Name::new(arch).unwrap(),
                access: Access::Editor,
                ephemeral: false,
                beacon: Some(Beacon {
                    seq: 1,
                    cpus: 8,
                    load1_milli: 0,
                    cpu_free_milli: free,
                    mem_total: 64 << 30,
                    mem_avail: mem,
                    jobs_running: 0,
                    jobs_max: 4,
                    exec_mode: "allow-all".into(),
                    pty: true,
                    version: "0.4.0".into(),
                }),
                stale: false,
            },
            age: None,
        }
    }

    fn pick<'a>(nodes: &'a [LiveNode], want: Want<'_>) -> Option<&'a str> {
        place(nodes, &want).map(|n| n.machine.as_str())
    }

    #[test]
    fn the_most_free_cpu_wins_then_memory_then_the_lowest_id() {
        let nodes = vec![
            node("a", "linux", "x86_64", 2000, 8 << 30),
            node("b", "linux", "x86_64", 6000, 4 << 30),
            node("c", "linux", "x86_64", 6000, 16 << 30),
        ];
        assert_eq!(pick(&nodes, Want::default()), Some("c"));
        let tie = vec![
            node("z", "linux", "x86_64", 6000, 16 << 30),
            node("y", "linux", "x86_64", 6000, 16 << 30),
        ];
        assert_eq!(pick(&tie, Want::default()), Some("y"));
        assert_eq!(pick(&[], Want::default()), None);
    }

    #[test]
    fn os_and_arch_constraints_match_their_common_aliases() {
        let nodes = vec![
            node("mac", "macos", "aarch64", 7000, 8 << 30),
            node("lin", "linux", "x86_64", 1000, 8 << 30),
            node("pi", "linux", "aarch64", 500, 1 << 30),
        ];
        let want = |os, arch| Want {
            os,
            arch,
            include_self: false,
        };
        assert_eq!(pick(&nodes, want(Some("linux"), None)), Some("lin"));
        assert_eq!(pick(&nodes, want(Some("Linux"), Some("arm64"))), Some("pi"));
        assert_eq!(pick(&nodes, want(Some("darwin"), None)), Some("mac"));
        assert_eq!(pick(&nodes, want(None, Some("amd64"))), Some("lin"));
        assert_eq!(pick(&nodes, want(Some("windows"), None)), None);
    }

    #[test]
    fn stale_closed_full_and_silent_machines_and_this_one_are_passed_over() {
        let mut stale = node("stale", "linux", "x86_64", 8000, 32 << 30);
        stale.view.stale = true;
        let mut off = node("off", "linux", "x86_64", 8000, 32 << 30);
        off.view.beacon.as_mut().unwrap().exec_mode = "off".into();
        let mut full = node("full", "linux", "x86_64", 8000, 32 << 30);
        full.view.beacon.as_mut().unwrap().jobs_running = 4;
        let mut silent = node("silent", "linux", "x86_64", 8000, 32 << 30);
        silent.view.beacon = None;
        let mut me = node("me", "linux", "x86_64", 8000, 64 << 30);
        me.this = true;
        let ok = node("ok", "linux", "x86_64", 100, 1 << 30);
        let nodes = vec![stale, off, full, silent, me, ok];
        assert_eq!(pick(&nodes, Want::default()), Some("ok"));
        let with_self = Want {
            include_self: true,
            ..Want::default()
        };
        assert_eq!(pick(&nodes, with_self), Some("me"));
    }
}
