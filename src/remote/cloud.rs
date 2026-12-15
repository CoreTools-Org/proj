// cloud shared storage as `proj shared` drives it, from a running node or from the cli alone: the key is checked
// (and created, rotated or repaired) first, and every server refusal becomes an error with a clear code
use super::OpErr;
use crate::cloud::{
    api::SharedError,
    shared::{
        Content, Dest, Entry, Error, Keep, KeeperEvent, KeyApprover, Shared, resolve, scope_word,
    },
};
use crate::crypto::trust::{PeerKey, hex};
use crate::output::remote::{SharedRow, UsageView};
use crate::proto::{Name, peer::Scope};
use std::{
    fs,
    path::{Path, PathBuf},
};

// the cli has no console to compare a code in; a machine that needs one waits for the owner's console
pub struct NoConsole;

impl KeyApprover for NoConsole {
    fn approve(&self, _who: &PeerKey, _name: &Name) -> bool {
        false
    }
}

pub fn err(e: Error) -> OpErr {
    match e {
        Error::Api(a) => api_err(a),
        Error::NoKey { .. } | Error::Locked { .. } => OpErr::new(
            "approval",
            format!(
                "{e}; the project's owner approves this machine in the proj console or the Proj app, no command is needed here"
            ),
        ),
        Error::NoMatch(_) => OpErr::new("not_found", e.to_string()),
        Error::Ambiguous(..) => OpErr::new("ambiguous", e.to_string()),
        Error::NotReady(_) => OpErr::new("busy", e.to_string()),
        Error::Exists(_) => OpErr::new("exists", e.to_string()),
        Error::BadName(_) => OpErr::new("usage", e.to_string()),
        Error::TooLarge(_) => OpErr::new("limit", e.to_string()),
        Error::Integrity(_) | Error::KeepRefused { .. } => OpErr::new("protocol", e.to_string()),
        Error::Io(io) => super::io_err(&io),
    }
}

pub fn api_err(e: SharedError) -> OpErr {
    match e {
        SharedError::PlanRequired { pricing, message } => OpErr::new(
            "plan",
            format!(
                "shared storage needs the project owner's cache plan: {message}; see {pricing}. \
                 this is a plan entitlement for shared files only; it does not turn on or use the build cache"
            ),
        ),
        SharedError::NotSignedIn | SharedError::Forbidden(_) => OpErr::new("denied", e.to_string()),
        SharedError::NotFound(_) => OpErr::new("not_found", e.to_string()),
        SharedError::TooManyObjects(_)
        | SharedError::QuotaExceeded(_)
        | SharedError::TooLarge(_) => OpErr::new("limit", e.to_string()),
        SharedError::Transport(_)
        | SharedError::Unavailable(_)
        | SharedError::RequestTimeout
        | SharedError::GaveUp { .. } => OpErr::new("offline", e.to_string()),
        _ => OpErr::new("protocol", e.to_string()),
    }
}

// what the keeper found; Err when this machine has no key, Ok with notes about other machines otherwise
pub fn key_check(evs: &[KeeperEvent], need: bool) -> Result<Vec<String>, OpErr> {
    let ready = evs.iter().any(|e| matches!(e, KeeperEvent::Ready { .. }));
    let mut notes = Vec::new();
    let mut ask = None;
    for e in evs {
        match e {
            KeeperEvent::NeedsApproval { who, name } => {
                let who = format!(
                    "{} ({})",
                    crate::tui::view::clean(name.as_str(), 40),
                    who.fpr_hex()
                );
                if ready {
                    notes.push(format!(
                        "{who} needs the owner's approval in the proj console before it gets the shared key"
                    ));
                } else {
                    ask.get_or_insert(who);
                }
            }
            KeeperEvent::Refused { reason } => notes.push(reason.clone()),
            _ => {}
        }
    }
    if ready || !need {
        return Ok(notes);
    }
    Err(OpErr::new(
        "approval",
        match ask {
            Some(who) => format!(
                "this machine has no shared key yet: the project's owner must approve {who} in the proj console or the Proj app; no command is needed here"
            ),
            None => "this machine has no shared key yet: it arrives once a machine of the project that holds the key has approved this one; the owner approves it in the proj console or the Proj app".into(),
        },
    ))
}

pub fn row(e: &Entry) -> SharedRow {
    let (name, size, blake3, created) = match &e.content {
        Content::Open(m) => (
            Some(m.name.as_str().to_owned()),
            m.plain_size,
            Some(hex(&m.blake3_plain)),
            Some(m.created),
        ),
        Content::Locked(_) => (
            None,
            e.size,
            None,
            crate::tui::views::common::parse_rfc3339(&e.created_at),
        ),
    };
    SharedRow {
        id: e.id.clone(),
        name,
        size,
        blake3,
        scope: scope_word(e.scope).to_owned(),
        publisher: e.publisher_key.map(|k| k.fpr_hex()),
        created,
        expires: e.expires_at,
        online: e.ready,
    }
}

pub fn list(sh: &Shared) -> Result<Vec<SharedRow>, OpErr> {
    Ok(sh.list().map_err(err)?.iter().map(row).collect())
}

pub fn put(
    sh: &Shared,
    path: &Path,
    name: Option<Name>,
    scope: Scope,
    keep_s: Option<u64>,
) -> Result<SharedRow, OpErr> {
    let keep = match keep_s {
        Some(s) => Keep::Until(crate::tui::views::common::now_unix().saturating_add(s)),
        None => Keep::Retention,
    };
    let o = sh.put_path(path, name, scope, keep).map_err(err)?;
    Ok(SharedRow {
        id: o.id.to_hex(),
        name: Some(o.name.as_str().to_owned()),
        size: o.size,
        blake3: Some(hex(&o.hash)),
        scope: scope_word(o.scope).to_owned(),
        publisher: Some(PeerKey(o.publisher).fpr_hex()),
        created: Some(o.created),
        expires: o.expires,
        online: true,
    })
}

