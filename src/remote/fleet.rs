// the machines of a project and the jobs on them as the console shows them: the session's peer node publishes
// them on its ui bus, the machines and this machine's jobs when they change and, while a console is open, the
// jobs this machine started elsewhere, asked of those machines only
use super::ops::{self, Ctx};
use crate::crypto::{approvals::Approvals, trust::PeerKey};
use crate::output::remote::{JobRow, NodeRow};
use crate::peer::{LiveNode, live::NodeHandle};
use crate::proto::peer::Access;
use crate::tui::UiBus;
use crossbeam_channel::{Receiver, Sender, after, bounded, select};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const POLL_FIRST: Duration = Duration::from_millis(300);
const POLL_EVERY: Duration = Duration::from_secs(3);
const BACKOFF_MAX: Duration = Duration::from_secs(300);

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fleet {
    // a peer node publishes here; false for a session without one
    pub live: bool,
    pub machines: Vec<MachineRow>,
    // every job on this machine, whichever machine started it
    pub here: Vec<JobRow>,
    // jobs this machine started on other machines
    pub there: Vec<JobRow>,
    // why a machine was not asked for its jobs
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineRow {
    pub key: [u8; 32],
    pub machine_id: String,
    pub name: String,
    pub fpr: String,
    pub this: bool,
    // false for a machine of the roster that is not online
    pub online: bool,
    pub stale: bool,
    pub role: String,
    pub os: String,
    pub arch: String,
    pub cpus: Option<u32>,
    // thousandths of the machine's cpu that is idle
    pub cpu_free_milli: Option<u32>,
    pub mem_total: Option<u64>,
    pub mem_avail: Option<u64>,
    pub jobs_running: Option<u32>,
    pub jobs_max: Option<u32>,
    // the machine's own exec mode from its beacon
    pub exec_mode: Option<String>,
    // exec is on there and this machine may use it
    pub exec_you: bool,
    pub pty: bool,
    pub ephemeral: bool,
    pub sandbox: bool,
    pub via: String,
}

impl MachineRow {
    fn online(key: PeerKey, r: NodeRow) -> Self {
        Self {
            key: key.0,
            machine_id: r.machine_id,
            name: r.name,
            fpr: r.fpr,
            this: r.this,
            online: true,
            stale: r.stale,
            role: r.role,
            os: r.os,
            arch: r.arch,
            cpus: r.cpus,
            cpu_free_milli: r.cpu_free.map(|f| (f * 1000.0).round() as u32),
            mem_total: r.mem_total,
            mem_avail: r.mem_avail,
            jobs_running: r.jobs_running,
            jobs_max: r.jobs_max,
            exec_mode: r.exec.mode,
            exec_you: r.exec.you,
            pty: r.pty,
            ephemeral: r.ephemeral,
            sandbox: r.sandbox,
            via: r.via,
        }
    }

    // a machine of the roster that no signal reports online
    fn offline(e: &crate::peer::RosterEntry) -> Self {
        Self {
            key: e.key.0,
            machine_id: e.machine.clone(),
            name: e.name.as_str().to_owned(),
            fpr: e.key.fpr_hex(),
            this: false,
            online: false,
            stale: false,
            role: match e.role {
                Access::Viewer => "viewer",
                Access::Editor => "editor",
                Access::Owner => "owner",
            }
            .into(),
            os: String::new(),
            arch: String::new(),
            cpus: None,
            cpu_free_milli: None,
            mem_total: None,
            mem_avail: None,
            jobs_running: None,
            jobs_max: None,
            exec_mode: None,
            exec_you: false,
            pty: false,
            ephemeral: e.ephemeral,
            sandbox: e.scoped,
            via: String::new(),
        }
    }
}

// what an op reaches on the node a handle names
pub fn ctx_of(h: &NodeHandle, approvals: Arc<Approvals>) -> Ctx<'_> {
    Ctx {
        node: h.node(),
        services: h.services(),
        keeper: h.keeper(),
        approvals,
        project_id: h.project_id(),
        project_name: None,
        transport: h.transport(),
    }
}

// the machines online, this one first, then the roster's machines that are not
pub fn machines(ctx: &Ctx<'_>) -> Vec<MachineRow> {
    let mut rows: Vec<MachineRow> = ops::node_rows(ctx)
        .into_iter()
        .map(|(k, r)| MachineRow::online(k, r))
        .collect();
    for e in ctx.node.roster() {
        if !rows.iter().any(|r| r.key == e.key.0) {
            rows.push(MachineRow::offline(&e));
        }
    }
    rows.sort_by(|a, b| {
        (
            !a.this,
            !a.online,
            a.name.to_ascii_lowercase(),
            &a.machine_id,
        )
            .cmp(&(
                !b.this,
                !b.online,
                b.name.to_ascii_lowercase(),
                &b.machine_id,
            ))
    });
    rows
}

