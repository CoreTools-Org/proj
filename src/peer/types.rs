use crate::{
    crypto::{
        approvals::Via,
        trust::{PeerKey, PublicKeys},
    },
    exec::policy,
    proto::{
        Name, ReqId,
        hs::Ceiling,
        peer::{Access, PeerMsg},
    },
};
use crossbeam_channel::Receiver;
use std::time::Duration;

pub use policy::Transport;

// who is asking, as this node's own trust stores and the project roster see them
#[derive(Clone, Debug)]
pub struct CallerInfo {
    pub key: PeerKey,
    pub name: Name,
    // min(local ceiling, roster role); a viewer never executes
    pub access: Access,
    pub ceiling: Ceiling,
    pub ephemeral: bool,
    pub scoped: bool,
    pub transport: Transport,
}

// the reply side of one peer session; calls return false once the session is gone
pub trait Tx: Send + Sync {
    fn send(&self, msg: PeerMsg) -> bool;
    // body bytes of a streamed reply (a shared file pull) for request `id`
    fn chunk(&self, id: ReqId, off: u64, data: Vec<u8>, last: bool) -> bool;
}

pub struct ExecAsk {
    pub caller: CallerInfo,
    pub request: policy::Request,
    pub timeout: Duration,
}

// the console, app or line protocol that can answer an exec approval
pub trait Prompter: Send + Sync {
    fn interactive(&self) -> bool;
    // blocks until answered or the timeout lapses
    fn ask(&self, ask: ExecAsk) -> policy::Reply;
}

pub struct PeerVerify {
    pub who: PublicKeys,
    pub name: Name,
    // the name this machine stored when it approved the key; otherwise the roster's, which the server chose
    pub name_local: bool,
    pub sas: String,
    // true when the other machine opened the session
    pub incoming: bool,
    pub timeout: Duration,
    // context the server or the other machine asserts; only the code and fingerprint are verified
    pub machine: String,
    pub os: String,
    pub arch: String,
    pub ephemeral: bool,
    pub sandbox: bool,
    // how this machine approved the other one before, when it did and opened the session itself
    pub via: Option<Via>,
    // ready (a message or its sender gone) once the session no longer waits for this answer
    pub cancel: Receiver<()>,
}

// first contact between two machines that have not approved each other: both users compare the code
pub trait Verifier: Send + Sync {
    // blocks until the local user accepted or declined, the timeout lapsed or `cancel` fired; an accept names the ceiling
    // the other machine gets here, which the roster role caps
    fn verify(&self, ask: PeerVerify) -> Option<Ceiling>;
}