// a ready object by id, name or unique prefix
pub fn find(sh: &Shared, spec: &str) -> Result<Entry, OpErr> {
    let all = sh.list().map_err(err)?;
    let ready: Vec<Entry> = all.iter().filter(|e| e.ready).cloned().collect();
    match resolve(&ready, spec) {
        Ok(e) => Ok(e.clone()),
        Err(Error::NoMatch(s)) if resolve(&all, spec).is_ok() => Err(err(Error::NotReady(s))),
        Err(e) => Err(err(e)),
    }
}

// `name`, or `name (n).ext` with the first n that is free, in `dir`
pub fn free_name(dir: &Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if fs::symlink_metadata(&first).is_err() {
        return first;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, format!(".{e}")),
        _ => (name, String::new()),
    };
    (1u32..)
        .map(|n| dir.join(format!("{stem} ({n}){ext}")))
        .find(|p| fs::symlink_metadata(p).is_err())
        .expect("some numbered name is free")
}

pub enum To {
    // an exact path or a directory; `force` replaces an existing file
    Path(PathBuf, bool),
    // a directory where an existing name gets a number
    Downloads(PathBuf),
    // an exact temp path the node registered for cleanup
    Temp(PathBuf),
}

pub fn get(sh: &Shared, e: &Entry, to: To) -> Result<PathBuf, OpErr> {
    let (dest, force) = match to {
        To::Path(p, force) => (Dest::At(p), force),
        To::Downloads(dir) => {
            fs::create_dir_all(&dir).map_err(|e| super::io_err(&e))?;
            let name = e.name().unwrap_or(&e.id);
            (Dest::At(free_name(&dir, name)), false)
        }
        To::Temp(p) => (Dest::At(p), true),
    };
    sh.fetch(e, &dest, force).map_err(err)
}

pub fn rm(sh: &Shared, spec: &str) -> Result<SharedRow, OpErr> {
    Ok(row(&sh.delete(spec).map_err(err)?))
}

pub fn usage(sh: &Shared) -> Result<UsageView, OpErr> {
    let u = sh.usage().map_err(err)?;
    Ok(UsageView {
        store: "cloud".into(),
        objects: u.objects,
        bytes: u.bytes,
        temp_objects: u.temp_objects,
        retention: Some(u.retention),
        object_max: Some(u.object_max),
        objects_max: Some(u.objects_max),
        writable: Some(u.writable),
        account_used: u.account.as_ref().map(|a| a.used),
        account_quota: u.account.as_ref().map(|a| a.quota),
    })
}

// this machine's temporary objects go; everyone else's stay
pub fn clean(sh: &Shared) -> Result<Vec<SharedRow>, OpErr> {
    let mine: Vec<Entry> = sh
        .list()
        .map_err(err)?
        .into_iter()
        .filter(|e| e.mine && e.scope == Scope::Temp)
        .collect();
    let mut gone = Vec::new();
    for e in &mine {
        sh.delete(&e.id).map_err(err)?;
        gone.push(row(e));
    }
    Ok(gone)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::Name;

    #[test]
    fn a_missing_key_waits_for_the_owner_and_never_asks_for_a_command() {
        let who = PeerKey([3; 32]);
        let name = Name::new("laptop").unwrap();
        let needs = KeeperEvent::NeedsApproval { who, name };
        let e = key_check(&[needs.clone(), KeeperEvent::Waiting], true).unwrap_err();
        assert_eq!(e.code, "approval");
        assert!(
            e.message.contains("owner must approve laptop"),
            "{}",
            e.message
        );
        assert!(!e.message.contains("proj shared grant"));
        let e = key_check(&[KeeperEvent::Waiting], true).unwrap_err();
        assert_eq!(e.code, "approval");
        assert!(
            key_check(&[KeeperEvent::Waiting], false).is_ok(),
            "a listing needs no key"
        );
        let notes = key_check(&[KeeperEvent::Ready { epoch: 2 }, needs], true).unwrap();
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("laptop"));
    }

    #[test]
    fn a_missing_plan_names_the_entitlement_and_not_the_build_cache() {
        let e = api_err(SharedError::PlanRequired {
            pricing: "https://proj.sh/pricing".into(),
            message: "shared storage needs an active cache plan".into(),
        });
        assert_eq!(e.code, "plan");
        assert!(e.message.contains("plan entitlement"), "{}", e.message);
        assert!(
            e.message
                .contains("does not turn on or use the build cache")
        );
        assert!(e.message.contains("https://proj.sh/pricing"));
        assert_eq!(
            api_err(SharedError::QuotaExceeded("full".into())).code,
            "limit"
        );
        assert_eq!(api_err(SharedError::Forbidden("no".into())).code, "denied");
    }

    #[test]
    fn downloads_number_a_name_that_is_taken() {
        let d = std::env::temp_dir().join(format!("proj-freename-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        assert_eq!(free_name(&d, "a.txt"), d.join("a.txt"));
        fs::write(d.join("a.txt"), b"x").unwrap();
        assert_eq!(free_name(&d, "a.txt"), d.join("a (1).txt"));
        fs::write(d.join("a (1).txt"), b"x").unwrap();
        assert_eq!(free_name(&d, "a.txt"), d.join("a (2).txt"));
        fs::write(d.join("README"), b"x").unwrap();
        assert_eq!(free_name(&d, "README"), d.join("README (1)"));
        let _ = fs::remove_dir_all(&d);
    }
}
