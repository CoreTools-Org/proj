// the open pairing and approval requests of a session, as another process lists and answers them
use super::{UiCmd, UiSnapshot, exec_fields, pairing_fields, path_str, peer_ask_fields, rec};
use crate::ctl::Answer;
use crate::exec::policy::Reply;

// ids of the session's own counters collide between kinds and restart with the process, so an id also
// carries what tells this very request apart: a stale one never names another
fn request_id(kind: &str, n: u64, expires_ms: u64) -> String {
    let seed = format!("{}:{kind}:{n}:{expires_ms}", std::process::id());
    let tag = crate::crypto::trust::hex(&blake3::hash(seed.as_bytes()).as_bytes()[..3]);
    format!("{kind}-{n}-{tag}")
}

fn record(
    out: &mut String,
    s: &UiSnapshot,
    id: String,
    kind: &str,
    fields: Vec<(&'static str, String)>,
    reply: String,
) {
    let mut f = vec![("id", id), ("kind", kind.to_owned())];
    f.extend(
        fields
            .into_iter()
            .filter(|(k, _)| !matches!(*k, "id" | "peer" | "reply")),
    );
    if let Some(p) = &s.project
        && !f.iter().any(|(k, _)| *k == "project")
    {
        f.push(("project", p.as_str().to_owned()));
    }
    if let Some(r) = &s.root {
        f.push(("root", path_str(r)));
    }
    f.push(("reply", reply));
    rec(out, "pending", &f);
}

// one `pending` record for each request, empty when nothing waits
pub fn list(s: &UiSnapshot) -> String {
    let mut out = String::new();
    if let Some(p) = s.pairing.as_ref().filter(|p| s.accepted != Some(p.peer)) {
        let id = request_id("pair", p.peer, p.expires_ms);
        let reply = if p.relay.is_some() {
            format!("proj accept {id} [viewer|editor]|proj reject {id} [--forever]")
        } else {
            format!("proj accept {id}|proj reject {id}")
        };
        record(&mut out, s, id, "pairing", pairing_fields(p), reply);
    }
    for p in &s.peer_asks {
        let id = request_id("peer", p.id, p.expires_ms);
        let reply = format!("proj accept {id} [viewer|editor]|proj reject {id}");
        record(&mut out, s, id, "peer", peer_ask_fields(p), reply);
    }
    for p in &s.exec_asks {
        let id = request_id("exec", p.id, p.expires_ms);
        let reply = format!("proj accept {id} [--remember]|proj reject {id} [--forever]");
        record(&mut out, s, id, "exec", exec_fields(p), reply);
    }
    out
}

// the command that gives `answer` to the request `id`; None when no such request is open
pub fn answer(s: &UiSnapshot, id: &str, answer: Answer) -> Result<Option<UiCmd>, String> {
    if let Some(p) = &s.pairing
        && request_id("pair", p.peer, p.expires_ms) == id
    {
        return match answer {
            Answer::Accept { .. } if s.accepted == Some(p.peer) => Err(
                "this request was accepted already; it waits for the other side to confirm the code"
                    .into(),
            ),
            Answer::Accept { remember: true, .. } => {
                Err("only an exec request can be remembered".into())
            }
            Answer::Accept { role: Some(_), .. } if p.relay.is_none() => {
                Err("a lan pairing takes no role".into())
            }
            Answer::Accept { role, .. } => Ok(Some(UiCmd::Accept(p.peer, role))),
            Answer::Reject { forever: false } => Ok(Some(UiCmd::Reject(p.peer))),
            Answer::Reject { forever: true } if p.relay.is_some() => Ok(Some(UiCmd::Deny(p.peer))),
            Answer::Reject { forever: true } => {
                Err("a lan pairing cannot be denied for good".into())
            }
        };
    }
    if let Some(p) = s
        .peer_asks
        .iter()
        .find(|p| request_id("peer", p.id, p.expires_ms) == id)
    {
        return match answer {
            Answer::Accept { remember: true, .. } => {
                Err("only an exec request can be remembered".into())
            }
            Answer::Accept { role, .. } => {
                Ok(Some(UiCmd::Verify(p.id, Some(role.unwrap_or(p.role)))))
            }
            Answer::Reject { forever: false } => Ok(Some(UiCmd::Verify(p.id, None))),
            Answer::Reject { forever: true } => {
                Err("a code compare cannot be denied for good".into())
            }
        };
    }
    let Some(p) = s
        .exec_asks
        .iter()
        .find(|p| request_id("exec", p.id, p.expires_ms) == id)
    else {
        return Ok(None);
    };
    let reply = match answer {
        Answer::Accept { role: Some(_), .. } => return Err("an exec request takes no role".into()),
        Answer::Accept { remember: true, .. } if p.truncated => {
            return Err("this request was cut on its way here, so it cannot be remembered".into());
        }
        Answer::Accept { remember: true, .. } => Reply::AllowRemember,
        Answer::Accept { .. } => Reply::Allow,
        Answer::Reject { forever: false } => Reply::Reject,
        Answer::Reject { forever: true } => Reply::RejectForever,
    };
    Ok(Some(UiCmd::Exec(p.id, reply)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{
        Name,
        hs::{Ceiling, Role},
    };
    use crate::tui::{AskKind, ExecCmd, ExecPrompt, PairPrompt, PeerPrompt, RelayAsk, unescape};

    const ACCEPT: Answer = Answer::Accept {
        role: None,
        remember: false,
    };
    const REJECT: Answer = Answer::Reject { forever: false };
    const DENY: Answer = Answer::Reject { forever: true };

    fn pairing(peer: u64, expires_ms: u64, relay: bool) -> PairPrompt {
        PairPrompt {
            peer,
            name: Name::new("vm").unwrap(),
            sas: Some(*b"ABCDEFGH"),
            expires_ms,
            relay: relay.then_some(RelayAsk {
                fpr: [1; 8],
                role: Ceiling::Editor,
                kind: AskKind::Approve,
            }),
        }
    }

    fn exec(id: u64) -> ExecPrompt {
        ExecPrompt {
            id,
            caller: Name::new("laptop").unwrap(),
            fpr: [2; 8],
            role: Ceiling::Editor,
            cmd: ExecCmd::Argv(vec!["ls".into()]),
            cwd: "the project root".into(),
            env: Vec::new(),
            pty: false,
            stdin: false,
            limits: String::new(),
            expires_ms: 9,
            truncated: false,
        }
    }

    fn peer(id: u64) -> PeerPrompt {
        PeerPrompt {
            id,
            name: Name::new("box").unwrap(),
            unverified: false,
            fpr: [3; 8],
            sas: *b"ABCDEFGH",
            role: Ceiling::Viewer,
            incoming: true,
            expires_ms: 9,
            machine: String::new(),
            os: String::new(),
            arch: String::new(),
            ephemeral: false,
            sandbox: false,
            project: "web".into(),
            via: String::new(),
        }
    }

    fn ids(s: &UiSnapshot) -> Vec<String> {
        list(s)
            .lines()
            .map(|l| {
                let id = l.split(' ').find_map(|t| t.strip_prefix("id=")).unwrap();
                unescape(id)
            })
            .collect()
    }

    #[test]
    fn every_kind_of_request_is_listed_and_answered_by_its_id() {
        let mut s = UiSnapshot::new(Role::Host);
        assert!(list(&s).is_empty());
        s.project = Some(Name::new("web").unwrap());
        s.pairing = Some(pairing(1, 50, false));
        s.peer_asks.push(peer(1 << 40));
        // the same number as the pairing: the kinds stay apart
        s.exec_asks.push(exec(1));
        let text = list(&s);
        assert_eq!(text.lines().count(), 3);
        assert!(
            text.lines()
                .all(|l| l.starts_with("pending id=") && l.matches(" project=web").count() == 1),
            "{text}"
        );
        let ids = ids(&s);
        assert!(ids.iter().all(|i| crate::ctl::request_id_ok(i)), "{ids:?}");
        assert!(matches!(
            answer(&s, &ids[0], ACCEPT),
            Ok(Some(UiCmd::Accept(1, None)))
        ));
        assert!(matches!(
            answer(&s, &ids[0], REJECT),
            Ok(Some(UiCmd::Reject(1)))
        ));
        assert!(answer(&s, &ids[0], DENY).is_err());
        assert!(matches!(
            answer(&s, &ids[1], ACCEPT),
            Ok(Some(UiCmd::Verify(_, Some(Ceiling::Viewer))))
        ));
        assert!(matches!(
            answer(&s, &ids[1], REJECT),
            Ok(Some(UiCmd::Verify(_, None)))
        ));
        assert!(matches!(
            answer(&s, &ids[2], ACCEPT),
            Ok(Some(UiCmd::Exec(1, Reply::Allow)))
        ));
        assert!(matches!(
            answer(&s, &ids[2], DENY),
            Ok(Some(UiCmd::Exec(1, Reply::RejectForever)))
        ));
        let role = Answer::Accept {
            role: Some(Ceiling::Editor),
            remember: false,
        };
        assert!(answer(&s, &ids[0], role).is_err());
        assert!(answer(&s, &ids[2], role).is_err());
        s.pairing = Some(pairing(1, 50, true));
        assert!(matches!(
            answer(&s, &ids[0], role),
            Ok(Some(UiCmd::Accept(1, Some(Ceiling::Editor))))
        ));
        assert!(matches!(
            answer(&s, &ids[0], DENY),
            Ok(Some(UiCmd::Deny(1)))
        ));
    }

    #[test]
    fn an_accepted_request_is_not_listed_and_a_second_accept_says_so() {
        let mut s = UiSnapshot::new(Role::Host);
        s.pairing = Some(pairing(4, 100, true));
        s.exec_asks.push(exec(9));
        let all = ids(&s);
        s.accepted = Some(4);
        assert_eq!(ids(&s), all[1..]);
        let e = answer(&s, &all[0], ACCEPT).unwrap_err();
        assert!(e.contains("accepted already"), "{e}");
        assert!(matches!(
            answer(&s, &all[0], REJECT),
            Ok(Some(UiCmd::Reject(4)))
        ));
        s.pairing = Some(pairing(5, 100, true));
        assert_eq!(ids(&s).len(), 2);
    }

    #[test]
    fn an_id_stays_while_its_request_is_open_and_never_names_another() {
        let mut s = UiSnapshot::new(Role::Host);
        s.pairing = Some(pairing(4, 100, false));
        let first = ids(&s).remove(0);
        s.stats.files = 9;
        assert_eq!(ids(&s), std::slice::from_ref(&first));
        // the same counter after a restart or a later prompt
        s.pairing = Some(pairing(4, 200, false));
        assert!(matches!(answer(&s, &first, ACCEPT), Ok(None)));
        s.pairing = None;
        assert!(matches!(answer(&s, &first, ACCEPT), Ok(None)));
        assert!(matches!(answer(&s, "exec-1-000000", ACCEPT), Ok(None)));
    }
}