// this machine's side of the fleet: who is online, and what runs here
pub fn here(ctx: &Ctx<'_>) -> (Vec<MachineRow>, Vec<JobRow>) {
    (machines(ctx), ops::local_rows(ctx))
}

// the jobs this machine started elsewhere, and the machines it could not ask; a machine that is not online is not
// a note, the machines list shows it offline
pub fn there(ctx: &Ctx<'_>, cancel: &dyn Fn() -> bool) -> (Vec<JobRow>, Vec<String>) {
    let (rows, skipped) = ops::elsewhere(ctx, cancel);
    let notes = skipped
        .into_iter()
        .filter(|s| s.code != "offline")
        .map(|s| format!("{}: {}", s.machine, s.message))
        .collect();
    (rows, notes)
}

// one machine this one started jobs on, as the poller last saw it
struct Watched {
    rows: Vec<JobRow>,
    note: Option<String>,
    failures: u32,
    due: Instant,
}

// the wait after `failures` asks in a row failed: doubling from the poll interval, up to BACKOFF_MAX
fn backoff(failures: u32) -> Duration {
    POLL_EVERY
        .saturating_mul(1 << failures.min(10))
        .min(BACKOFF_MAX)
}

// what the poller keeps between polls: a machine is asked when it is due, and only while this machine has
// jobs there; one whose ask failed waits longer each time
#[derive(Default)]
pub struct Watch {
    machines: HashMap<PeerKey, Watched>,
}

impl Watch {
    pub fn poll(
        &mut self,
        ctx: &Ctx<'_>,
        now: Instant,
        cancel: &dyn Fn() -> bool,
    ) -> (Vec<JobRow>, Vec<String>) {
        let mut keys = ctx.services.started_on();
        keys.sort_by_key(|k| k.0);
        self.machines.retain(|k, _| keys.contains(k));
        let nodes = ctx.node.presence();
        let mut due = Vec::new();
        for key in keys {
            let w = self.machines.entry(key).or_insert_with(|| Watched {
                rows: Vec::new(),
                note: None,
                failures: 0,
                due: now,
            });
            let Some(n) = nodes.iter().find(|n| n.view.key == key.0) else {
                (w.rows, w.note) = (Vec::new(), None);
                continue;
            };
            if w.due > now {
                continue;
            }
            if ops::askable(ctx, n) {
                due.push((key, n));
            } else {
                (w.rows, w.note) = (Vec::new(), None);
                w.due = now + POLL_EVERY;
            }
        }
        let asked: Vec<&LiveNode> = due.iter().map(|(_, n)| *n).collect();
        let answers = ops::started_there(ctx, &asked, cancel);
        for ((key, n), answer) in due.iter().zip(answers) {
            if cancel() {
                break;
            }
            let Some(w) = self.machines.get_mut(key) else {
                continue;
            };
            match answer {
                Ok(rows) if rows.is_empty() => {
                    ctx.services.forget_started_on(key);
                    self.machines.remove(key);
                }
                Ok(rows) => {
                    (w.rows, w.note, w.failures) = (rows, None, 0);
                    w.due = now + POLL_EVERY;
                }
                Err(why) => {
                    w.failures = w.failures.saturating_add(1);
                    w.note = Some(format!("{}: {}", n.machine, why.message));
                    w.due = now + backoff(w.failures);
                }
            }
        }
        let mut order: Vec<&PeerKey> = self.machines.keys().collect();
        order.sort_by_key(|k| k.0);
        let rows = order
            .iter()
            .flat_map(|k| self.machines[*k].rows.iter().cloned())
            .collect();
        let notes = order
            .iter()
            .filter_map(|k| self.machines[*k].note.clone())
            .collect();
        (rows, notes)
    }
}

