// `proj exec --on auto`: which approved online machine takes a job, from the advisory beacons; the target still decides
use crate::{peer::LiveNode, proto::peer::Beacon};
use std::cmp::Reverse;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Want<'a> {
    pub os: Option<&'a str>,
    pub arch: Option<&'a str>,
    // this machine may take the job too
    pub include_self: bool,
    // this machine's roster role is viewer: it may not run jobs on other machines
    pub viewer: bool,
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

// why no machine can take the job, from the first requirement that left none
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoPlace {
    Viewer,
    NoMachines,
    NoneApproved,
    NoneFresh,
    ExecOff,
    NoSlot,
    NoMatch,
}

impl NoPlace {
    pub fn message(self) -> &'static str {
        match self {
            Self::Viewer => {
                "this machine is a viewer of the project and cannot run jobs on other machines; --include-self runs one on this machine"
            }
            Self::NoMachines => {
                "no other machine of this project is online; --include-self lets this machine take the job"
            }
            Self::NoneApproved => {
                "none of the online machines is approved by this machine yet; name one (such as `proj machines show MACHINE`) to start the code compare"
            }
            Self::NoneFresh => "no approved machine has a fresh beacon: they are offline or silent",
            Self::ExecOff => {
                "no approved online machine takes exec requests: their exec mode is off"
            }
            Self::NoSlot => {
                "every approved online machine that takes exec requests has its job slots full"
            }
            Self::NoMatch => {
                "no approved online machine with a free job slot matches the os and arch asked for"
            }
        }
    }
}

fn fresh(n: &LiveNode) -> Option<&Beacon> {
    n.view.beacon.as_ref().filter(|_| !n.view.stale)
}

fn keep(
    pool: Vec<&LiveNode>,
    why: NoPlace,
    f: impl Fn(&LiveNode) -> bool,
) -> Result<Vec<&LiveNode>, NoPlace> {
    let next: Vec<&LiveNode> = pool.into_iter().filter(|n| f(n)).collect();
    if next.is_empty() { Err(why) } else { Ok(next) }
}

