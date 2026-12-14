#![no_main]
use libfuzzer_sys::fuzz_target;
use proj::crypto::{
    approvals::{parse_approved, parse_denied},
    trust::{Identity, parse_peers},
};

// the stores are read from disk at every start; a damaged file must be an error, never a panic or a key mixup
fuzz_target!(|data: &[u8]| {
    if let Ok(id) = Identity::decode(data) {
        assert_eq!(data.len(), 104);
        assert_eq!(id.public.id(), id.id());
    }
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    if let Ok(peers) = parse_peers(text) {
        for e in &peers {
            assert_eq!(e.key, e.public.id());
        }
    }
    if let Ok(list) = parse_approved(text) {
        for g in &list {
            assert_eq!(g.approval.key, g.approval.public.id());
        }
        for (i, a) in list.iter().enumerate() {
            assert!(
                list[i + 1..]
                    .iter()
                    .all(|b| b.approval.key != a.approval.key || b.scope != a.scope)
            );
        }
    }
    if let Ok(list) = parse_denied(text) {
        for (i, d) in list.iter().enumerate() {
            assert!(list[i + 1..].iter().all(|b| b.key != d.key));
        }
    }
});