// asks the machines this one started jobs on for those jobs, while a console can show them
pub struct Poller {
    stop: Sender<()>,
    cancelled: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Poller {
    pub fn start(
        h: Arc<NodeHandle>,
        approvals: Arc<Approvals>,
        bus: Arc<UiBus>,
    ) -> io::Result<Poller> {
        let (stop, stopped) = bounded(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = cancelled.clone();
        let thread = thread::Builder::new()
            .name("proj-peer-fleet".into())
            .spawn(move || run(&h, &approvals, &bus, &stopped, &flag))?;
        Ok(Poller {
            stop,
            cancelled,
            thread: Some(thread),
        })
    }

    // the poll in hand ends at the next machine and publishes nothing; the dial it may be in is the node's to end
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        let _ = self.stop.try_send(());
    }

    pub fn stop(&mut self) {
        self.cancel();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Poller {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run(
    h: &NodeHandle,
    approvals: &Arc<Approvals>,
    bus: &UiBus,
    stop: &Receiver<()>,
    cancelled: &AtomicBool,
) {
    let cancel = || cancelled.load(Ordering::Acquire);
    let mut seen: Option<(Vec<JobRow>, Vec<String>)> = None;
    let mut watch = Watch::default();
    let mut next = after(POLL_FIRST);
    loop {
        select! {
            recv(stop) -> _ => return,
            recv(next) -> _ => {
                next = after(POLL_EVERY);
                if !bus.answerable() {
                    continue;
                }
                let now = watch.poll(&ctx_of(h, approvals.clone()), Instant::now(), &cancel);
                if cancel() {
                    return;
                }
                if seen.as_ref() != Some(&now) {
                    let (rows, notes) = now.clone();
                    bus.update(|s| {
                        s.fleet.there = rows;
                        s.fleet.notes = notes;
                    });
                    seen = Some(now);
                }
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::peer::{
        Transport,
        lan::tests::{Guest, Lan, Peer},
        live::tests::eventually,
    };
    use crate::proto::{
        Name, RelPath,
        peer::{Cmd, Cwd, Limits, SpawnReq},
    };

    fn ctx(p: &Peer) -> Ctx<'_> {
        Ctx {
            node: &p.node,
            services: &p.svc,
            keeper: None,
            approvals: p.approvals.clone(),
            project_id: "lan-test",
            project_name: None,
            transport: Transport::Lan,
        }
    }

    fn sleeper() -> SpawnReq {
        SpawnReq {
            cmd: Cmd::Argv(vec!["sleep".into(), "30".into()]),
            cwd: Cwd::Project(RelPath::root()),
            env: Vec::new(),
            stdin: false,
            pty: None,
            limits: Limits::default(),
            label: Some(Name::new("nap").unwrap()),
            nonce: [4; 16],
        }
    }

    // two lan nodes that see each other
    struct Two {
        a: Peer,
        b: Peer,
        gb: Guest,
        ga: Guest,
        _host: Lan,
    }

    fn two(tag: &str) -> Two {
        let host = Lan::new();
        let (ga, gb) = (Guest::join(&host, "fa"), Guest::join(&host, "fb"));
        let (a, b) = (
            Peer::start(&ga, &format!("{tag}a")),
            Peer::start(&gb, &format!("{tag}b")),
        );
        eventually("a sees b online", || {
            ops::node_rows(&ctx(&a)).iter().any(|(k, _)| *k == gb.key())
        });
        eventually("b sees a online", || {
            ops::node_rows(&ctx(&b)).iter().any(|(k, _)| *k == ga.key())
        });
        Two {
            a,
            b,
            gb,
            ga,
            _host: host,
        }
    }

    #[test]
    fn the_machines_come_with_their_keys_this_one_first_and_roster_machines_offline_follow() {
        let t = two("fleet-machines");
        eventually("b's beacon", || {
            machines(&ctx(&t.a)).iter().all(|m| m.exec_mode.is_some())
        });
        let ms = machines(&ctx(&t.a));
        assert_eq!(ms.len(), 2);
        assert!(
            ms[0].this && ms[0].online && ms[0].key == t.ga.key().0,
            "{:?}",
            ms[0]
        );
        assert!(!ms[1].this && ms[1].online && ms[1].key == t.gb.key().0);
        assert_eq!(ms[1].fpr, t.gb.key().fpr_hex());
        assert_eq!(
            ms[1].exec_mode.as_deref(),
            Some("allow-all"),
            "the beacon's own mode"
        );
        assert!(ms[1].exec_you && ms[1].cpus.is_some() && ms[1].mem_total.is_some());
        assert!(
            ms[1]
                .cpu_free_milli
                .zip(ms[1].cpus)
                .is_some_and(|(f, c)| f <= c * 1000)
        );
        assert_eq!(ms[1].via, "lan");
    }

    #[test]
    fn a_job_one_machine_started_on_another_shows_on_both_with_who_started_it() {
        let t = two("fleet-jobs");
        let (rows, notes) = there(&ctx(&t.a), &|| false);
        assert!(rows.is_empty() && notes.len() == 1, "{rows:?} {notes:?}");
        assert!(
            notes[0].contains("not paired"),
            "a machine not paired yet is named, not asked: {notes:?}"
        );

        let client = t.a.node.connect(&t.gb.key()).unwrap();
        let sp = client.spawn(sleeper()).unwrap();
        let (rows, notes) = there(&ctx(&t.a), &|| false);
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(rows.len(), 1);
        assert!(rows[0].cmd.contains("sleep\",\"30"), "{}", rows[0].cmd);
        assert_eq!(rows[0].state, "running");
        assert_eq!(rows[0].job, crate::remote::job_hex(sp.job));
        assert_eq!(rows[0].label.as_deref(), Some("nap"));

        let (ms, here_b) = here(&ctx(&t.b));
        assert_eq!(here_b.len(), 1);
        assert_eq!(
            here_b[0].caller,
            t.ga.key().fpr_hex(),
            "this machine's table says who asked"
        );
        assert_eq!(
            ms.iter().find(|m| m.key == t.ga.key().0).map(|m| m.online),
            Some(true)
        );
        let (_, here_a) = here(&ctx(&t.a));
        assert!(
            here_a.is_empty(),
            "nothing runs on the machine that only asked"
        );
        t.b.svc.local_kill(sp.job).unwrap();
    }

    #[test]
    fn the_poller_asks_only_machines_this_one_started_jobs_on() {
        let t = two("fleet-watch");
        let mut w = Watch::default();
        let now = Instant::now();
        // b is online but not paired and has nothing of a's: it is neither dialled nor named
        assert_eq!(w.poll(&ctx(&t.a), now, &|| false), (Vec::new(), Vec::new()));
        assert_eq!(t.b.node.sessions(), (0, 0), "the poller dialled b");

        let client = t.a.node.connect(&t.gb.key()).unwrap();
        let sp = client.spawn(sleeper()).unwrap();
        t.a.svc.note_started_on(t.gb.key());
        let (rows, notes) = w.poll(&ctx(&t.a), now, &|| false);
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].job, crate::remote::job_hex(sp.job));
        // not due yet: the rows are kept without asking again
        assert_eq!(w.poll(&ctx(&t.a), now, &|| false).0, rows);

        t.b.svc.local_kill(sp.job).unwrap();
        eventually("the job ended and is forgotten on b", || {
            client.forget(sp.job).is_ok()
        });
        let later = now + POLL_EVERY;
        assert_eq!(w.poll(&ctx(&t.a), later, &|| false).0, Vec::new());
        assert!(
            t.a.svc.started_on().is_empty(),
            "a machine with none of this one's jobs left is no longer watched"
        );
    }

    #[test]
    fn a_machine_that_has_not_approved_this_one_is_named_unpaired_and_no_code_compare_starts() {
        use crate::crypto::approvals::{Approval, Standing, Via};
        let t = two("fleet-unpaired");
        t.a.approvals
            .approve(Approval {
                key: t.gb.key(),
                public: t.gb.id.public.clone(),
                ceiling: crate::proto::hs::Ceiling::Editor,
                name: Name::new("fb").unwrap(),
                added_unix: crate::crypto::trust::now_unix(),
                via: Via::Local,
            })
            .unwrap();
        let (rows, skipped) = ops::elsewhere(&ctx(&t.a), &|| false);
        assert!(rows.is_empty(), "{rows:?}");
        assert_eq!(skipped.len(), 1, "{skipped:?}");
        assert_eq!(skipped[0].code, "unpaired");
        let (_, notes) = there(&ctx(&t.a), &|| false);
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            !matches!(t.b.approvals.standing(&t.ga.key()), Standing::Approved(_)),
            "b never agreed to a code compare"
        );
        assert!(t.a.node.live_client(&t.gb.key()).is_none());

        let client = t.a.node.connect(&t.gb.key()).unwrap();
        let sp = client.spawn(sleeper()).unwrap();
        let (rows, notes) = there(&ctx(&t.a), &|| false);
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(rows.len(), 1, "paired on both sides, b answers");
        t.b.svc.local_kill(sp.job).unwrap();
    }

    #[test]
    fn a_failing_machine_is_asked_less_often_each_time() {
        assert_eq!(backoff(0), POLL_EVERY);
        assert_eq!(backoff(1), POLL_EVERY * 2);
        assert_eq!(backoff(3), POLL_EVERY * 8);
        assert_eq!(backoff(40), BACKOFF_MAX);
    }
}