// an approved machine with a fresh beacon that takes exec requests, has a job slot free and matches the
// constraints; this machine needs no approval and only a viewer's own machine is left to a viewer
pub fn place<'a>(
    nodes: &'a [LiveNode],
    want: &Want<'_>,
    approved: impl Fn(&LiveNode) -> bool,
) -> Result<&'a LiveNode, NoPlace> {
    if want.viewer && !want.include_self {
        return Err(NoPlace::Viewer);
    }
    let fits = |have: &str, w: Option<&str>, word: fn(&str) -> String| {
        w.is_none_or(|w| word(w) == word(have))
    };
    let pool: Vec<&LiveNode> = nodes
        .iter()
        .filter(|n| {
            if want.viewer {
                n.this
            } else {
                !n.this || want.include_self
            }
        })
        .collect();
    let pool = keep(pool, NoPlace::NoMachines, |_| true)?;
    let pool = keep(pool, NoPlace::NoneApproved, |n| n.this || approved(n))?;
    let pool = keep(pool, NoPlace::NoneFresh, |n| fresh(n).is_some())?;
    let pool = keep(pool, NoPlace::ExecOff, |n| {
        fresh(n).is_some_and(|b| b.exec_mode != "off")
    })?;
    let pool = keep(pool, NoPlace::NoSlot, |n| {
        fresh(n).is_some_and(|b| b.jobs_max == 0 || b.jobs_running < b.jobs_max)
    })?;
    let pool = keep(pool, NoPlace::NoMatch, |n| {
        fits(n.view.os.as_str(), want.os, os_word)
            && fits(n.view.arch.as_str(), want.arch, arch_word)
    })?;
    // the most free cpu, then the most available memory; ties go to the lowest machine id so the choice is stable
    pool.into_iter()
        .min_by_key(|n| {
            let b = fresh(n);
            (
                Reverse(b.map_or(0, |b| b.cpu_free_milli)),
                Reverse(b.map_or(0, |b| b.mem_avail)),
                n.machine.as_str(),
            )
        })
        .ok_or(NoPlace::NoMachines)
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
        place(nodes, &want, |_| true)
            .ok()
            .map(|n| n.machine.as_str())
    }

    fn why(nodes: &[LiveNode], want: Want<'_>, approved: &[&str]) -> NoPlace {
        place(nodes, &want, |n| approved.contains(&n.machine.as_str())).unwrap_err()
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
            ..Want::default()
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

    #[test]
    fn only_machines_this_one_approved_are_placed() {
        let nodes = vec![
            node("stranger", "linux", "x86_64", 9000, 64 << 30),
            node("friend", "linux", "x86_64", 100, 1 << 30),
        ];
        let got =
            place(&nodes, &Want::default(), |n| n.machine == "friend").map(|n| n.machine.as_str());
        assert_eq!(got, Ok("friend"));
        assert_eq!(
            why(&nodes, Want::default(), &[]),
            NoPlace::NoneApproved,
            "a machine that never approved this one is never picked, however free"
        );
    }

    #[test]
    fn this_machine_needs_no_approval_when_asked_for() {
        let mut me = node("me", "linux", "x86_64", 8000, 64 << 30);
        me.this = true;
        let nodes = vec![me];
        let with_self = Want {
            include_self: true,
            ..Want::default()
        };
        assert_eq!(
            place(&nodes, &with_self, |_| false).map(|n| n.machine.as_str()),
            Ok("me")
        );
        assert_eq!(why(&nodes, Want::default(), &[]), NoPlace::NoMachines);
    }

    #[test]
    fn a_viewer_places_nothing_on_other_machines() {
        let mut me = node("me", "linux", "x86_64", 100, 1 << 30);
        me.this = true;
        let nodes = vec![node("peer", "linux", "x86_64", 9000, 64 << 30), me];
        let viewer = Want {
            viewer: true,
            ..Want::default()
        };
        assert_eq!(why(&nodes, viewer, &["peer"]), NoPlace::Viewer);
        let own = Want {
            viewer: true,
            include_self: true,
            ..Want::default()
        };
        assert_eq!(
            place(&nodes, &own, |n| n.machine == "peer").map(|n| n.machine.as_str()),
            Ok("me"),
            "a viewer may still run on its own machine"
        );
    }

    #[test]
    fn the_nearest_unmet_requirement_is_named() {
        let mut stale = node("stale", "linux", "x86_64", 8000, 32 << 30);
        stale.view.stale = true;
        let mut off = node("off", "linux", "x86_64", 8000, 32 << 30);
        off.view.beacon.as_mut().unwrap().exec_mode = "off".into();
        let mut full = node("full", "linux", "x86_64", 8000, 32 << 30);
        full.view.beacon.as_mut().unwrap().jobs_running = 4;
        let mac = node("mac", "macos", "aarch64", 8000, 32 << 30);
        let all = ["stale", "off", "full", "mac"];
        let w = Want::default();
        assert_eq!(why(&[], w, &all), NoPlace::NoMachines);
        assert_eq!(why(&[stale.clone()], w, &[]), NoPlace::NoneApproved);
        assert_eq!(why(&[stale.clone()], w, &all), NoPlace::NoneFresh);
        assert_eq!(why(&[stale, off.clone()], w, &all), NoPlace::ExecOff);
        assert_eq!(why(&[off, full.clone()], w, &all), NoPlace::NoSlot);
        let linux = Want {
            os: Some("linux"),
            ..w
        };
        assert_eq!(why(&[full, mac], linux, &all), NoPlace::NoMatch);
        let windows = Want {
            os: Some("windows"),
            ..w
        };
        assert_eq!(
            why(&[node("lin", "linux", "x86_64", 1, 1)], windows, &["lin"]),
            NoPlace::NoMatch
        );
    }
}
