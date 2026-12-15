// the node's questions to this machine's user: exec approvals and code compares, shown through the session's ui
// bus and answered by the commands its console or line client sends

use super::types::{ExecAsk, PeerVerify, Prompter, Verifier};
use crate::crypto::approvals::Via;
use crate::exec::policy::{Cmd, Cwd, Reply, ReqLimits};
use crate::proto::{hs::Ceiling, peer::Access};
use crate::tui::{ExecCmd, ExecPrompt, PeerPrompt, UiBus, UiCmd, now_ms};
use crossbeam_channel::{Sender, bounded, select};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

// code compare ids share the answer commands with the session's own pairings, so they start far above those
static NEXT_VERIFY: AtomicU64 = AtomicU64::new(1 << 40);
// first contacts other machines open, which the server signals: open at once, and shown per hour
const INCOMING_OPEN_MAX: usize = 4;
const INCOMING_PER_HOUR: usize = 6;
const HOUR: Duration = Duration::from_secs(3600);
pub const INCOMING_FLOOD_HINT: &str = "more machines asked to compare codes than this machine shows at once or in an hour; the rest were refused";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Default)]
struct Waiting {
    execs: Vec<(u64, Sender<Reply>)>,
    // with whether the other machine opened the session
    verifies: Vec<(u64, Sender<Option<Ceiling>>, bool)>,
    incoming_shown: VecDeque<Instant>,
    closed: bool,
}

pub struct Prompts {
    bus: Arc<UiBus>,
    waiting: Mutex<Waiting>,
    next_exec: AtomicU64,
}

fn access_ceiling(a: Access) -> Ceiling {
    match a {
        Access::Viewer => Ceiling::Viewer,
        Access::Editor | Access::Owner => Ceiling::Editor,
    }
}

fn cwd_text(c: &Cwd) -> String {
    match c {
        Cwd::Project(p) if p.as_str().is_empty() => "the project root".to_owned(),
        Cwd::Project(p) => format!("project/{}", p.as_str()),
        Cwd::Abs(a) => a.clone(),
        Cwd::Home => "the home folder".to_owned(),
    }
}

fn limits_text(l: &ReqLimits) -> String {
    let mut v = Vec::new();
    if let Some(s) = l.wall_s {
        v.push(format!("wall {s}s"));
    }
    if let Some(s) = l.cpu_s {
        v.push(format!("cpu {s}s"));
    }
    if let Some(m) = l.mem {
        v.push(format!("mem {}", crate::tui::view::fmt_bytes(m)));
    }
    if let Some(r) = l.ring {
        v.push(format!(
            "output {}",
            crate::tui::view::fmt_bytes(u64::from(r))
        ));
    }
    v.join(" ")
}

fn via_word(v: &Via) -> &'static str {
    match v {
        Via::Local => "local",
        Via::Vouch(_) => "vouch",
        Via::Sas => "sas",
    }
}

// the 8 code characters of a code text, whatever separators it carries
fn sas_bytes(text: &str) -> [u8; 8] {
    let mut out = [b'?'; 8];
    for (o, b) in out
        .iter_mut()
        .zip(text.bytes().filter(u8::is_ascii_alphanumeric))
    {
        *o = b;
    }
    out
}

impl Prompts {
    pub fn new(bus: Arc<UiBus>) -> Arc<Prompts> {
        Arc::new(Prompts {
            bus,
            waiting: Mutex::new(Waiting::default()),
            next_exec: AtomicU64::new(1),
        })
    }

    // true when the command answered one of these questions
    pub fn answer(&self, c: &UiCmd) -> bool {
        let w = lock(&self.waiting);
        match *c {
            UiCmd::Exec(id, reply) => match w.execs.iter().find(|(i, _)| *i == id) {
                Some((_, tx)) => {
                    let _ = tx.try_send(reply);
                    true
                }
                None => false,
            },
            UiCmd::Verify(id, granted) => match w.verifies.iter().find(|(i, _, _)| *i == id) {
                Some((_, tx, _)) => {
                    let _ = tx.try_send(granted);
                    true
                }
                None => false,
            },
            _ => false,
        }
    }

    // every open question ends unanswered and later ones are not asked; the node is stopping
    pub fn close(&self) {
        let mut w = lock(&self.waiting);
        w.closed = true;
        w.execs.clear();
        w.verifies.clear();
    }

    pub fn closed(&self) -> bool {
        lock(&self.waiting).closed
    }

