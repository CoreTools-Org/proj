use super::{
    BATCH_MAX, Body, Bytes, CHUNK_MAX, Hash32, INLINE_MAX, Name, PATH_MAX, RANGE_UNIT, RelPath,
    ReqId, ensure,
};
use crate::cloud::driver::SIGNAL_MAX;
use serde::{Deserialize, Serialize};

pub const PEER_PROTO: u16 = 2;
pub const OUT_MAX: usize = 32 << 10;
pub const INPUT_MAX: usize = 64 << 10;
pub const SEG_MAX: usize = CHUNK_MAX;
// bytes of one spliced lan session a side may have in flight towards the other before it hears a credit
pub const SPLICE_WINDOW: u32 = 2 << 20;
pub const ARGV_MAX: usize = 256;
pub const ARGV_BYTES_MAX: usize = 32 << 10;
pub const SHELL_MAX: usize = 32 << 10;
pub const ENV_MAX: usize = 64;
pub const ENV_VALUE_MAX: usize = 32 << 10;
pub const RING_MAX: u32 = 64 << 20;
pub const CREDIT_MAX: u32 = 64 << 20;
pub const NODES_MAX: usize = 1_024;
pub const JOBS_LIST_MAX: usize = BATCH_MAX;
pub const OFFERS_MAX: usize = 4_096;
pub const CMD_PREVIEW_MAX: usize = 128;
pub const OBJ_MAX: u64 = 4 << 30;
pub const CPUS_MAX: u32 = 4_096;
pub const JOBS_MAX: u32 = 10_000;
pub const EXEC_MODE_MAX: usize = 16;
pub const VERSION_MAX: usize = 32;

pub type JobId = u64;
pub type SessionId = [u8; 16];
pub type KeyIdB = [u8; 32];

