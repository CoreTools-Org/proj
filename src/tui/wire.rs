// what crosses the control socket when a second terminal shows a session another process runs
use super::UiCmd;
use crate::{exec::policy::Reply, proto::hs::Ceiling};
use serde::{Deserialize, Deserializer, Serialize, de::Error};
use std::sync::Mutex;

const POOL_MAX: usize = 512;
const STATIC_BYTES: usize = 256;

// serde borrows any field typed `&'static str` from its input, so a snapshot's labels go by this name instead
pub type Label = &'static str;

static POOL: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

// the snapshot's labels are static strings; a received one is kept once and shared, from a bounded pool
fn intern(s: String) -> Result<&'static str, String> {
    let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(known) = pool.iter().find(|k| **k == s) {
        return Ok(known);
    }
    if s.len() > STATIC_BYTES || pool.len() >= POOL_MAX {
        return Err("too many distinct labels in a snapshot".into());
    }
    let kept: &'static str = Box::leak(s.into_boxed_str());
    pool.push(kept);
    Ok(kept)
}

pub fn interned<'de, D: Deserializer<'de>>(d: D) -> Result<Label, D::Error> {
    intern(String::deserialize(d)?).map_err(D::Error::custom)
}

pub fn interned_vec<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<&'static str>, D::Error> {
    Vec::<String>::deserialize(d)?
        .into_iter()
        .map(|s| intern(s).map_err(D::Error::custom))
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireReply {
    Allow,
    AllowRemember,
    Reject,
    RejectForever,
    Timeout,
}

impl From<Reply> for WireReply {
    fn from(r: Reply) -> Self {
        match r {
            Reply::Allow => Self::Allow,
            Reply::AllowRemember => Self::AllowRemember,
            Reply::Reject => Self::Reject,
            Reply::RejectForever => Self::RejectForever,
            Reply::Timeout => Self::Timeout,
        }
    }
}

impl From<WireReply> for Reply {
    fn from(r: WireReply) -> Self {
        match r {
            WireReply::Allow => Self::Allow,
            WireReply::AllowRemember => Self::AllowRemember,
            WireReply::Reject => Self::Reject,
            WireReply::RejectForever => Self::RejectForever,
            WireReply::Timeout => Self::Timeout,
        }
    }
}

// a command from the terminal that only mirrors a session, as the session's own console would send it
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "c", rename_all = "snake_case")]
pub enum WireCmd {
    Accept { id: u64, ceiling: Option<Ceiling> },
    Exec { id: u64, reply: WireReply },
    Verify { id: u64, ceiling: Option<Ceiling> },
    Reject { id: u64 },
    Deny { id: u64 },
    Join { index: usize },
    Confirm { yes: bool },
    Revoke { id: u64 },
    ReleaseGit,
    GoOnline,
    GoOffline,
    Quit,
}

impl From<UiCmd> for WireCmd {
    fn from(c: UiCmd) -> Self {
        match c {
            UiCmd::Accept(id, ceiling) => Self::Accept { id, ceiling },
            UiCmd::Exec(id, r) => Self::Exec {
                id,
                reply: r.into(),
            },
            UiCmd::Verify(id, ceiling) => Self::Verify { id, ceiling },
            UiCmd::Reject(id) => Self::Reject { id },
            UiCmd::Deny(id) => Self::Deny { id },
            UiCmd::Join(index) => Self::Join { index },
            UiCmd::Confirm(yes) => Self::Confirm { yes },
            UiCmd::Revoke(id) => Self::Revoke { id },
            UiCmd::ReleaseGit => Self::ReleaseGit,
            UiCmd::GoOnline => Self::GoOnline,
            UiCmd::GoOffline => Self::GoOffline,
            UiCmd::Quit => Self::Quit,
        }
    }
}

impl From<WireCmd> for UiCmd {
    fn from(c: WireCmd) -> Self {
        match c {
            WireCmd::Accept { id, ceiling } => Self::Accept(id, ceiling),
            WireCmd::Exec { id, reply } => Self::Exec(id, reply.into()),
            WireCmd::Verify { id, ceiling } => Self::Verify(id, ceiling),
            WireCmd::Reject { id } => Self::Reject(id),
            WireCmd::Deny { id } => Self::Deny(id),
            WireCmd::Join { index } => Self::Join(index),
            WireCmd::Confirm { yes } => Self::Confirm(yes),
            WireCmd::Revoke { id } => Self::Revoke(id),
            WireCmd::ReleaseGit => Self::ReleaseGit,
            WireCmd::GoOnline => Self::GoOnline,
            WireCmd::GoOffline => Self::GoOffline,
            WireCmd::Quit => Self::Quit,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn every_cmd() -> Vec<UiCmd> {
        vec![
            UiCmd::Accept(3, Some(Ceiling::Editor)),
            UiCmd::Accept(4, None),
            UiCmd::Exec(5, Reply::AllowRemember),
            UiCmd::Exec(6, Reply::RejectForever),
            UiCmd::Verify(7, Some(Ceiling::Viewer)),
            UiCmd::Verify(8, None),
            UiCmd::Reject(9),
            UiCmd::Deny(10),
            UiCmd::Join(2),
            UiCmd::Confirm(true),
            UiCmd::Revoke(11),
            UiCmd::ReleaseGit,
            UiCmd::GoOnline,
            UiCmd::GoOffline,
            UiCmd::Quit,
        ]
    }

    #[test]
    fn every_console_command_survives_the_wire() {
        for c in every_cmd() {
            let wire = WireCmd::from(c);
            let json = serde_json::to_string(&wire).unwrap();
            let back: WireCmd = serde_json::from_str(&json).unwrap();
            assert_eq!(back, wire, "{json}");
            assert_eq!(format!("{:?}", UiCmd::from(back)), format!("{c:?}"));
        }
    }

    #[test]
    fn a_command_names_itself_in_the_json() {
        let json = serde_json::to_string(&WireCmd::from(UiCmd::Join(4))).unwrap();
        assert_eq!(json, r#"{"c":"join","index":4}"#);
        assert!(serde_json::from_str::<WireCmd>(r#"{"c":"format_disk"}"#).is_err());
    }

    #[test]
    fn labels_are_kept_once_and_the_pool_is_bounded() {
        let a = intern("native".into()).unwrap();
        let b = intern("native".into()).unwrap();
        assert!(std::ptr::eq(a, b));
        assert!(intern("x".repeat(STATIC_BYTES + 1)).is_err());
    }
}