    fn exec_prompt(id: u64, ask: &ExecAsk) -> ExecPrompt {
        let r = &ask.request;
        ExecPrompt {
            id,
            caller: ask.caller.name.clone(),
            fpr: ask.caller.key.fpr(),
            role: access_ceiling(ask.caller.access).min(ask.caller.ceiling),
            cmd: match &r.cmd {
                Cmd::Argv(a) => ExecCmd::Argv(a.clone()),
                Cmd::Shell(s) => ExecCmd::Shell(s.clone()),
            },
            cwd: cwd_text(&r.cwd),
            env: r.env.clone(),
            pty: r.pty,
            stdin: r.stdin,
            limits: limits_text(&r.limits),
            expires_ms: now_ms() + u64::try_from(ask.timeout.as_millis()).unwrap_or(u64::MAX),
            truncated: false,
        }
    }
}

impl Prompter for Prompts {
    fn interactive(&self) -> bool {
        !self.closed() && self.bus.answerable()
    }

    fn ask(&self, ask: ExecAsk) -> Reply {
        let (tx, rx) = bounded(1);
        let id = {
            let mut w = lock(&self.waiting);
            if w.closed {
                return Reply::Timeout;
            }
            let id = self.next_exec.fetch_add(1, Ordering::Relaxed);
            w.execs.push((id, tx));
            id
        };
        let p = Self::exec_prompt(id, &ask);
        self.bus.update(|s| s.exec_asks.push(p));
        let reply = rx.recv_timeout(ask.timeout).unwrap_or(Reply::Timeout);
        lock(&self.waiting).execs.retain(|(i, _)| *i != id);
        self.bus.update(|s| s.exec_asks.retain(|p| p.id != id));
        reply
    }
}

impl Verifier for Prompts {
    // a machine that opened the session is offered viewer by `a`; editor takes its own key
    fn verify(&self, ask: PeerVerify) -> Option<Ceiling> {
        let (tx, rx) = bounded(1);
        let id = {
            let mut w = lock(&self.waiting);
            if w.closed {
                return None;
            }
            if ask.incoming {
                let now = Instant::now();
                while w
                    .incoming_shown
                    .front()
                    .is_some_and(|t| now.saturating_duration_since(*t) >= HOUR)
                {
                    w.incoming_shown.pop_front();
                }
                let open = w.verifies.iter().filter(|v| v.2).count();
                if open >= INCOMING_OPEN_MAX || w.incoming_shown.len() >= INCOMING_PER_HOUR {
                    drop(w);
                    self.bus.update(|s| s.hint(INCOMING_FLOOD_HINT));
                    return None;
                }
                w.incoming_shown.push_back(now);
            }
            let id = NEXT_VERIFY.fetch_add(1, Ordering::Relaxed);
            w.verifies.push((id, tx, ask.incoming));
            id
        };
        let mut p = PeerPrompt {
            id,
            name: ask.name.clone(),
            unverified: !ask.name_local,
            fpr: ask.who.id().fpr(),
            sas: sas_bytes(&ask.sas),
            role: if ask.incoming {
                Ceiling::Viewer
            } else {
                Ceiling::Editor
            },
            incoming: ask.incoming,
            expires_ms: now_ms() + u64::try_from(ask.timeout.as_millis()).unwrap_or(u64::MAX),
            machine: ask.machine.clone(),
            os: ask.os.clone(),
            arch: ask.arch.clone(),
            ephemeral: ask.ephemeral,
            sandbox: ask.sandbox,
            project: String::new(),
            via: ask.via.as_ref().map_or("", via_word).to_owned(),
        };
        self.bus.update(|s| {
            p.project = s
                .project
                .as_ref()
                .map(|n| n.as_str().to_owned())
                .unwrap_or_default();
            s.peer_asks.push(p);
        });
        let granted = select! {
            recv(rx) -> v => v.ok().flatten(),
            recv(ask.cancel) -> _ => None,
            default(ask.timeout) => None,
        };
        lock(&self.waiting).verifies.retain(|(i, _, _)| *i != id);
        self.bus.update(|s| s.peer_asks.retain(|p| p.id != id));
        granted
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        crypto::trust::Identity,
        proto::{Name, hs::Role},
    };
    use std::thread;

    fn ask(incoming: bool, local: bool, timeout: Duration) -> PeerVerify {
        let id = Identity::generate().unwrap();
        PeerVerify {
            who: id.public.clone(),
            name: Name::new("laptop").unwrap(),
            name_local: local,
            sas: "ABCD-EFGH".into(),
            incoming,
            timeout,
            machine: String::new(),
            os: String::new(),
            arch: String::new(),
            ephemeral: false,
            sandbox: false,
            via: None,
            cancel: crossbeam_channel::never(),
        }
    }

