// views never keep their own copy; they read `ui.sess` and derive what they show from `State`
use super::{
    chrome::Tone,
    route::{ProjectRef, Scope},
};
use crate::{
    proto::hs::Role,
    tui::{
        ConnState, UiSnapshot, Via,
        view::{self, Phase},
    },
};
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Instant,
};

pub const LAN_FORGET_MS: u64 = 10 * 60_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Link {
    Lan,
    Direct,
    Relay,
    Cloud,
}

impl Link {
    pub fn word(self) -> &'static str {
        match self {
            Link::Lan => "lan",
            Link::Direct => "direct",
            Link::Relay => "relay",
            Link::Cloud => "cloud",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    Indexing,
    Dialing,
    Handshaking,
    Snapshot { done: u64, total: u64 },
    Mounting,
}

impl Step {
    pub fn word(&self) -> String {
        match self {
            Step::Indexing => "indexing".into(),
            Step::Dialing => "dialing".into(),
            Step::Handshaking => "handshake".into(),
            Step::Snapshot { done, total } if *total > 0 => {
                format!("snapshot {}%", (done.saturating_mul(100) / total).min(100))
            }
            Step::Snapshot { .. } => "snapshot".into(),
            Step::Mounting => "mounting".into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Connected {
    pub role: Role,
    pub link: Option<Link>,
    pub rtt_us: u64,
    pub peers: usize,
    pub live: usize,
    // peers that dropped and have not come back
    pub offline: usize,
    pub mount: Option<PathBuf>,
    // what keeps a healthy session busy: warming the cache, fetches in flight, guests catching up
    pub busy: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    Idle,
    // a cloud or relay session asked for and not up yet
    Starting {
        what: String,
    },
    // a guest looking for hosts on this network
    Discovering {
        found: usize,
    },
    Connecting {
        link: Option<Link>,
        step: Step,
        retry_at_ms: Option<u64>,
    },
    Pairing {
        code: String,
    },
    Connected(Connected),
    // the link is gone or failing and the session is trying to get it back
    Degraded {
        role: Role,
        why: String,
        since_ms: Option<u64>,
        retry_at_ms: Option<u64>,
    },
    Stopping,
    Stopped {
        error: Option<String>,
    },
}

impl State {
    pub fn word(&self) -> &'static str {
        match self {
            State::Idle => "idle",
            State::Starting { .. } => "starting",
            State::Discovering { .. } => "discovering",
            State::Connecting { .. } => "connecting",
            State::Pairing { .. } => "pairing",
            State::Connected(c) if c.role == Role::Host && c.peers == 0 => "waiting",
            State::Connected(c) if c.role == Role::Host && c.offline == c.peers => "offline",
            State::Connected(c) if c.role == Role::Host && c.live < c.peers => "connecting",
            State::Connected(_) => "live",
            State::Degraded { .. } => "reconnecting",
            State::Stopping => "stopping",
            State::Stopped { error: Some(_) } => "failed",
            State::Stopped { error: None } => "stopped",
        }
    }

    pub fn tone(&self) -> Tone {
        match self {
            State::Connected(c) if c.role == Role::Host && c.peers == 0 => Tone::Accent,
            State::Connected(c) if c.role == Role::Host && c.offline == c.peers => Tone::Err,
            State::Connected(c) if c.role == Role::Host && c.live < c.peers => Tone::Accent,
            State::Connected(_) => Tone::Ok,
            State::Degraded { .. } | State::Stopped { error: Some(_) } => Tone::Err,
            State::Stopping => Tone::Warn,
            State::Idle | State::Stopped { error: None } => Tone::Dim,
            _ => Tone::Accent,
        }
    }

    pub fn is_live(&self) -> bool {
        matches!(self, State::Connected(_))
    }

    // the state with the detail a header or list row can carry: "reconnecting, retry in 4s", "connecting: mounting"
    pub fn detail(&self, now_ms: u64) -> String {
        let retry = |at: &Option<u64>| {
            at.map(|a| format!(", retry in {}s", a.saturating_sub(now_ms).div_ceil(1000)))
                .unwrap_or_default()
        };
        match self {
            State::Connecting {
                step, retry_at_ms, ..
            } => format!("connecting: {}{}", step.word(), retry(retry_at_ms)),
            State::Discovering { found: 0 } => "discovering".into(),
            State::Discovering { found } => format!("discovering: {found} found"),
            State::Pairing { code } if code.is_empty() => "approval".into(),
            State::Pairing { code } => format!("pairing {code}"),
            State::Degraded { retry_at_ms, .. } => format!("reconnecting{}", retry(retry_at_ms)),
            other => other.word().into(),
        }
    }
}

pub fn link_of(s: &UiSnapshot) -> Option<Link> {
    match s.paths.iter().rev().find_map(|p| p.via) {
        Some(Via::Cloud) => Some(Link::Cloud),
        Some(Via::Relay) => Some(Link::Relay),
        Some(Via::Direct) => Some(Link::Direct),
        None if !s.paths.is_empty() => None,
        None if s.listen.is_some() => Some(Link::Lan),
        None => s
            .host_addr
            .as_deref()
            .is_some_and(|a| a.parse::<SocketAddr>().is_ok())
            .then_some(Link::Lan),
    }
}

// a relay or cloud session whose every path lost its carriers, with the newest time one of them changed
fn link_down(s: &UiSnapshot) -> Option<u64> {
    let down = !s.paths.is_empty()
        && s.paths
            .iter()
            .all(|p| p.via.is_none() && !p.relay_up && !p.direct_up);
    down.then(|| s.paths.iter().map(|p| p.since_ms).max().unwrap_or(0))
}

fn rtt_of(s: &UiSnapshot) -> u64 {
    let peer = s
        .peers
        .iter()
        .filter(|p| p.state == ConnState::Live)
        .map(|p| u64::from(p.rtt_us))
        .max()
        .unwrap_or(0);
    if peer > 0 {
        peer
    } else {
        s.paths.iter().map(|p| p.rtt_us).max().unwrap_or(0)
    }
}

// what a session is doing, from its snapshot alone; `stopping` is the console's own stop request
pub fn derive(s: &UiSnapshot, stopping: bool) -> State {
    if stopping {
        return State::Stopping;
    }
    let link = link_of(s);
    if s.load.is_some() {
        return State::Connecting {
            link,
            step: Step::Indexing,
            retry_at_ms: None,
        };
    }
    let live = s
        .peers
        .iter()
        .filter(|p| p.state == ConnState::Live)
        .count();
    let offline = s
        .peers
        .iter()
        .filter(|p| matches!(p.state, ConnState::Disconnected { .. }))
        .count();
    match s.role {
        Role::Host => {
            if let Some(p) = &s.pairing {
                return State::Pairing {
                    code: p.sas.as_ref().map(view::sas_text).unwrap_or_default(),
                };
            }
            if s.hints.contains(&crate::cloud::relay_host::HINT_OFFLINE) {
                return State::Degraded {
                    role: Role::Host,
                    why: "lost the link to proj cloud".into(),
                    since_ms: None,
                    retry_at_ms: None,
                };
            }
            let catching = s
                .peers
                .iter()
                .filter(|p| matches!(p.state, ConnState::Syncing { .. }))
                .count();
            let busy = (catching > 0).then(|| format!("{catching} catching up"));
            State::Connected(Connected {
                role: Role::Host,
                link,
                rtt_us: rtt_of(s),
                peers: s.peers.len(),
                live,
                offline,
                mount: None,
                busy,
            })
        }
        Role::Guest | Role::Peer => match view::phase(s) {
            Phase::Pick if s.discovering => State::Discovering {
                found: s.hosts.len(),
            },
            Phase::Pick => State::Connecting {
                link,
                step: Step::Dialing,
                retry_at_ms: s.retry_at_ms,
            },
            Phase::Connect => {
                let step = if s.peers.is_empty() {
                    Step::Dialing
                } else {
                    Step::Handshaking
                };
                State::Connecting {
                    link,
                    step,
                    retry_at_ms: s.retry_at_ms,
                }
            }
            Phase::Pair => {
                let code = s.peers.first().and_then(|p| match &p.state {
                    ConnState::Pairing { sas } => Some(view::sas_text(sas)),
                    _ => None,
                });
                State::Pairing {
                    code: code.unwrap_or_default(),
                }
            }
            Phase::Snapshot => {
                let (done, total) = match s.peers.first().map(|p| &p.state) {
                    Some(ConnState::Syncing { done, total }) => (*done, *total),
                    _ => (0, 0),
                };
                State::Connecting {
                    link,
                    step: Step::Snapshot { done, total },
                    retry_at_ms: None,
                }
            }
            Phase::Mount => State::Connecting {
                link,
                step: Step::Mounting,
                retry_at_ms: None,
            },
            Phase::Offline => {
                let (since, why) = match s.peers.first().map(|p| &p.state) {
                    Some(ConnState::Disconnected { since_ms, reason }) => (
                        Some(*since_ms),
                        reason
                            .clone()
                            .unwrap_or_else(|| "the link to the host dropped".into()),
                    ),
                    _ => (None, "the link to the host dropped".into()),
                };
                State::Degraded {
                    role: Role::Guest,
                    why,
                    since_ms: since,
                    retry_at_ms: s.retry_at_ms,
                }
            }
            Phase::Warm | Phase::Live => {
                if let Some(since) = link_down(s) {
                    return State::Degraded {
                        role: Role::Guest,
                        why: "the link to the host dropped".into(),
                        since_ms: Some(since),
                        retry_at_ms: s.retry_at_ms,
                    };
                }
                let busy = if s.guest.prefetch_total > 0
                    && s.guest.prefetch_done < s.guest.prefetch_total
                {
                    Some(format!(
                        "warming {} of {}",
                        s.guest.prefetch_done, s.guest.prefetch_total
                    ))
                } else {
                    (s.guest.inflight > 0)
                        .then(|| format!("{} fetches in flight", s.guest.inflight))
                };
                State::Connected(Connected {
                    role: Role::Guest,
                    link,
                    rtt_us: rtt_of(s),
                    peers: s.peers.len(),
                    live,
                    offline,
                    mount: s.mount.clone(),
                    busy,
                })
            }
        },
    }
}

// the project a session was started for: its id and name as the request named them, and its folder
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Owner {
    pub keys: Vec<String>,
    pub root: Option<PathBuf>,
    // the project as the console had it open, to open it again
    pub project: Option<ProjectRef>,
}

impl Owner {
    pub fn of(p: Option<&ProjectRef>) -> Self {
        let Some(p) = p else { return Self::default() };
        let mut keys = vec![p.name.clone()];
        keys.extend(p.id.clone());
        Self {
            keys,
            root: p.root.clone(),
            project: Some(p.clone()),
        }
    }

    pub fn with_key(mut self, k: &str) -> Self {
        if !k.is_empty() && !self.keys.iter().any(|x| x == k) {
            self.keys.push(k.to_owned());
        }
        self
    }

    pub fn with_root(mut self, r: &Path) -> Self {
        self.root = Some(r.to_path_buf());
        self
    }

    fn names(&self, p: &ProjectRef) -> bool {
        self.keys
            .iter()
            .any(|k| *k == p.name || p.id.as_deref() == Some(k.as_str()))
    }
}

fn same_dir(a: Option<&Path>, b: Option<&Path>) -> bool {
    matches!((a, b), (Some(a), Some(b)) if a == b)
}

// whether the session in `snap` started for `owner` is this scope's session; the dashboard sees every session
fn belongs(owner: &Owner, snap: &UiSnapshot, scope: &Scope) -> bool {
    let Some(p) = &scope.project else { return true };
    let root = p.root.as_deref();
    owner.names(p)
        || same_dir(owner.root.as_deref(), root)
        || same_dir(snap.root.as_deref(), root)
        || same_dir(snap.mount.as_deref(), root)
        || (owner.keys.is_empty() && snap.project.as_ref().is_some_and(|n| n.as_str() == p.name))
}

pub struct Own {
    pub snap: UiSnapshot,
    pub owner: Owner,
    pub since: Instant,
    pub stopping: bool,
}

impl Own {
    pub fn state(&self) -> State {
        derive(&self.snap, self.stopping)
    }

    // the project name to show for it
    pub fn label(&self) -> String {
        let named = self.owner.project.as_ref().map(|p| p.name.clone());
        named
            .or_else(|| self.snap.project.as_ref().map(|n| n.as_str().to_owned()))
            .or_else(|| self.owner.keys.first().cloned())
            .unwrap_or_else(|| "a project".into())
    }

    // the project to open to get back to this session
    pub fn project_ref(&self) -> ProjectRef {
        let dir = self.snap.root.clone().or_else(|| self.snap.mount.clone());
        match &self.owner.project {
            Some(p) => ProjectRef {
                root: p.root.clone().or(dir),
                ..p.clone()
            },
            None => ProjectRef {
                id: None,
                name: self.label(),
                root: dir,
                mode: None,
            },
        }
    }
}

pub struct Starting {
    pub what: String,
    pub since: Instant,
    pub owner: Owner,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ended {
    pub owner: Owner,
    pub error: Option<String>,
    pub at_ms: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CloudHost {
    // cloud or relay
    pub mode: String,
    pub online: bool,
    pub machine: Option<String>,
    pub machine_id: Option<String>,
    pub since: Option<String>,
    pub guests: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LanHost {
    pub fullname: String,
    // the advert's claimed name is unproven and never shown
    pub machine: String,
    pub addr: SocketAddr,
    pub since_ms: u64,
    // the fingerprint the advert carries
    pub fpr: [u8; 8],
    // the fingerprint matches a host key this machine has paired with
    pub trusted: bool,
}

impl LanHost {
    pub fn short_fpr(&self) -> String {
        short_fpr(&self.fpr)
    }
}

pub fn short_fpr(fpr: &[u8; 8]) -> String {
    crate::crypto::trust::hex(&fpr[..4])
}

// who else hosts the project in scope, so the user never has to guess
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Presence {
    // the project these answers are for, by id or name
    pub key: Option<String>,
    pub cloud: Option<CloudHost>,
    pub cloud_err: Option<String>,
    pub lan: Vec<LanHost>,
    // whether a lan browse runs for it, and whether every source that can answer has answered at least once
    pub lan_on: bool,
    pub asked: bool,
}

// the one line a page leads with when nothing syncs here
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Hosted {
    Cloud {
        guests: u32,
    },
    // `since` is unix seconds: when the relay host came online, or when this machine first heard the lan host
    Machine {
        name: String,
        link: Link,
        since: Option<u64>,
        mine: bool,
    },
    // a lan advert whose key this machine has not paired with: its claimed name is not shown
    Unpaired {
        fpr: String,
        since: Option<u64>,
    },
    Nobody,
    Unknown,
}

impl Hosted {
    pub fn title(&self) -> String {
        match self {
            Hosted::Cloud { .. } => "Hosted on proj cloud".into(),
            Hosted::Machine {
                name,
                link,
                mine: true,
                ..
            } => format!("Hosted by {name} ({}, this machine)", link.word()),
            Hosted::Machine { name, link, .. } => format!("Hosted by {name} ({})", link.word()),
            Hosted::Unpaired { fpr, .. } => format!("Unpaired host on this network ({fpr})"),
            Hosted::Nobody => "Nobody is hosting".into(),
            Hosted::Unknown => "Checking who hosts it".into(),
        }
    }

    pub fn tone(&self) -> Tone {
        match self {
            Hosted::Cloud { .. } | Hosted::Machine { .. } => Tone::Ok,
            Hosted::Unpaired { .. } => Tone::Warn,
            Hosted::Nobody => Tone::Dim,
            Hosted::Unknown => Tone::Accent,
        }
    }
}

impl Presence {
    pub fn for_scope(scope: &Scope) -> Option<String> {
        scope
            .project
            .as_ref()
            .map(|p| p.id.clone().unwrap_or_else(|| p.name.clone()))
    }

    // every place the project is served from, best first: proj cloud, the relay host, then lan hosts
    pub fn hosts(&self, my_machine: Option<&str>) -> Vec<Hosted> {
        let mut v = Vec::new();
        if let Some(c) = self.cloud.as_ref().filter(|c| c.online) {
            if c.mode == "cloud" {
                v.push(Hosted::Cloud { guests: c.guests });
            } else {
                let mine = my_machine.is_some() && c.machine_id.as_deref() == my_machine;
                let name = c
                    .machine
                    .clone()
                    .unwrap_or_else(|| "another machine".into());
                let since = c
                    .since
                    .as_deref()
                    .and_then(crate::tui::views::common::parse_rfc3339);
                v.push(Hosted::Machine {
                    name,
                    link: Link::Relay,
                    since,
                    mine,
                });
            }
        }
        // paired hosts first: only they are named and offered as the way in
        for h in self.lan.iter().filter(|h| h.trusted) {
            v.push(Hosted::Machine {
                name: h.machine.clone(),
                link: Link::Lan,
                since: Some(h.since_ms / 1000),
                mine: false,
            });
        }
        for h in self.lan.iter().filter(|h| !h.trusted) {
            v.push(Hosted::Unpaired {
                fpr: h.short_fpr(),
                since: Some(h.since_ms / 1000),
            });
        }
        v
    }

    // the headline: the best host, nobody once every source answered, or still checking
    pub fn hosted(&self, my_machine: Option<&str>) -> Hosted {
        if let Some(h) = self.hosts(my_machine).into_iter().next() {
            return h;
        }
        if self.asked || self.cloud_err.is_some() {
            Hosted::Nobody
        } else {
            Hosted::Unknown
        }
    }

    pub fn lan_added(&mut self, h: LanHost) -> bool {
        match self.lan.iter_mut().find(|x| x.fullname == h.fullname) {
            Some(x)
                if x.addr == h.addr
                    && x.machine == h.machine
                    && x.fpr == h.fpr
                    && x.trusted == h.trusted =>
            {
                false
            }
            Some(x) => {
                x.addr = h.addr;
                x.machine = h.machine;
                x.fpr = h.fpr;
                x.trusted = h.trusted;
                true
            }
            None => {
                self.lan.push(h);
                true
            }
        }
    }

    pub fn lan_removed(&mut self, fullname: &str) -> bool {
        let n = self.lan.len();
        self.lan.retain(|h| h.fullname != fullname);
        n != self.lan.len()
    }
}

pub static NONE: Sessions = Sessions {
    own: None,
    starting: None,
    attached: None,
    ended: None,
    presence: Presence {
        key: None,
        cloud: None,
        cloud_err: None,
        lan: Vec::new(),
        lan_on: false,
        asked: false,
    },
    machine_id: None,
};

#[derive(Default)]
pub struct Sessions {
    own: Option<Own>,
    starting: Option<Starting>,
    // a session of another process on this machine, for the folder it runs in
    attached: Option<UiSnapshot>,
    ended: Option<Ended>,
    pub presence: Presence,
    // this machine's id on proj cloud, to tell its own relay hosting apart
    pub machine_id: Option<String>,
}

impl Sessions {
    pub fn request(&mut self, what: String, owner: Owner, now: Instant) {
        self.starting = Some(Starting {
            what,
            since: now,
            owner,
        });
        self.ended = None;
    }

    pub fn failed(&mut self, why: String, now_ms: u64) {
        let owner = self.starting.take().map(|s| s.owner).unwrap_or_default();
        self.ended = Some(Ended {
            owner,
            error: Some(why),
            at_ms: now_ms,
        });
    }

    // a session of this process is up; a pending request names its project, else `owner` does
    pub fn started(&mut self, snap: UiSnapshot, owner: Owner, now: Instant) {
        let owner = self.starting.take().map_or(owner, |s| s.owner);
        self.own = Some(Own {
            snap,
            owner,
            since: now,
            stopping: false,
        });
        self.ended = None;
    }

    pub fn update(&mut self, snap: UiSnapshot) -> bool {
        match self.own.as_mut() {
            Some(o) => {
                o.snap = snap;
                true
            }
            None => false,
        }
    }

    pub fn stop(&mut self) -> bool {
        match self.own.as_mut() {
            Some(o) if !o.stopping => {
                o.stopping = true;
                true
            }
            _ => false,
        }
    }

    pub fn end(&mut self, error: Option<String>, now_ms: u64) {
        let owner = self.own.take().map(|o| o.owner).unwrap_or_default();
        self.ended = Some(Ended {
            owner,
            error,
            at_ms: now_ms,
        });
    }

    // a read of the session running in the scope's folder, by another process; one for another folder is dropped
    pub fn attach(&mut self, snap: Option<UiSnapshot>, scope: &Scope) -> bool {
        let root = scope.root();
        let fresh = snap.filter(|s| {
            root.is_some()
                && (same_dir(s.root.as_deref(), root) || same_dir(s.mount.as_deref(), root))
        });
        // the console's own session answers its control socket too; it is not another process
        let fresh = fresh.filter(|s| {
            !self
                .own
                .as_ref()
                .is_some_and(|o| o.snap.root == s.root && o.snap.mount == s.mount)
        });
        if self.attached == fresh {
            return false;
        }
        self.attached = fresh;
        true
    }

    // the project in scope changed: what was read or detected for the old one is not this one's
    pub fn rescope(&mut self, scope: &Scope) {
        self.attached = None;
        if self.presence.key != Presence::for_scope(scope) {
            self.presence = Presence {
                key: Presence::for_scope(scope),
                ..Presence::default()
            };
        }
    }

    pub fn own(&self) -> Option<&Own> {
        self.own.as_ref()
    }

    pub fn own_snap(&self) -> Option<&UiSnapshot> {
        self.own.as_ref().map(|o| &o.snap)
    }

    // the session of this process, when it is the scope's session
    pub fn own_in(&self, scope: &Scope) -> Option<&UiSnapshot> {
        self.own
            .as_ref()
            .filter(|o| belongs(&o.owner, &o.snap, scope))
            .map(|o| &o.snap)
    }

    // the session of this process running for another project than the one in scope
    pub fn background(&self, scope: &Scope) -> Option<&Own> {
        self.own
            .as_ref()
            .filter(|o| !belongs(&o.owner, &o.snap, scope))
    }

    pub fn attached(&self) -> Option<&UiSnapshot> {
        self.attached.as_ref()
    }

    pub fn starting(&self) -> Option<&Starting> {
        self.starting.as_ref()
    }

    pub fn starting_in(&self, scope: &Scope) -> Option<&Starting> {
        let p = scope.project.as_ref();
        self.starting.as_ref().filter(|s| {
            p.is_none_or(|p| {
                s.owner.names(p) || same_dir(s.owner.root.as_deref(), p.root.as_deref())
            })
        })
    }

    pub fn ended_in(&self, scope: &Scope) -> Option<&Ended> {
        let p = scope.project.as_ref();
        self.ended.as_ref().filter(|e| {
            p.is_none_or(|p| {
                e.owner.names(p) || same_dir(e.owner.root.as_deref(), p.root.as_deref())
            })
        })
    }

    // the state of the scope's session, whichever kind it is
    pub fn state(&self, scope: &Scope) -> State {
        if let Some(o) = self
            .own
            .as_ref()
            .filter(|o| belongs(&o.owner, &o.snap, scope))
        {
            return o.state();
        }
        if let Some(s) = self.starting_in(scope) {
            return State::Starting {
                what: s.what.clone(),
            };
        }
        if let Some(a) = &self.attached {
            return derive(a, false);
        }
        match self.ended_in(scope) {
            Some(e) => State::Stopped {
                error: e.error.clone(),
            },
            None => State::Idle,
        }
    }

    pub fn busy(&self) -> bool {
        self.own.is_some() || self.starting.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        proto::Name,
        tui::{PairPrompt, PeerPath, PeerView},
    };

    fn guest() -> UiSnapshot {
        let mut s = UiSnapshot::new(Role::Guest);
        s.project = Name::new("site").ok();
        s.host_addr = Some("proj.sh/site".into());
        s.mount = Some(PathBuf::from("/mnt/site"));
        s
    }

    fn peer(state: ConnState) -> PeerView {
        PeerView {
            id: 1,
            name: Name::new("host").unwrap(),
            fpr: [1; 8],
            state,
            rtt_us: 3000,
        }
    }

    fn path(via: Option<Via>, up: bool) -> PeerPath {
        PeerPath {
            id: 1,
            peer: None,
            via,
            rtt_us: 3000,
            relay_up: up,
            direct_up: false,
            upgradable: true,
            since_ms: 77,
        }
    }

    fn scope(id: &str, name: &str, root: Option<&str>) -> Scope {
        Scope {
            project: Some(ProjectRef {
                id: Some(id.into()),
                name: name.into(),
                root: root.map(PathBuf::from),
                mode: None,
            }),
        }
    }

    #[test]
    fn a_guest_walks_discovering_connecting_pairing_snapshot_mounting_then_live() {
        let mut s = guest();
        s.host_addr = None;
        s.discovering = true;
        assert_eq!(derive(&s, false), State::Discovering { found: 0 });
        s.discovering = false;
        s.host_addr = Some("10.0.0.2:7000".into());
        s.retry_at_ms = Some(9_000);
        assert_eq!(
            derive(&s, false),
            State::Connecting {
                link: Some(Link::Lan),
                step: Step::Dialing,
                retry_at_ms: Some(9_000)
            }
        );
        s.retry_at_ms = None;
        s.peers.push(peer(ConnState::Pairing { sas: *b"AB12CD34" }));
        assert_eq!(
            derive(&s, false),
            State::Pairing {
                code: "AB12-CD34".into()
            }
        );
        s.peers[0].state = ConnState::Syncing { done: 1, total: 4 };
        assert_eq!(derive(&s, false).detail(0), "connecting: snapshot 25%");
        s.peers[0].state = ConnState::Live;
        assert!(matches!(
            derive(&s, false),
            State::Connecting {
                step: Step::Mounting,
                ..
            }
        ));
        s.mounted = true;
        let State::Connected(c) = derive(&s, false) else {
            panic!("live")
        };
        assert_eq!(
            (c.role, c.link, c.rtt_us, c.mount.as_deref()),
            (
                Role::Guest,
                Some(Link::Lan),
                3000,
                Some(Path::new("/mnt/site"))
            )
        );
        assert_eq!(
            derive(&s, true),
            State::Stopping,
            "a stop request wins over every other state"
        );
    }

    #[test]
    fn a_dropped_link_is_degraded_never_live() {
        let mut s = guest();
        s.mounted = true;
        s.peers.push(peer(ConnState::Live));
        s.paths.push(path(Some(Via::Cloud), true));
        assert!(derive(&s, false).is_live());
        assert_eq!(link_of(&s), Some(Link::Cloud));
        s.paths[0] = path(None, false);
        let st = derive(&s, false);
        assert!(
            matches!(
                st,
                State::Degraded {
                    role: Role::Guest,
                    since_ms: Some(77),
                    ..
                }
            ),
            "{st:?}"
        );
        assert_eq!(st.word(), "reconnecting");
        s.paths[0] = path(None, true);
        assert!(
            derive(&s, false).is_live(),
            "a carrier that is up but not chosen yet still carries"
        );
        s.peers[0].state = ConnState::Disconnected {
            since_ms: 5,
            reason: Some("the host went away".into()),
        };
        s.retry_at_ms = Some(14_000);
        let st = derive(&s, false);
        assert_eq!(
            st,
            State::Degraded {
                role: Role::Guest,
                why: "the host went away".into(),
                since_ms: Some(5),
                retry_at_ms: Some(14_000)
            }
        );
        assert_eq!(st.detail(10_000), "reconnecting, retry in 4s");
    }

    #[test]
    fn a_host_waits_pairs_goes_live_and_degrades_when_its_cloud_link_drops() {
        let mut s = UiSnapshot::new(Role::Host);
        s.listen = Some("0.0.0.0:7000".parse().unwrap());
        assert_eq!(derive(&s, false).word(), "waiting");
        s.pairing = Some(PairPrompt {
            peer: 1,
            name: Name::new("g").unwrap(),
            sas: Some(*b"ABCDEFGH"),
            expires_ms: 0,
            relay: None,
        });
        assert_eq!(
            derive(&s, false),
            State::Pairing {
                code: "ABCD-EFGH".into()
            }
        );
        s.pairing = None;
        s.peers.push(peer(ConnState::Live));
        let State::Connected(c) = derive(&s, false) else {
            panic!("live")
        };
        assert_eq!((c.peers, c.live, c.link), (1, 1, Some(Link::Lan)));
        s.hints.push(crate::cloud::relay_host::HINT_OFFLINE);
        assert!(matches!(
            derive(&s, false),
            State::Degraded {
                role: Role::Host,
                ..
            }
        ));
    }

    #[test]
    fn the_own_session_belongs_to_its_project_and_runs_in_the_background_elsewhere() {
        let t0 = Instant::now();
        let mut ss = Sessions::default();
        let here = scope("p1", "site", None);
        let other = scope("p2", "web", None);
        ss.request(
            "joining site from proj cloud".into(),
            Owner::of(here.project.as_ref()).with_key("p1"),
            t0,
        );
        assert_eq!(
            ss.state(&here),
            State::Starting {
                what: "joining site from proj cloud".into()
            }
        );
        assert_eq!(
            ss.state(&other),
            State::Idle,
            "a start for one project is not another's"
        );
        ss.started(guest(), Owner::default(), t0);
        assert!(ss.own_in(&here).is_some());
        assert!(ss.own_in(&other).is_none());
        assert!(ss.background(&other).is_some_and(|o| o.label() == "site"));
        assert!(
            ss.own_in(&Scope::default()).is_some(),
            "the dashboard shows every session"
        );
        assert!(matches!(ss.state(&here), State::Connecting { .. }));
        assert_eq!(ss.state(&other), State::Idle);
        let mounted = scope("p9", "renamed", Some("/mnt/site"));
        assert!(
            ss.own_in(&mounted).is_some(),
            "a scope opened on the mount is the session's project"
        );
        assert!(ss.stop());
        assert!(!ss.stop(), "one stop request");
        assert_eq!(ss.state(&here), State::Stopping);
        ss.end(Some("unmount failed".into()), 1);
        assert!(ss.own().is_none());
        assert_eq!(
            ss.state(&here),
            State::Stopped {
                error: Some("unmount failed".into())
            }
        );
        assert_eq!(ss.state(&other), State::Idle);
        ss.request("x".into(), Owner::of(here.project.as_ref()), t0);
        ss.failed("no network".into(), 2);
        assert!(ss.starting().is_none());
        assert_eq!(
            ss.state(&here),
            State::Stopped {
                error: Some("no network".into())
            }
        );
    }

    #[test]
    fn an_attached_read_is_kept_only_for_the_folder_in_scope_and_dropped_on_rescope() {
        let mut ss = Sessions::default();
        let here = scope("p1", "site", Some("/mnt/site"));
        let elsewhere = scope("p1", "site", Some("/src/other"));
        assert!(
            !ss.attach(Some(guest()), &elsewhere),
            "a read for another folder is dropped"
        );
        assert!(ss.attached().is_none());
        assert!(ss.attach(Some(guest()), &here));
        assert!(
            !ss.attach(Some(guest()), &here),
            "the same read changes nothing"
        );
        assert!(matches!(ss.state(&here), State::Connecting { .. }));
        ss.rescope(&scope("p2", "web", None));
        assert!(
            ss.attached().is_none(),
            "a new scope forgets the old folder's session"
        );
        assert!(ss.attach(Some(guest()), &here));
        assert!(ss.attach(None, &here), "the session there ended");
        ss.started(guest(), Owner::of(here.project.as_ref()), Instant::now());
        assert!(
            !ss.attach(Some(guest()), &here),
            "the console's own session is not another process"
        );
    }

    #[test]
    fn presence_names_the_best_host_and_nobody_only_once_asked() {
        let mut p = Presence::default();
        assert_eq!(p.hosted(None), Hosted::Unknown);
        p.asked = true;
        p.cloud = Some(CloudHost {
            mode: "relay".into(),
            online: false,
            ..CloudHost::default()
        });
        assert_eq!(p.hosted(None), Hosted::Nobody);
        assert_eq!(p.hosted(None).title(), "Nobody is hosting");
        assert!(p.lan_added(LanHost {
            fullname: "site-ab._proj._tcp.local.".into(),
            machine: "studio".into(),
            addr: "10.0.0.3:7000".parse().unwrap(),
            since_ms: 1,
            fpr: [1; 8],
            trusted: true
        }));
        assert!(!p.lan_added(LanHost {
            fullname: "site-ab._proj._tcp.local.".into(),
            machine: "studio".into(),
            addr: "10.0.0.3:7000".parse().unwrap(),
            since_ms: 2,
            fpr: [1; 8],
            trusted: true
        }));
        assert_eq!(p.hosted(None).title(), "Hosted by studio (lan)");
        p.cloud = Some(CloudHost {
            mode: "relay".into(),
            online: true,
            machine: Some("mini".into()),
            machine_id: Some("m1".into()),
            since: Some("2026-11-30T10:00:00Z".into()),
            guests: 1,
        });
        assert_eq!(p.hosted(None).title(), "Hosted by mini (relay)");
        assert_eq!(
            p.hosted(Some("m1")).title(),
            "Hosted by mini (relay, this machine)"
        );
        assert_eq!(p.hosts(None).len(), 2);
        p.cloud = Some(CloudHost {
            mode: "cloud".into(),
            online: true,
            ..CloudHost::default()
        });
        assert_eq!(p.hosted(None).title(), "Hosted on proj cloud");
        assert!(p.lan_removed("site-ab._proj._tcp.local."));
        assert!(!p.lan_removed("site-ab._proj._tcp.local."));
    }
}