// random, never sequential, so a job id guessed or leaked by one caller names nothing of another's
pub fn new_job_id() -> Result<JobId, getrandom::Error> {
    loop {
        let mut b = [0u8; 8];
        getrandom::fill(&mut b)?;
        let id = u64::from_le_bytes(b);
        if id != 0 {
            return Ok(id);
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct ObjId(pub [u8; 16]);

impl ObjId {
    pub fn random() -> Result<Self, getrandom::Error> {
        let mut b = [0u8; 16];
        getrandom::fill(&mut b)?;
        Ok(Self(b))
    }

    pub fn to_hex(&self) -> String {
        crate::crypto::trust::hex(&self.0)
    }

    pub fn from_hex(s: &str) -> Option<Self> {
        let b = s.as_bytes();
        if b.len() != 32 {
            return None;
        }
        let nib = |c: u8| match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            _ => None,
        };
        let mut out = [0u8; 16];
        for (o, pair) in out.iter_mut().zip(b.as_chunks::<2>().0) {
            *o = (nib(pair[0])? << 4) | nib(pair[1])?;
        }
        Some(Self(out))
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Access {
    Viewer,
    Editor,
    Owner,
}

// what a node reports about itself; advisory, never trusted for anything
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct Beacon {
    pub seq: u64,
    pub cpus: u32,
    pub load1_milli: u32,
    pub cpu_free_milli: u32,
    pub mem_total: u64,
    pub mem_avail: u64,
    pub jobs_running: u32,
    pub jobs_max: u32,
    pub exec_mode: String,
    pub pty: bool,
    pub version: String,
}

fn token(s: &str, max: usize, extra: &[char]) -> bool {
    !s.is_empty()
        && s.len() <= max
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || extra.contains(&c))
}

impl Beacon {
    // the same bounds the server holds a beacon to
    pub fn validate(&self) -> Result<(), &'static str> {
        ensure((1..=CPUS_MAX).contains(&self.cpus), "beacon cpus")?;
        ensure(self.cpu_free_milli <= self.cpus * 1000, "beacon free cpu")?;
        ensure(self.mem_avail <= self.mem_total, "beacon memory")?;
        ensure(
            self.jobs_running <= JOBS_MAX && self.jobs_max <= JOBS_MAX,
            "beacon jobs",
        )?;
        ensure(
            token(&self.exec_mode, EXEC_MODE_MAX, &['-', '_']),
            "beacon exec mode",
        )?;
        ensure(
            token(&self.version, VERSION_MAX, &['.', '-', '+']),
            "beacon version",
        )
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct NodeView {
    pub key: KeyIdB,
    pub name: Name,
    pub os: Name,
    pub arch: Name,
    pub access: Access,
    pub ephemeral: bool,
    pub beacon: Option<Beacon>,
    pub stale: bool,
}

impl NodeView {
    pub fn validate(&self) -> Result<(), &'static str> {
        self.beacon.as_ref().map_or(Ok(()), Beacon::validate)
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Caps {
    pub exec: bool,
    pub pty: bool,
    pub shared: bool,
    pub mem_limit: bool,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct Inv {
    pub os: Name,
    pub arch: Name,
    pub caps: Caps,
    pub beacon: Beacon,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sig {
    Int,
    Term,
    Kill,
    Hup,
    Quit,
    Usr1,
    Usr2,
}

// the wire value of each is the stream number of an `Out` frame: 0 out, 1 err, 2 pty
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stream {
    Out,
    Err,
    Pty,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Scope {
    Temp,
    Project,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub enum Cmd {
    Argv(Vec<String>),
    Shell(String),
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub enum Cwd {
    Project(RelPath),
    Abs(String),
    Home,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Limits {
    pub wall_s: Option<u32>,
    pub cpu_s: Option<u32>,
    pub mem: Option<u64>,
    pub ring: Option<u32>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct SpawnReq {
    pub cmd: Cmd,
    pub cwd: Cwd,
    pub env: Vec<(Name, String)>,
    pub stdin: bool,
    // rows, cols
    pub pty: Option<(u16, u16)>,
    pub limits: Limits,
    pub label: Option<Name>,
    // a retry after a dropped link carries the same nonce and gets the same job back
    pub nonce: [u8; 16],
}

fn no_nul(s: &str) -> bool {
    !s.as_bytes().contains(&0)
}

impl Cmd {
    pub fn validate(&self) -> Result<(), &'static str> {
        match self {
            Self::Argv(argv) => {
                ensure(!argv.is_empty() && argv.len() <= ARGV_MAX, "argv length")?;
                ensure(
                    argv.iter().map(String::len).sum::<usize>() <= ARGV_BYTES_MAX,
                    "argv bytes",
                )?;
                ensure(argv.first().is_some_and(|a| !a.is_empty()), "argv program")?;
                ensure(argv.iter().all(|a| no_nul(a)), "argv nul")
            }
            Self::Shell(s) => {
                ensure(!s.is_empty() && s.len() <= SHELL_MAX, "shell command")?;
                ensure(no_nul(s), "shell nul")
            }
        }
    }
}

impl Cwd {
    pub fn validate(&self) -> Result<(), &'static str> {
        match self {
            Self::Abs(p) => ensure(
                !p.is_empty() && p.len() <= PATH_MAX && no_nul(p),
                "absolute cwd",
            ),
            Self::Project(_) | Self::Home => Ok(()),
        }
    }
}

impl SpawnReq {
    pub fn validate(&self) -> Result<(), &'static str> {
        self.cmd.validate()?;
        self.cwd.validate()?;
        ensure(self.env.len() <= ENV_MAX, "env entries")?;
        for (i, (k, v)) in self.env.iter().enumerate() {
            ensure(!k.as_str().contains('='), "env name")?;
            ensure(v.len() <= ENV_VALUE_MAX && no_nul(v), "env value")?;
            ensure(
                self.env[..i].iter().all(|(o, _)| o != k),
                "duplicate env name",
            )?;
        }
        if let Some((rows, cols)) = self.pty {
            ensure(rows != 0 && cols != 0, "pty size")?;
        }
        ensure(self.limits.ring.is_none_or(|r| r <= RING_MAX), "ring size")
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub enum PeerOp {
    Inventory,
    Jobs {
        mine: bool,
    },
    Spawn(SpawnReq),
    Attach {
        job: JobId,
        from: u64,
        credit: u32,
        input: bool,
    },
    Detach {
        job: JobId,
    },
    Input {
        job: JobId,
        data: Bytes,
        eof: bool,
    },
    Signal {
        job: JobId,
        sig: Sig,
    },
    Resize {
        job: JobId,
        rows: u16,
        cols: u16,
    },
    Wait {
        job: JobId,
        timeout_ms: u32,
    },
    Forget {
        job: JobId,
    },
    SharedList,
    SharedStat {
        id: ObjId,
    },
    SharedPull {
        id: ObjId,
        range: Option<(u64, u32)>,
    },
    SharedDelete {
        id: ObjId,
    },
}

impl PeerOp {
    pub fn validate(&self) -> Result<(), &'static str> {
        match self {
            Self::Spawn(req) => req.validate(),
            Self::Attach { credit, .. } => ensure(*credit <= CREDIT_MAX, "attach credit"),
            Self::Input { data, .. } => ensure(data.0.len() <= INPUT_MAX, "input data"),
            Self::Resize { rows, cols, .. } => ensure(*rows != 0 && *cols != 0, "resize"),
            Self::SharedPull {
                range: Some((off, len)),
                ..
            } => ensure(*off <= OBJ_MAX && *len <= RANGE_UNIT, "pull range"),
            Self::Inventory
            | Self::Jobs { .. }
            | Self::Detach { .. }
            | Self::Signal { .. }
            | Self::Wait { .. }
            | Self::Forget { .. }
            | Self::SharedList
            | Self::SharedStat { .. }
            | Self::SharedPull { range: None, .. }
            | Self::SharedDelete { .. } => Ok(()),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum ExitReason {
    Normal,
    Killed,
    Wall,
    Cpu,
    Mem,
    NodeQuit,
    SpawnFailed,
    CallerRevoked,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub struct ExitInfo {
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub reason: ExitReason,
    pub started_ms: u64,
    pub ended_ms: u64,
    pub out_bytes: u64,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum JobState {
    // waiting for the target's operator to approve
    Pending,
    Running,
    Exited(ExitInfo),
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refusal {
    Denied,
    TimedOut,
    Policy,
    Limit,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct JobView {
    pub job: JobId,
    pub caller: KeyIdB,
    pub label: Option<Name>,
    // a prefix of the command line, cut by the target
    pub cmd: String,
    pub state: JobState,
    pub created_ms: u64,
    pub pty: bool,
    pub first: u64,
    pub end: u64,
}

impl JobView {
    pub fn validate(&self) -> Result<(), &'static str> {
        ensure(self.cmd.len() <= CMD_PREVIEW_MAX, "job command")?;
        ensure(self.first <= self.end, "job ring")
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct Offer {
    pub id: ObjId,
    pub name: Name,
    pub size: u64,
    // blake3 of the plain content
    pub hash: Hash32,
    pub scope: Scope,
    pub created: u64,
    pub expires: Option<u64>,
    pub publisher: KeyIdB,
}

impl Offer {
    pub fn validate(&self) -> Result<(), &'static str> {
        ensure(self.size <= OBJ_MAX, "offer size")?;
        ensure(
            self.expires.is_none_or(|e| e >= self.created),
            "offer expiry",
        )
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub enum PeerReply {
    Inventory(Inv),
    Spawned {
        job: JobId,
        state: JobState,
    },
    Jobs(Vec<JobView>),
    Attached {
        job: JobId,
        first: u64,
        end: u64,
        dropped: u64,
    },
    Waited(Option<ExitInfo>),
    SharedList(Vec<Offer>),
    SharedStat(Offer),
    SharedBody {
        offer: Offer,
        body: Body,
    },
    Done,
}

impl PeerReply {
    pub fn validate(&self) -> Result<(), &'static str> {
        match self {
            Self::Inventory(inv) => inv.beacon.validate(),
            Self::Jobs(jobs) => {
                ensure(jobs.len() <= JOBS_LIST_MAX, "job list")?;
                jobs.iter().try_for_each(JobView::validate)
            }
            Self::Attached { first, end, .. } => ensure(first <= end, "attached range"),
            Self::SharedList(offers) => {
                ensure(offers.len() <= OFFERS_MAX, "offer list")?;
                offers.iter().try_for_each(Offer::validate)
            }
            Self::SharedStat(offer) => offer.validate(),
            Self::SharedBody { offer, body } => {
                offer.validate()?;
                match body {
                    Body::Empty => Ok(()),
                    Body::Inline(b) => ensure(
                        b.0.len() <= INLINE_MAX && b.0.len() as u64 <= offer.size,
                        "shared inline body",
                    ),
                    Body::Stream { len } => ensure(*len <= offer.size, "shared stream body"),
                    Body::Delta { .. } => Err("shared body delta"),
                }
            }
            Self::Spawned { .. } | Self::Waited(_) | Self::Done => Ok(()),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum PeerErr {
    Denied,
    Viewer,
    Busy,
    NotFound,
    Limit,
    Unsupported,
    Io,
    Invalid,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum JobEvent {
    Started { job: JobId, pid: u32 },
    Exited { job: JobId, exit: ExitInfo },
    Refused { job: JobId, why: Refusal },
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub enum PeerMsg {
    Hello {
        peer_proto: u16,
        caps: Caps,
        os: Name,
        arch: Name,
        // new each time the node process starts, so a caller can tell a restart from a dropped link
        instance: [u8; 16],
    },
    Req {
        id: ReqId,
        op: PeerOp,
    },
    Resp {
        id: ReqId,
        res: Result<PeerReply, PeerErr>,
    },
    Out {
        job: JobId,
        stream: Stream,
        off: u64,
        data: Bytes,
    },
    Credit {
        job: JobId,
        bytes: u32,
    },
    Event(JobEvent),
}

impl PeerMsg {
    pub fn validate(&self) -> Result<(), &'static str> {
        match self {
            Self::Req { op, .. } => op.validate(),
            Self::Resp { res: Ok(r), .. } => r.validate(),
            Self::Out { data, .. } => ensure(data.0.len() <= OUT_MAX, "out data"),
            Self::Credit { bytes, .. } => ensure(*bytes <= CREDIT_MAX, "credit"),
            Self::Hello { .. } | Self::Resp { res: Err(_), .. } | Self::Event(_) => Ok(()),
        }
    }
}

// carried between a LAN host and its guests: presence, beacons and the frames of path setup
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub enum Signal {
    Presence(Vec<NodeView>),
    Beacon(Beacon),
    Open {
        session: SessionId,
        secret: [u8; 32],
        from: KeyIdB,
        to: KeyIdB,
    },
    Cand {
        session: SessionId,
        text: String,
    },
    Seg {
        session: SessionId,
        seg: Bytes,
    },
    Close {
        session: SessionId,
    },
    // the receiver of spliced segments took this many bytes; the sender may send that much more
    Credit {
        session: SessionId,
        bytes: u32,
    },
}

impl Signal {
    pub fn validate(&self) -> Result<(), &'static str> {
        match self {
            Self::Presence(nodes) => {
                ensure(nodes.len() <= NODES_MAX, "presence nodes")?;
                nodes.iter().try_for_each(NodeView::validate)
            }
            Self::Beacon(b) => b.validate(),
            Self::Open { from, to, .. } => ensure(from != to, "open to self"),
            Self::Cand { text, .. } => ensure(text.len() <= SIGNAL_MAX, "candidate text"),
            Self::Seg { seg, .. } => ensure(seg.0.len() <= SEG_MAX, "path segment"),
            Self::Close { .. } => Ok(()),
            Self::Credit { bytes, .. } => ensure(*bytes <= SPLICE_WINDOW, "splice credit"),
        }
    }
}

// the json the peers channel of the server speaks over its websocket; field names are the server's
pub mod ctl {
    use super::{Access, Beacon, SIGNAL_MAX};
    use crate::crypto::trust::PeerKey;
    use serde::{Deserialize, Serialize};
    use std::fmt;

    // the server holds node frames to this size
    pub const OUT_MAX: usize = 16 << 10;
    pub const IN_MAX: usize = 1 << 20;
    pub const LIST_MAX: usize = super::NODES_MAX;
    pub const STUN_MAX: usize = 16;
    pub const FIELD_MAX: usize = 1 << 10;
    // a `proj-pub3:` export is 1634 characters
    pub const KEY_MAX: usize = 2 << 10;

    #[derive(Debug)]
    pub enum CtlError {
        TooLong,
        Json(serde_json::Error),
        Invalid(&'static str),
    }

    impl fmt::Display for CtlError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::TooLong => f.write_str("control frame too long"),
                Self::Json(e) => write!(f, "control frame: {e}"),
                Self::Invalid(why) => write!(f, "invalid control frame: {why}"),
            }
        }
    }

    impl std::error::Error for CtlError {}

    #[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
    pub struct Limits {
        pub signal_max: u64,
        pub peer_max: u64,
        pub pair_max: u64,
        pub opens_per_minute: u64,
        pub beacon_every_s: u64,
        pub stale_after_s: u64,
        pub pending_s: u64,
        pub idle_s: u64,
    }

    #[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
    pub struct RosterKey {
        pub key: String,
        pub machine: String,
        pub name: String,
        pub role: Access,
        pub ephemeral: bool,
        pub scoped: bool,
    }

    #[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
    pub struct NodeInfo {
        pub machine: String,
        pub name: String,
        pub key_id: String,
        pub os: String,
        pub arch: String,
        pub role: Access,
        pub ephemeral: bool,
        pub scoped: bool,
        pub since: String,
        pub beacon: Option<Beacon>,
        pub stale: bool,
        pub age_ms: Option<u64>,
    }

    // what the target hears when a machine of the project opens a session to it
    #[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
    pub struct PeerOpen {
        pub session: String,
        pub from_machine: String,
        pub key: String,
        pub name: String,
        pub role: Access,
        pub path_secret: String,
        pub stun: Vec<String>,
    }

    // what the caller hears once the target is known; `host_key` is the target's exported keys
    #[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
    pub struct PeerReady {
        pub session: String,
        #[serde(rename = "ref")]
        pub reference: Option<u64>,
        pub to_machine: String,
        pub to_key_id: String,
        pub name: String,
        pub role: Access,
        pub host_key: String,
        pub path_secret: String,
        pub stun: Vec<String>,
    }

    // server to node
    #[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
    #[serde(tag = "t", rename_all = "snake_case")]
    pub enum In {
        Hello {
            project: String,
            machine: String,
            limits: Limits,
        },
        Roster {
            keys: Vec<RosterKey>,
        },
        Presence {
            nodes: Vec<NodeInfo>,
        },
        Node {
            node: NodeInfo,
        },
        Leave {
            machine: String,
        },
        Beacon {
            machine: String,
            beacon: Beacon,
            stale: bool,
        },
        Peer(PeerOpen),
        PeerReady(PeerReady),
        Cand {
            session: String,
            text: String,
        },
        Closed {
            session: String,
            reason: String,
        },
        Error {
            code: String,
            message: String,
            #[serde(rename = "ref", default)]
            reference: Option<u64>,
            #[serde(default)]
            to_key_id: Option<String>,
            #[serde(default)]
            session: Option<String>,
        },
        Bye {
            reason: String,
        },
        SharedRotate {
            project: String,
        },
        // a frame type of a newer server
        #[serde(other)]
        Unknown,
    }

    // node to server
    #[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
    #[serde(tag = "t", rename_all = "snake_case")]
    pub enum Out {
        Beacon(Beacon),
        Open {
            #[serde(rename = "ref")]
            reference: u64,
            to_key_id: String,
        },
        Cand {
            session: String,
            text: String,
        },
        Close {
            session: String,
        },
        Ping,
    }

    fn short(s: &str) -> Result<(), CtlError> {
        if s.len() <= FIELD_MAX {
            Ok(())
        } else {
            Err(CtlError::Invalid("field too long"))
        }
    }

    fn shorts<'a>(it: impl IntoIterator<Item = &'a String>) -> Result<(), CtlError> {
        it.into_iter().try_for_each(|s| short(s))
    }

    fn beacon_ok(b: &Beacon) -> Result<(), CtlError> {
        b.validate().map_err(CtlError::Invalid)
    }

    fn node_ok(n: &NodeInfo) -> Result<(), CtlError> {
        shorts([&n.machine, &n.name, &n.key_id, &n.os, &n.arch, &n.since])?;
        n.beacon.as_ref().map_or(Ok(()), beacon_ok)
    }

    fn stun_ok(stun: &[String]) -> Result<(), CtlError> {
        if stun.len() > STUN_MAX {
            return Err(CtlError::Invalid("too many stun servers"));
        }
        shorts(stun)
    }

    impl In {
        // an oversized frame, bad json or a field past its bound is an error; a newer frame type is `Unknown`
        pub fn parse(text: &str) -> Result<Self, CtlError> {
            if text.len() > IN_MAX {
                return Err(CtlError::TooLong);
            }
            let m: Self = serde_json::from_str(text).map_err(CtlError::Json)?;
            m.check()?;
            Ok(m)
        }

        fn check(&self) -> Result<(), CtlError> {
            let list = |n: usize| {
                if n <= LIST_MAX {
                    Ok(())
                } else {
                    Err(CtlError::Invalid("list too long"))
                }
            };
            match self {
                Self::Hello {
                    project, machine, ..
                } => shorts([project, machine]),
                Self::Roster { keys } => {
                    list(keys.len())?;
                    keys.iter()
                        .try_for_each(|k| shorts([&k.key, &k.machine, &k.name]))
                }
                Self::Presence { nodes } => {
                    list(nodes.len())?;
                    nodes.iter().try_for_each(node_ok)
                }
                Self::Node { node } => node_ok(node),
                Self::Leave { machine } => short(machine),
                Self::Beacon {
                    machine, beacon, ..
                } => {
                    short(machine)?;
                    beacon_ok(beacon)
                }
                Self::Peer(p) => {
                    shorts([&p.session, &p.from_machine, &p.key, &p.name, &p.path_secret])?;
                    stun_ok(&p.stun)
                }
                Self::PeerReady(p) => {
                    shorts([
                        &p.session,
                        &p.to_machine,
                        &p.to_key_id,
                        &p.name,
                        &p.path_secret,
                    ])?;
                    if p.host_key.len() > KEY_MAX {
                        return Err(CtlError::Invalid("field too long"));
                    }
                    stun_ok(&p.stun)
                }
                Self::Cand { session, text } => {
                    short(session)?;
                    if text.len() > SIGNAL_MAX {
                        return Err(CtlError::Invalid("candidate text"));
                    }
                    Ok(())
                }
                Self::Closed { session, reason } => shorts([session, reason]),
                Self::Error {
                    code,
                    message,
                    to_key_id,
                    session,
                    ..
                } => {
                    shorts([code, message])?;
                    shorts(to_key_id.iter().chain(session))
                }
                Self::Bye { reason } => short(reason),
                Self::SharedRotate { project } => short(project),
                Self::Unknown => Ok(()),
            }
        }
    }

    impl Out {
        // the json of a frame the server accepts, held to `OUT_MAX` and its candidate and beacon bounds
        pub fn text(&self) -> Result<String, CtlError> {
            match self {
                Self::Beacon(b) => beacon_ok(b)?,
                Self::Cand { session, text } => {
                    short(session)?;
                    if text.len() > SIGNAL_MAX {
                        return Err(CtlError::Invalid("candidate text"));
                    }
                }
                Self::Open { to_key_id, .. } => short(to_key_id)?,
                Self::Close { session } => short(session)?,
                Self::Ping => {}
            }
            let t = serde_json::to_string(self).map_err(CtlError::Json)?;
            if t.len() > OUT_MAX {
                return Err(CtlError::TooLong);
            }
            Ok(t)
        }

        pub fn open(reference: u64, to: &PeerKey) -> Self {
            Self::Open {
                reference,
                to_key_id: to.to_b64(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::trust::PeerKey;
    use crate::proto::{
        Bye, Hello, Msg, PROTO, Push,
        frame::{Decoder, Encoder, Frame, decode_msg},
        hs::{Ceiling, PairStep, Role},
    };

    fn name(s: &str) -> Name {
        Name::new(s).unwrap()
    }

    fn beacon() -> Beacon {
        Beacon {
            seq: 1,
            cpus: 4,
            load1_milli: 250,
            cpu_free_milli: 3000,
            mem_total: 8 << 30,
            mem_avail: 4 << 30,
            jobs_running: 0,
            jobs_max: 4,
            exec_mode: "ask".into(),
            pty: true,
            version: "0.4.0".into(),
        }
    }

    fn view() -> NodeView {
        NodeView {
            key: [1; 32],
            name: name("laptop"),
            os: name("macos"),
            arch: name("aarch64"),
            access: Access::Editor,
            ephemeral: false,
            beacon: Some(beacon()),
            stale: false,
        }
    }

    fn exit() -> ExitInfo {
        ExitInfo {
            code: Some(0),
            signal: None,
            reason: ExitReason::Normal,
            started_ms: 10,
            ended_ms: 20,
            out_bytes: 5,
        }
    }

    fn offer() -> Offer {
        Offer {
            id: ObjId([2; 16]),
            name: name("report.txt"),
            size: 100,
            hash: [3; 32],
            scope: Scope::Project,
            created: 5,
            expires: Some(50),
            publisher: [4; 32],
        }
    }

    fn spawn() -> SpawnReq {
        SpawnReq {
            cmd: Cmd::Argv(vec!["ls".into(), "-l".into()]),
            cwd: Cwd::Project(RelPath::new("a/b").unwrap()),
            env: vec![(name("A"), "1".into())],
            stdin: true,
            pty: Some((24, 80)),
            limits: Limits {
                wall_s: Some(60),
                cpu_s: Some(30),
                mem: Some(1 << 30),
                ring: Some(1 << 20),
            },
            label: Some(name("build")),
            nonce: [9; 16],
        }
    }

    fn job_view() -> JobView {
        JobView {
            job: 7,
            caller: [5; 32],
            label: None,
            cmd: "cargo build".into(),
            state: JobState::Running,
            created_ms: 3,
            pty: false,
            first: 0,
            end: 10,
        }
    }

    fn job() -> JobId {
        0xdead_beef_0102_0304
    }

    fn req(op: PeerOp) -> Msg {
        Msg::Peer(PeerMsg::Req { id: 1, op })
    }

    fn resp(r: PeerReply) -> Msg {
        Msg::Peer(PeerMsg::Resp { id: 2, res: Ok(r) })
    }

    fn sig(s: Signal) -> Msg {
        Msg::Signal(s)
    }

    fn encode(m: &Msg) -> Vec<u8> {
        postcard::to_stdvec(m).unwrap()
    }

    // every variant of every new enum appears at least once
    fn all_msgs() -> Vec<Msg> {
        let mut v = vec![
            sig(Signal::Presence(vec![])),
            sig(Signal::Presence(vec![view(), view()])),
            sig(Signal::Beacon(beacon())),
            sig(Signal::Open {
                session: [1; 16],
                secret: [2; 32],
                from: [3; 32],
                to: [4; 32],
            }),
            sig(Signal::Cand {
                session: [1; 16],
                text: "udp 203.0.113.7:4000".into(),
            }),
            sig(Signal::Seg {
                session: [1; 16],
                seg: Bytes(vec![7; 100]),
            }),
            sig(Signal::Close { session: [1; 16] }),
            sig(Signal::Credit {
                session: [1; 16],
                bytes: 64_000,
            }),
            Msg::Peer(PeerMsg::Hello {
                peer_proto: PEER_PROTO,
                caps: Caps {
                    exec: true,
                    pty: true,
                    shared: true,
                    mem_limit: false,
                },
                os: name("linux"),
                arch: name("x86_64"),
                instance: [5; 16],
            }),
            Msg::Peer(PeerMsg::Credit {
                job: job(),
                bytes: 1 << 20,
            }),
            Msg::Peer(PeerMsg::Resp {
                id: 3,
                res: Err(PeerErr::Denied),
            }),
        ];
        for stream in [Stream::Out, Stream::Err, Stream::Pty] {
            v.push(Msg::Peer(PeerMsg::Out {
                job: job(),
                stream,
                off: 1 << 40,
                data: Bytes(vec![1, 2, 3]),
            }));
        }
        for e in [
            PeerErr::Denied,
            PeerErr::Viewer,
            PeerErr::Busy,
            PeerErr::NotFound,
            PeerErr::Limit,
            PeerErr::Unsupported,
            PeerErr::Io,
            PeerErr::Invalid,
        ] {
            v.push(Msg::Peer(PeerMsg::Resp { id: 4, res: Err(e) }));
        }
        for why in [
            Refusal::Denied,
            Refusal::TimedOut,
            Refusal::Policy,
            Refusal::Limit,
        ] {
            v.push(Msg::Peer(PeerMsg::Event(JobEvent::Refused {
                job: job(),
                why,
            })));
        }
        v.push(Msg::Peer(PeerMsg::Event(JobEvent::Started {
            job: job(),
            pid: 4242,
        })));
        for reason in [
            ExitReason::Normal,
            ExitReason::Killed,
            ExitReason::Wall,
            ExitReason::Cpu,
            ExitReason::Mem,
            ExitReason::NodeQuit,
            ExitReason::SpawnFailed,
            ExitReason::CallerRevoked,
        ] {
            v.push(Msg::Peer(PeerMsg::Event(JobEvent::Exited {
                job: job(),
                exit: ExitInfo {
                    code: None,
                    signal: Some(9),
                    reason,
                    ..exit()
                },
            })));
        }
        let mut shell = spawn();
        shell.cmd = Cmd::Shell("make -j4 && echo done".into());
        shell.cwd = Cwd::Abs("/srv/build".into());
        let mut home = spawn();
        home.cwd = Cwd::Home;
        home.pty = None;
        home.label = None;
        home.limits = Limits::default();
        home.env = vec![];
        for s in [
            Sig::Int,
            Sig::Term,
            Sig::Kill,
            Sig::Hup,
            Sig::Quit,
            Sig::Usr1,
            Sig::Usr2,
        ] {
            v.push(req(PeerOp::Signal { job: job(), sig: s }));
        }
        v.extend([
            req(PeerOp::Inventory),
            req(PeerOp::Jobs { mine: true }),
            req(PeerOp::Jobs { mine: false }),
            req(PeerOp::Spawn(spawn())),
            req(PeerOp::Spawn(shell)),
            req(PeerOp::Spawn(home)),
            req(PeerOp::Attach {
                job: job(),
                from: 99,
                credit: 1 << 20,
                input: true,
            }),
            req(PeerOp::Detach { job: job() }),
            req(PeerOp::Input {
                job: job(),
                data: Bytes(b"echo hi\n".to_vec()),
                eof: false,
            }),
            req(PeerOp::Resize {
                job: job(),
                rows: 50,
                cols: 200,
            }),
            req(PeerOp::Wait {
                job: job(),
                timeout_ms: 30_000,
            }),
            req(PeerOp::Forget { job: job() }),
            req(PeerOp::SharedList),
            req(PeerOp::SharedStat { id: ObjId([8; 16]) }),
            req(PeerOp::SharedPull {
                id: ObjId([8; 16]),
                range: None,
            }),
            req(PeerOp::SharedPull {
                id: ObjId([8; 16]),
                range: Some((4 << 20, RANGE_UNIT)),
            }),
            req(PeerOp::SharedDelete { id: ObjId([8; 16]) }),
            resp(PeerReply::Inventory(Inv {
                os: name("linux"),
                arch: name("x86_64"),
                caps: Caps::default(),
                beacon: beacon(),
            })),
            resp(PeerReply::Spawned {
                job: job(),
                state: JobState::Pending,
            }),
            resp(PeerReply::Spawned {
                job: job(),
                state: JobState::Running,
            }),
            resp(PeerReply::Spawned {
                job: job(),
                state: JobState::Exited(exit()),
            }),
            resp(PeerReply::Jobs(vec![])),
            resp(PeerReply::Jobs(vec![job_view(), job_view()])),
            resp(PeerReply::Attached {
                job: job(),
                first: 4,
                end: 40,
                dropped: 4,
            }),
            resp(PeerReply::Waited(None)),
            resp(PeerReply::Waited(Some(exit()))),
            resp(PeerReply::SharedList(vec![])),
            resp(PeerReply::SharedList(vec![offer(), offer()])),
            resp(PeerReply::SharedStat(offer())),
            resp(PeerReply::SharedBody {
                offer: offer(),
                body: Body::Empty,
            }),
            resp(PeerReply::SharedBody {
                offer: offer(),
                body: Body::Inline(Bytes(vec![1; 50])),
            }),
            resp(PeerReply::SharedBody {
                offer: offer(),
                body: Body::Stream { len: 100 },
            }),
            resp(PeerReply::Done),
        ]);
        let mut temp = offer();
        temp.scope = Scope::Temp;
        temp.expires = None;
        v.push(resp(PeerReply::SharedStat(temp)));
        v
    }

    #[test]
    fn every_variant_round_trips_through_postcard_and_the_frame_layer() {
        let msgs = all_msgs();
        assert!(msgs.len() >= 75);
        let mut enc = Encoder::default();
        for m in &msgs {
            let raw = encode(m);
            assert_eq!(&postcard::from_bytes::<Msg>(&raw).unwrap(), m, "{m:?}");
            assert_eq!(&decode_msg(&raw).unwrap(), m, "{m:?}");
            let mut segs = Vec::new();
            enc.msg(m, &mut |s| segs.push(s.to_vec())).unwrap();
            let mut dec = Decoder::default();
            let mut got = None;
            for s in &segs {
                if let Some(Frame::Msg(x)) = dec.push(s).unwrap() {
                    got = Some(x);
                }
            }
            assert_eq!(got.as_ref(), Some(m));
        }
    }

    #[test]
    fn pre_existing_msg_variants_keep_their_postcard_index() {
        let key = Bytes(vec![0; crate::crypto::kem::PUB_LEN]);
        let old: Vec<(u8, Msg)> = vec![
            (
                0,
                Msg::Hello(Hello {
                    proto: PROTO,
                    build: name("b"),
                    have: None,
                }),
            ),
            (
                1,
                Msg::Welcome(crate::proto::Welcome {
                    proto: PROTO,
                    project: name("p"),
                    index: 0,
                    seq: 0,
                    fs: crate::proto::FsTraits {
                        case_fold: false,
                        norm_fold: false,
                    },
                    repos: vec![],
                    excludes: vec![],
                    host_ns: 0,
                }),
            ),
            (2, Msg::Pair(PairStep::Verify)),
            (
                3,
                Msg::Req {
                    id: 1,
                    op: crate::proto::Op::Hashes {
                        index: 0,
                        items: vec![],
                    },
                },
            ),
            (
                4,
                Msg::Resp {
                    id: 1,
                    res: Err(crate::proto::WireErr::Gone),
                },
            ),
            (5, Msg::Push(Push::HashesDone { index: 0 })),
            (6, Msg::Ack { seq: 1 }),
            (7, Msg::Cancel { id: 1 }),
            (8, Msg::Ping { t_ns: 1 }),
            (
                9,
                Msg::Pong {
                    t_ns: 1,
                    host_ns: 2,
                },
            ),
            (10, Msg::Rekey),
            (11, Msg::Bye(Bye::Limit)),
            (
                12,
                Msg::Vouch {
                    public: key,
                    ceiling: Ceiling::Editor,
                },
            ),
            (13, sig(Signal::Close { session: [0; 16] })),
            (
                14,
                Msg::Peer(PeerMsg::Event(JobEvent::Started { job: 1, pid: 1 })),
            ),
        ];
        for (idx, m) in &old {
            assert_eq!(encode(m)[0], *idx, "{m:?}");
        }
        assert_eq!(old.len(), 15);
    }

    #[test]
    fn role_peer_is_appended_after_host_and_guest() {
        for (r, idx) in [(Role::Host, 0u8), (Role::Guest, 1), (Role::Peer, 2)] {
            assert_eq!(postcard::to_stdvec(&r).unwrap(), [idx]);
        }
        assert!(postcard::from_bytes::<Role>(&[3]).is_err());
    }

    #[test]
    fn enum_orders_are_wire_format() {
        let pin = |v: &[u8], want: &[u8]| assert_eq!(v, want);
        pin(
            &[
                Sig::Int,
                Sig::Term,
                Sig::Kill,
                Sig::Hup,
                Sig::Quit,
                Sig::Usr1,
                Sig::Usr2,
            ]
            .map(|s| postcard::to_stdvec(&s).unwrap()[0]),
            &[0, 1, 2, 3, 4, 5, 6],
        );
        pin(
            &[Stream::Out, Stream::Err, Stream::Pty].map(|s| postcard::to_stdvec(&s).unwrap()[0]),
            &[0, 1, 2],
        );
        pin(
            &[
                PeerErr::Denied,
                PeerErr::Viewer,
                PeerErr::Busy,
                PeerErr::NotFound,
                PeerErr::Limit,
                PeerErr::Unsupported,
                PeerErr::Io,
                PeerErr::Invalid,
            ]
            .map(|e| postcard::to_stdvec(&e).unwrap()[0]),
            &[0, 1, 2, 3, 4, 5, 6, 7],
        );
        pin(
            &[
                ExitReason::Normal,
                ExitReason::Killed,
                ExitReason::Wall,
                ExitReason::Cpu,
                ExitReason::Mem,
                ExitReason::NodeQuit,
                ExitReason::SpawnFailed,
                ExitReason::CallerRevoked,
            ]
            .map(|e| postcard::to_stdvec(&e).unwrap()[0]),
            &[0, 1, 2, 3, 4, 5, 6, 7],
        );
        pin(
            &[Scope::Temp, Scope::Project].map(|e| postcard::to_stdvec(&e).unwrap()[0]),
            &[0, 1],
        );
        assert_eq!(encode(&sig(Signal::Presence(vec![])))[..2], [13, 0]);
        assert_eq!(
            encode(&sig(Signal::Close { session: [0; 16] }))[..2],
            [13, 5]
        );
        let op = |o: PeerOp| encode(&req(o))[3];
        assert_eq!(op(PeerOp::Inventory), 0);
        assert_eq!(op(PeerOp::Jobs { mine: true }), 1);
        assert_eq!(op(PeerOp::Spawn(spawn())), 2);
        assert_eq!(op(PeerOp::SharedList), 10);
        assert_eq!(op(PeerOp::SharedDelete { id: ObjId([0; 16]) }), 13);
        let credit = encode(&Msg::Peer(PeerMsg::Credit { job: 0, bytes: 0 }));
        assert_eq!(credit[..2], [14, 4]);
    }

    #[test]
    fn unknown_variants_are_rejected() {
        let bad = |raw: &[u8]| assert!(decode_msg(raw).is_err(), "{raw:?}");
        bad(&[15]);
        bad(&[14, 6]);
        bad(&[13, 6, 0]);
        bad(&[14, 1, 1, 14]);
        bad(&[14, 3, 0, 3, 0, 0]);
        assert!(postcard::from_bytes::<PeerOp>(&[14]).is_err());
        assert!(postcard::from_bytes::<Sig>(&[7]).is_err());
        assert!(postcard::from_bytes::<Stream>(&[3]).is_err());
        assert!(postcard::from_bytes::<Scope>(&[2]).is_err());
        assert!(postcard::from_bytes::<ExitReason>(&[8]).is_err());
        assert!(postcard::from_bytes::<PeerErr>(&[8]).is_err());
        assert!(postcard::from_bytes::<Access>(&[3]).is_err());
        assert!(postcard::from_bytes::<Refusal>(&[4]).is_err());
        assert!(postcard::from_bytes::<JobState>(&[3]).is_err());
        assert!(postcard::from_bytes::<PeerReply>(&[9]).is_err());
        assert!(postcard::from_bytes::<Cmd>(&[2]).is_err());
        assert!(postcard::from_bytes::<Cwd>(&[3]).is_err());
        assert!(postcard::from_bytes::<JobEvent>(&[3]).is_err());
    }

    // at the limit a message passes in memory and off the wire, one past it neither does
    fn edge(make: impl Fn(usize) -> Msg, limit: usize) {
        for (n, want) in [(limit, true), (limit + 1, false)] {
            let m = make(n);
            assert_eq!(m.validate().is_ok(), want, "validate at {n}");
            assert_eq!(decode_msg(&encode(&m)).is_ok(), want, "decode at {n}");
        }
    }

    fn bad(m: Msg) {
        assert!(m.validate().is_err(), "{m:?}");
        assert!(decode_msg(&encode(&m)).is_err(), "{m:?}");
    }

    fn good(m: Msg) {
        assert!(m.validate().is_ok(), "{m:?}");
        assert!(decode_msg(&encode(&m)).is_ok(), "{m:?}");
    }

    fn with_spawn(f: impl Fn(&mut SpawnReq)) -> Msg {
        let mut s = spawn();
        f(&mut s);
        req(PeerOp::Spawn(s))
    }

    #[test]
    fn signal_bounds() {
        edge(|n| sig(Signal::Presence(vec![view(); n])), NODES_MAX);
        edge(
            |n| {
                sig(Signal::Cand {
                    session: [0; 16],
                    text: "c".repeat(n),
                })
            },
            SIGNAL_MAX,
        );
        assert_eq!(SIGNAL_MAX, 4096);
        edge(
            |n| {
                sig(Signal::Seg {
                    session: [0; 16],
                    seg: Bytes(vec![0; n]),
                })
            },
            64_000,
        );
        assert_eq!(SEG_MAX, 64_000);
        edge(
            |n| {
                sig(Signal::Credit {
                    session: [0; 16],
                    bytes: n as u32,
                })
            },
            SPLICE_WINDOW as usize,
        );
        bad(sig(Signal::Open {
            session: [0; 16],
            secret: [0; 32],
            from: [1; 32],
            to: [1; 32],
        }));
        let mut bad_view = view();
        bad_view.beacon.as_mut().unwrap().cpus = 0;
        bad(sig(Signal::Presence(vec![view(), bad_view])));
    }

    #[test]
    fn peer_message_bounds() {
        edge(
            |n| {
                Msg::Peer(PeerMsg::Out {
                    job: 1,
                    stream: Stream::Out,
                    off: 0,
                    data: Bytes(vec![0; n]),
                })
            },
            32 << 10,
        );
        assert_eq!(OUT_MAX, 32 << 10);
        edge(
            |n| {
                req(PeerOp::Input {
                    job: 1,
                    data: Bytes(vec![0; n]),
                    eof: false,
                })
            },
            64 << 10,
        );
        assert_eq!(INPUT_MAX, 64 << 10);
        edge(
            |n| {
                Msg::Peer(PeerMsg::Credit {
                    job: 1,
                    bytes: n as u32,
                })
            },
            CREDIT_MAX as usize,
        );
        edge(
            |n| {
                req(PeerOp::Attach {
                    job: 1,
                    from: 0,
                    credit: n as u32,
                    input: false,
                })
            },
            CREDIT_MAX as usize,
        );
        edge(
            |n| {
                req(PeerOp::SharedPull {
                    id: ObjId([0; 16]),
                    range: Some((0, n as u32)),
                })
            },
            RANGE_UNIT as usize,
        );
        assert_eq!(RANGE_UNIT, 4 << 20);
        edge(
            |n| {
                req(PeerOp::SharedPull {
                    id: ObjId([0; 16]),
                    range: Some((n as u64, 1)),
                })
            },
            OBJ_MAX as usize,
        );
        good(req(PeerOp::Resize {
            job: 1,
            rows: 1,
            cols: u16::MAX,
        }));
        bad(req(PeerOp::Resize {
            job: 1,
            rows: 0,
            cols: 80,
        }));
        bad(req(PeerOp::Resize {
            job: 1,
            rows: 24,
            cols: 0,
        }));
    }

    #[test]
    fn spawn_bounds() {
        edge(
            |n| with_spawn(|s| s.cmd = Cmd::Argv(vec!["a".into(); n])),
            ARGV_MAX,
        );
        assert_eq!(ARGV_MAX, 256);
        edge(
            |n| {
                with_spawn(|s| {
                    s.cmd = Cmd::Argv(vec!["x".repeat(n)]);
                })
            },
            ARGV_BYTES_MAX,
        );
        edge(
            |n| {
                with_spawn(|s| {
                    let mut argv = vec!["x".repeat(128); ARGV_MAX - 1];
                    argv.push("y".repeat(n));
                    s.cmd = Cmd::Argv(argv);
                })
            },
            ARGV_BYTES_MAX - 128 * (ARGV_MAX - 1),
        );
        assert_eq!(ARGV_BYTES_MAX, 32 << 10);
        edge(
            |n| with_spawn(|s| s.cmd = Cmd::Shell("s".repeat(n))),
            SHELL_MAX,
        );
        assert_eq!(SHELL_MAX, 32 << 10);
        bad(with_spawn(|s| s.cmd = Cmd::Argv(vec![])));
        bad(with_spawn(|s| s.cmd = Cmd::Argv(vec![String::new()])));
        bad(with_spawn(|s| s.cmd = Cmd::Argv(vec!["a\0b".into()])));
        bad(with_spawn(|s| {
            s.cmd = Cmd::Argv(vec!["ls".into(), "a\0b".into()]);
        }));
        bad(with_spawn(|s| s.cmd = Cmd::Shell(String::new())));
        bad(with_spawn(|s| s.cmd = Cmd::Shell("a\0b".into())));
        edge(
            |n| with_spawn(|s| s.cwd = Cwd::Abs("/".repeat(n))),
            PATH_MAX,
        );
        bad(with_spawn(|s| s.cwd = Cwd::Abs(String::new())));
        bad(with_spawn(|s| s.cwd = Cwd::Abs("/a\0".into())));
        edge(
            |n| {
                with_spawn(|s| {
                    s.env = (0..n)
                        .map(|i| (name(&format!("K{i}")), "v".into()))
                        .collect();
                })
            },
            ENV_MAX,
        );
        assert_eq!(ENV_MAX, 64);
        edge(
            |n| with_spawn(|s| s.env = vec![(name("K"), "v".repeat(n))]),
            ENV_VALUE_MAX,
        );
        bad(with_spawn(|s| s.env = vec![(name("A=B"), "v".into())]));
        bad(with_spawn(|s| s.env = vec![(name("A"), "v\0".into())]));
        bad(with_spawn(|s| {
            s.env = vec![(name("A"), "1".into()), (name("A"), "2".into())];
        }));
        good(with_spawn(|s| s.pty = Some((1, 1))));
        bad(with_spawn(|s| s.pty = Some((0, 80))));
        bad(with_spawn(|s| s.pty = Some((24, 0))));
        edge(
            |n| {
                with_spawn(|s| {
                    s.limits.ring = Some(n as u32);
                })
            },
            RING_MAX as usize,
        );
        assert_eq!(RING_MAX, 64 << 20);
    }

    #[test]
    fn reply_bounds() {
        edge(
            |n| resp(PeerReply::Jobs(vec![job_view(); n])),
            JOBS_LIST_MAX,
        );
        edge(
            |n| {
                let mut j = job_view();
                j.cmd = "c".repeat(n);
                resp(PeerReply::Jobs(vec![j]))
            },
            CMD_PREVIEW_MAX,
        );
        let mut inverted = job_view();
        inverted.first = 11;
        bad(resp(PeerReply::Jobs(vec![inverted])));
        edge(
            |n| resp(PeerReply::SharedList(vec![offer(); n])),
            OFFERS_MAX,
        );
        edge(
            |n| {
                let mut o = offer();
                o.size = n as u64;
                resp(PeerReply::SharedStat(o))
            },
            OBJ_MAX as usize,
        );
        let mut late = offer();
        late.expires = Some(late.created - 1);
        bad(resp(PeerReply::SharedStat(late)));
        let mut instant = offer();
        instant.expires = Some(instant.created);
        good(resp(PeerReply::SharedStat(instant)));
        bad(resp(PeerReply::SharedList(vec![
            offer(),
            Offer {
                size: OBJ_MAX + 1,
                ..offer()
            },
        ])));
        edge(
            |n| {
                resp(PeerReply::SharedBody {
                    offer: offer(),
                    body: Body::Stream { len: n as u64 },
                })
            },
            100,
        );
        edge(
            |n| {
                let mut o = offer();
                o.size = (INLINE_MAX + 1) as u64;
                resp(PeerReply::SharedBody {
                    offer: o,
                    body: Body::Inline(Bytes(vec![0; n])),
                })
            },
            INLINE_MAX,
        );
        bad(resp(PeerReply::SharedBody {
            offer: offer(),
            body: Body::Delta {
                ops: vec![],
                data_len: 0,
            },
        }));
        good(resp(PeerReply::Attached {
            job: 1,
            first: 5,
            end: 5,
            dropped: 0,
        }));
        bad(resp(PeerReply::Attached {
            job: 1,
            first: 6,
            end: 5,
            dropped: 0,
        }));
        let mut inv = Inv {
            os: name("linux"),
            arch: name("x86_64"),
            caps: Caps::default(),
            beacon: beacon(),
        };
        good(resp(PeerReply::Inventory(inv.clone())));
        inv.beacon.cpus = 0;
        bad(resp(PeerReply::Inventory(inv)));
    }

    fn with_beacon(f: impl Fn(&mut Beacon)) -> Beacon {
        let mut b = beacon();
        f(&mut b);
        b
    }

    fn beacon_ok(b: Beacon) -> bool {
        let direct = b.validate().is_ok();
        let signal = sig(Signal::Beacon(b.clone())).validate().is_ok();
        let node = sig(Signal::Presence(vec![NodeView {
            beacon: Some(b),
            ..view()
        }]))
        .validate()
        .is_ok();
        assert!(direct == signal && signal == node);
        direct
    }

    #[test]
    fn beacon_bounds_match_the_server() {
        assert!(beacon_ok(beacon()));
        assert!(!beacon_ok(with_beacon(|b| b.cpus = 0)));
        assert!(beacon_ok(with_beacon(|b| {
            b.cpus = 4096;
            b.cpu_free_milli = 4_096_000;
        })));
        assert!(!beacon_ok(with_beacon(|b| {
            b.cpus = 4097;
            b.cpu_free_milli = 0;
        })));
        assert!(beacon_ok(with_beacon(|b| b.cpu_free_milli = 4000)));
        assert!(!beacon_ok(with_beacon(|b| b.cpu_free_milli = 4001)));
        assert!(!beacon_ok(with_beacon(|b| b.cpu_free_milli = u32::MAX)));
        assert!(beacon_ok(with_beacon(|b| b.mem_avail = b.mem_total)));
        assert!(!beacon_ok(with_beacon(|b| b.mem_avail = b.mem_total + 1)));
        assert!(beacon_ok(with_beacon(|b| b.jobs_running = 10_000)));
        assert!(!beacon_ok(with_beacon(|b| b.jobs_running = 10_001)));
        assert!(beacon_ok(with_beacon(|b| b.jobs_max = 10_000)));
        assert!(!beacon_ok(with_beacon(|b| b.jobs_max = 10_001)));
        assert!(beacon_ok(with_beacon(|b| b.exec_mode = "a".repeat(16))));
        assert!(!beacon_ok(with_beacon(|b| b.exec_mode = "a".repeat(17))));
        assert!(!beacon_ok(with_beacon(|b| b.exec_mode = String::new())));
        assert!(!beacon_ok(with_beacon(|b| b.exec_mode = "a b".into())));
        assert!(!beacon_ok(with_beacon(|b| b.exec_mode = "a.b".into())));
        assert!(beacon_ok(with_beacon(|b| b.exec_mode = "A_b-9".into())));
        assert!(beacon_ok(with_beacon(|b| b.version = "1".repeat(32))));
        assert!(!beacon_ok(with_beacon(|b| b.version = "1".repeat(33))));
        assert!(!beacon_ok(with_beacon(|b| b.version = String::new())));
        assert!(!beacon_ok(with_beacon(|b| b.version = "v_1".into())));
        assert!(beacon_ok(with_beacon(
            |b| b.version = "1.2.3-rc.1+b5".into()
        )));
        assert!(!beacon_ok(with_beacon(|b| b.version = "caf\u{e9}".into())));
    }

    #[test]
    fn ids_are_random_and_hex_round_trips() {
        let a = new_job_id().unwrap();
        let b = new_job_id().unwrap();
        assert!(a != 0 && b != 0 && a != b);
        let id = ObjId::random().unwrap();
        assert_ne!(id, ObjId::random().unwrap());
        assert_eq!(ObjId::from_hex(&id.to_hex()), Some(id));
        assert_eq!(ObjId([0xab; 16]).to_hex(), "ab".repeat(16));
        assert!(ObjId::from_hex(&"ab".repeat(15)).is_none());
        assert!(ObjId::from_hex(&"AB".repeat(16)).is_none());
        assert!(ObjId::from_hex(&"zz".repeat(16)).is_none());
        assert_eq!(postcard::to_stdvec(&ObjId([6; 16])).unwrap(), [6; 16]);
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    // what decodes must validate and re-encode to something that decodes the same
    fn feed(raw: &[u8]) {
        let _ = postcard::from_bytes::<Msg>(raw).map(|m| m.validate());
        if let Ok(m) = decode_msg(raw) {
            assert!(m.validate().is_ok());
            assert_eq!(decode_msg(&encode(&m)).unwrap(), m);
        }
    }

    #[test]
    fn random_and_mutated_bytes_never_panic_decode_or_validate() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for i in 0..40_000 {
            let len = rng.below(400);
            let mut raw: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
            if i % 2 == 0 && !raw.is_empty() {
                raw[0] = 13 + (i / 2 % 2) as u8;
            }
            feed(&raw);
        }
        for m in all_msgs() {
            let base = encode(&m);
            for _ in 0..200 {
                let mut raw = base.clone();
                for _ in 0..=rng.below(3) {
                    let at = rng.below(raw.len());
                    raw[at] = rng.next() as u8;
                }
                match rng.below(4) {
                    0 => raw.truncate(rng.below(raw.len() + 1)),
                    1 => raw.push(rng.next() as u8),
                    _ => {}
                }
                feed(&raw);
            }
        }
    }

    #[test]
    fn a_huge_declared_length_fails_without_allocating_it() {
        let huge = [0xff, 0xff, 0xff, 0xff, 0x0f];
        for head in [&[13u8, 0][..], &[14, 1, 1, 5, 0][..]] {
            let mut raw = head.to_vec();
            raw.extend_from_slice(&huge);
            assert!(decode_msg(&raw).is_err());
        }
        let mut seg = vec![13u8, 4];
        seg.extend_from_slice(&[0; 16]);
        seg.extend_from_slice(&huge);
        assert!(decode_msg(&seg).is_err());
        let mut out = vec![14u8, 3];
        out.extend_from_slice(&[1, 0, 0]);
        out.extend_from_slice(&huge);
        assert!(decode_msg(&out).is_err());
    }

    mod json {
        use super::super::ctl::{CtlError, In, Limits, Out};
        use super::*;
        use serde_json::{Value, json};

        fn key(n: u8) -> String {
            PeerKey([n; 32]).to_b64()
        }

        fn parse(v: Value) -> In {
            In::parse(&v.to_string()).unwrap()
        }

        fn node_json(beacon: Value) -> Value {
            json!({
                "machine": "m1", "name": "laptop", "key_id": key(1), "os": "macos",
                "arch": "aarch64", "role": "owner", "ephemeral": false, "scoped": false,
                "since": "2026-12-14T10:00:00Z", "beacon": beacon, "stale": false, "age_ms": null,
            })
        }

        fn beacon_json() -> Value {
            json!({
                "seq": 1, "cpus": 4, "load1_milli": 250, "cpu_free_milli": 3000,
                "mem_total": 8u64 << 30, "mem_avail": 4u64 << 30, "jobs_running": 0, "jobs_max": 4,
                "exec_mode": "ask", "pty": true, "version": "0.4.0",
            })
        }

        #[test]
        fn hello_carries_the_limits() {
            let m = In::parse(
                r#"{"t":"hello","project":"p1","machine":"m1","limits":{"signal_max":4096,"peer_max":8,"pair_max":2,"opens_per_minute":20,"beacon_every_s":5,"stale_after_s":45,"pending_s":30,"idle_s":45}}"#,
            )
            .unwrap();
            let In::Hello {
                project,
                machine,
                limits,
            } = m
            else {
                panic!("not a hello");
            };
            assert_eq!((project.as_str(), machine.as_str()), ("p1", "m1"));
            assert_eq!(
                limits,
                Limits {
                    signal_max: 4096,
                    peer_max: 8,
                    pair_max: 2,
                    opens_per_minute: 20,
                    beacon_every_s: 5,
                    stale_after_s: 45,
                    pending_s: 30,
                    idle_s: 45,
                }
            );
        }

        #[test]
        fn roster_and_presence_and_node_and_leave() {
            let k = key(7);
            let m = parse(json!({"t": "roster", "keys": [
                {"key": k, "machine": "m1", "name": "laptop", "role": "owner", "ephemeral": false, "scoped": false},
                {"key": key(8), "machine": "m2", "name": "box", "role": "viewer", "ephemeral": true, "scoped": true},
            ]}));
            let In::Roster { keys } = m else {
                panic!("not a roster");
            };
            assert_eq!(keys.len(), 2);
            assert_eq!(keys[0].role, Access::Owner);
            assert_eq!(keys[1].role, Access::Viewer);
            assert!(keys[1].ephemeral && keys[1].scoped);
            assert_eq!(PeerKey::from_b64(&keys[0].key), Some(PeerKey([7; 32])));

            let m = parse(json!({"t": "presence", "nodes": [
                node_json(Value::Null), node_json(beacon_json()),
            ]}));
            let In::Presence { nodes } = m else {
                panic!("not a presence");
            };
            assert!(nodes[0].beacon.is_none());
            assert_eq!(nodes[1].beacon.as_ref().unwrap().seq, 1);
            assert_eq!(nodes[0].age_ms, None);
            assert_eq!(nodes[0].role, Access::Owner);

            let m = parse(json!({"t": "node", "node": node_json(beacon_json())}));
            let In::Node { node } = m else {
                panic!("not a node");
            };
            assert_eq!(node.machine, "m1");

            let m = parse(json!({"t": "leave", "machine": "m1"}));
            assert_eq!(
                m,
                In::Leave {
                    machine: "m1".into()
                }
            );
        }

        #[test]
        fn beacon_frames_carry_the_machine_and_staleness() {
            let m = parse(
                json!({"t": "beacon", "machine": "m1", "beacon": beacon_json(), "stale": false}),
            );
            assert_eq!(
                m,
                In::Beacon {
                    machine: "m1".into(),
                    beacon: beacon(),
                    stale: false,
                }
            );
            let bad = json!({"t": "beacon", "machine": "m1", "beacon": {
                "seq": 1, "cpus": 0, "load1_milli": 0, "cpu_free_milli": 0, "mem_total": 0,
                "mem_avail": 0, "jobs_running": 0, "jobs_max": 0, "exec_mode": "ask",
                "pty": false, "version": "1"}, "stale": false});
            assert!(matches!(
                In::parse(&bad.to_string()),
                Err(CtlError::Invalid(_))
            ));
        }

        #[test]
        fn peer_and_peer_ready_and_session_frames() {
            let m = parse(json!({
                "t": "peer", "session": "s1", "from_machine": "m1", "key": key(1), "name": "laptop",
                "role": "viewer", "path_secret": "ps", "stun": ["stun.test:3478"],
            }));
            let In::Peer(p) = m else {
                panic!("not a peer");
            };
            assert_eq!(p.role, Access::Viewer);
            assert_eq!(p.stun, ["stun.test:3478"]);

            let ready = |reference: Value| {
                parse(json!({
                    "t": "peer_ready", "session": "s1", "ref": reference, "to_machine": "m2",
                    "to_key_id": key(2), "name": "box", "role": "editor", "host_key": "proj-pub3:x",
                    "path_secret": "ps", "stun": [],
                }))
            };
            let In::PeerReady(r) = ready(json!(42)) else {
                panic!("not a peer_ready");
            };
            assert_eq!(r.reference, Some(42));
            assert_eq!(r.host_key, "proj-pub3:x");
            let export = format!("proj-pub3:{}", "A".repeat(1624));
            let In::PeerReady(r) = parse(json!({
                "t": "peer_ready", "session": "s1", "ref": 1, "to_machine": "m2",
                "to_key_id": key(2), "name": "box", "role": "editor", "host_key": export,
                "path_secret": "ps", "stun": [],
            })) else {
                panic!("not a peer_ready");
            };
            assert_eq!(r.host_key.len(), 1634);
            let In::PeerReady(r) = ready(Value::Null) else {
                panic!("not a peer_ready");
            };
            assert_eq!(r.reference, None);

            assert_eq!(
                parse(json!({"t": "cand", "session": "s1", "text": "udp 203.0.113.7:4000"})),
                In::Cand {
                    session: "s1".into(),
                    text: "udp 203.0.113.7:4000".into(),
                }
            );
            assert_eq!(
                In::parse(r#"{"t":"closed","session":"s1","reason":"expired"}"#).unwrap(),
                In::Closed {
                    session: "s1".into(),
                    reason: "expired".into(),
                }
            );
        }

        #[test]
        fn errors_bye_and_rotation() {
            assert_eq!(
                In::parse(r#"{"t":"error","code":"invalid","message":"malformed beacon"}"#)
                    .unwrap(),
                In::Error {
                    code: "invalid".into(),
                    message: "malformed beacon".into(),
                    reference: None,
                    to_key_id: None,
                    session: None,
                }
            );
            let k = key(3);
            assert_eq!(
                parse(
                    json!({"t": "error", "code": "unknown", "message": "no", "ref": 3, "to_key_id": k})
                ),
                In::Error {
                    code: "unknown".into(),
                    message: "no".into(),
                    reference: Some(3),
                    to_key_id: Some(k),
                    session: None,
                }
            );
            assert_eq!(
                parse(
                    json!({"t": "error", "code": "no_session", "message": "no", "session": "s9"})
                ),
                In::Error {
                    code: "no_session".into(),
                    message: "no".into(),
                    reference: None,
                    to_key_id: None,
                    session: Some("s9".into()),
                }
            );
            assert_eq!(
                parse(json!({"t": "error", "code": "rate", "message": "m", "ref": null})),
                In::Error {
                    code: "rate".into(),
                    message: "m".into(),
                    reference: None,
                    to_key_id: None,
                    session: None,
                }
            );
            assert_eq!(
                In::parse(r#"{"t":"bye","reason":"replaced"}"#).unwrap(),
                In::Bye {
                    reason: "replaced".into(),
                }
            );
            assert_eq!(
                In::parse(r#"{"t":"shared_rotate","project":"p"}"#).unwrap(),
                In::SharedRotate {
                    project: "p".into(),
                }
            );
        }

        #[test]
        fn unknown_frame_types_are_tolerated_and_bad_frames_are_not() {
            assert_eq!(In::parse(r#"{"t":"future","x":1}"#).unwrap(), In::Unknown);
            assert!(matches!(In::parse("not json"), Err(CtlError::Json(_))));
            assert!(matches!(
                In::parse(r#"{"t":"leave"}"#),
                Err(CtlError::Json(_))
            ));
            assert!(matches!(
                In::parse(r#"{"machine":"m"}"#),
                Err(CtlError::Json(_))
            ));
            assert!(matches!(
                In::parse(
                    r#"{"t":"roster","keys":[{"key":"k","machine":"m","name":"n","role":"root","ephemeral":false,"scoped":false}]}"#
                ),
                Err(CtlError::Json(_))
            ));
            let long = "x".repeat(super::super::ctl::IN_MAX);
            assert!(matches!(
                In::parse(&format!(r#"{{"t":"bye","reason":"{long}"}}"#)),
                Err(CtlError::TooLong)
            ));
        }

        #[test]
        fn inbound_fields_and_lists_are_bounded() {
            let cand =
                |n: usize| json!({"t": "cand", "session": "s", "text": "c".repeat(n)}).to_string();
            assert!(In::parse(&cand(SIGNAL_MAX)).is_ok());
            assert!(matches!(
                In::parse(&cand(SIGNAL_MAX + 1)),
                Err(CtlError::Invalid(_))
            ));
            let bye = |n: usize| json!({"t": "bye", "reason": "r".repeat(n)}).to_string();
            assert!(In::parse(&bye(super::super::ctl::FIELD_MAX)).is_ok());
            assert!(matches!(
                In::parse(&bye(super::super::ctl::FIELD_MAX + 1)),
                Err(CtlError::Invalid(_))
            ));
            let nodes = |n: usize| {
                json!({"t": "presence", "nodes": vec![node_json(Value::Null); n]}).to_string()
            };
            assert!(In::parse(&nodes(super::super::ctl::LIST_MAX)).is_ok());
            assert!(matches!(
                In::parse(&nodes(super::super::ctl::LIST_MAX + 1)),
                Err(CtlError::Invalid(_))
            ));
            let stun = |n: usize| {
                json!({
                    "t": "peer", "session": "s", "from_machine": "m", "key": key(1), "name": "n",
                    "role": "owner", "path_secret": "p", "stun": vec!["s:1"; n],
                })
                .to_string()
            };
            assert!(In::parse(&stun(super::super::ctl::STUN_MAX)).is_ok());
            assert!(matches!(
                In::parse(&stun(super::super::ctl::STUN_MAX + 1)),
                Err(CtlError::Invalid(_))
            ));
        }

        fn out_json(o: &Out) -> Value {
            serde_json::from_str(&o.text().unwrap()).unwrap()
        }

        #[test]
        fn outbound_frames_have_the_servers_shape() {
            let mut expect = beacon_json();
            expect["t"] = json!("beacon");
            assert_eq!(out_json(&Out::Beacon(beacon())), expect);
            assert_eq!(
                out_json(&Out::open(42, &PeerKey([5; 32]))),
                json!({"t": "open", "to_key_id": key(5), "ref": 42})
            );
            assert_eq!(
                out_json(&Out::Cand {
                    session: "s1".into(),
                    text: "udp 203.0.113.7:4000".into(),
                }),
                json!({"t": "cand", "session": "s1", "text": "udp 203.0.113.7:4000"})
            );
            assert_eq!(
                out_json(&Out::Close {
                    session: "s1".into(),
                }),
                json!({"t": "close", "session": "s1"})
            );
            assert_eq!(out_json(&Out::Ping), json!({"t": "ping"}));
        }

        #[test]
        fn outbound_frames_parse_back_and_refuse_what_the_server_would() {
            for o in [
                Out::Beacon(beacon()),
                Out::open(1, &PeerKey([5; 32])),
                Out::Cand {
                    session: "s".into(),
                    text: "c".into(),
                },
                Out::Close {
                    session: "s".into(),
                },
                Out::Ping,
            ] {
                let back: Out = serde_json::from_str(&o.text().unwrap()).unwrap();
                assert_eq!(back, o);
            }
            let cand = |n: usize| Out::Cand {
                session: "s".into(),
                text: "c".repeat(n),
            };
            assert!(cand(SIGNAL_MAX).text().is_ok());
            assert!(matches!(
                cand(SIGNAL_MAX + 1).text(),
                Err(CtlError::Invalid(_))
            ));
            let mut b = beacon();
            b.cpus = 0;
            assert!(matches!(Out::Beacon(b).text(), Err(CtlError::Invalid(_))));
            const {
                assert!(super::super::ctl::OUT_MAX >= SIGNAL_MAX + 512);
            }
        }
    }
}