    fn first_card(bus: &UiBus) -> PeerPrompt {
        loop {
            if let Some(c) = bus.read().peer_asks.first().cloned() {
                break c;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_withdrawn_compare_takes_its_card_down_at_once() {
        let (bus, _wake) = UiBus::new(Role::Guest);
        let p = Prompts::new(bus.clone());
        let (withdraw, cancel) = bounded::<()>(0);
        let q = p.clone();
        let t = thread::spawn(move || {
            q.verify(PeerVerify {
                cancel,
                ..ask(false, true, Duration::from_secs(60))
            })
        });
        first_card(&bus);
        let at = Instant::now();
        drop(withdraw);
        assert_eq!(t.join().unwrap(), None);
        assert!(
            at.elapsed() < Duration::from_secs(5),
            "it waited out its timeout"
        );
        assert!(bus.read().peer_asks.is_empty());
        assert!(lock(&p.waiting).verifies.is_empty());
    }

    #[test]
    fn a_card_carries_the_context_of_the_compare_and_the_sessions_project() {
        let (bus, _wake) = UiBus::new(Role::Guest);
        bus.update(|s| s.project = Name::new("web").ok());
        let p = Prompts::new(bus.clone());
        let q = p.clone();
        let t = thread::spawn(move || {
            q.verify(PeerVerify {
                machine: "m_42".into(),
                os: "linux".into(),
                arch: "x86_64".into(),
                ephemeral: true,
                sandbox: true,
                via: Some(Via::Local),
                ..ask(false, true, Duration::from_secs(60))
            })
        });
        let card = first_card(&bus);
        assert_eq!(card.machine, "m_42");
        assert_eq!((card.os.as_str(), card.arch.as_str()), ("linux", "x86_64"));
        assert!(card.ephemeral && card.sandbox);
        assert_eq!(card.project, "web");
        assert_eq!(card.via, "local");
        p.answer(&UiCmd::Verify(card.id, None));
        assert_eq!(t.join().unwrap(), None);
    }

    #[test]
    fn an_incoming_first_contact_offers_viewer_and_marks_a_server_name() {
        let (bus, _wake) = UiBus::new(Role::Guest);
        let p = Prompts::new(bus.clone());
        let q = p.clone();
        let t = thread::spawn(move || q.verify(ask(true, false, Duration::from_secs(20))));
        let card = loop {
            if let Some(c) = bus.read().peer_asks.first().cloned() {
                break c;
            }
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(card.role, Ceiling::Viewer);
        assert!(card.unverified);
        assert!(p.answer(&UiCmd::Verify(card.id, Some(card.role))));
        assert_eq!(t.join().unwrap(), Some(Ceiling::Viewer));
        let q = p.clone();
        let t = thread::spawn(move || q.verify(ask(false, true, Duration::from_secs(20))));
        let card = loop {
            if let Some(c) = bus.read().peer_asks.first().cloned() {
                break c;
            }
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(card.role, Ceiling::Editor);
        assert!(!card.unverified);
        p.answer(&UiCmd::Verify(card.id, None));
        assert_eq!(t.join().unwrap(), None);
    }

    #[test]
    fn incoming_first_contacts_past_the_caps_are_refused_without_a_card() {
        let (bus, _wake) = UiBus::new(Role::Guest);
        let p = Prompts::new(bus.clone());
        let waiting: Vec<_> = (0..INCOMING_OPEN_MAX)
            .map(|_| {
                let q = p.clone();
                thread::spawn(move || q.verify(ask(true, false, Duration::from_secs(60))))
            })
            .collect();
        while bus.read().peer_asks.len() < INCOMING_OPEN_MAX {
            thread::sleep(Duration::from_millis(5));
        }
        let t = Instant::now();
        assert_eq!(p.verify(ask(true, false, Duration::from_secs(60))), None);
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "the refusal waited for an answer"
        );
        assert_eq!(bus.read().peer_asks.len(), INCOMING_OPEN_MAX);
        assert!(bus.read().hints.contains(&INCOMING_FLOOD_HINT));
        for c in bus.read().peer_asks.clone() {
            p.answer(&UiCmd::Verify(c.id, None));
        }
        for w in waiting {
            assert_eq!(w.join().unwrap(), None);
        }
        // the hour's budget: two more fit, the next is refused at once
        for _ in 0..INCOMING_PER_HOUR - INCOMING_OPEN_MAX {
            assert_eq!(p.verify(ask(true, false, Duration::from_millis(10))), None);
        }
        let t = Instant::now();
        assert_eq!(p.verify(ask(true, false, Duration::from_secs(60))), None);
        assert!(t.elapsed() < Duration::from_secs(5));
        // a session this machine opens is never held to the incoming caps
        let q = p.clone();
        let out = thread::spawn(move || q.verify(ask(false, true, Duration::from_secs(60))));
        let card = loop {
            if let Some(c) = bus.read().peer_asks.first().cloned() {
                break c;
            }
            thread::sleep(Duration::from_millis(5));
        };
        p.answer(&UiCmd::Verify(card.id, Some(Ceiling::Editor)));
        assert_eq!(out.join().unwrap(), Some(Ceiling::Editor));
        p.close();
    }
}
