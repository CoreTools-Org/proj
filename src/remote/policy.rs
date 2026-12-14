// this machine's exec policy as the console shows and changes it, through the store `proj exec policy` uses
use crate::crypto::trust::PeerKey;
use crate::exec::policy::{List, Mode, PolicyError, PolicyStore};
use crate::proto::Name;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallerPolicy {
    pub key: PeerKey,
    pub name: Option<Name>,
    // overrides the default mode when set
    pub mode: Option<Mode>,
    pub allow: Vec<String>,
    pub deny: Vec<String>,
    pub shell: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rules {
    pub default_mode: Mode,
    pub callers: Vec<CallerPolicy>,
    pub warnings: Vec<String>,
}

impl Rules {
    pub fn of(&self, key: &PeerKey) -> Option<&CallerPolicy> {
        self.callers.iter().find(|c| c.key == *key)
    }

    // the mode a machine's requests are decided by, and whether its own entry sets it
    pub fn mode_for(&self, key: &PeerKey) -> (Mode, bool) {
        match self.of(key).and_then(|c| c.mode) {
            Some(m) => (m, true),
            None => (self.default_mode, false),
        }
    }
}

pub fn load(store: &PolicyStore) -> Result<Rules, PolicyError> {
    let l = store.load()?;
    let p = l.policy;
    Ok(Rules {
        default_mode: p.mode,
        callers: p
            .callers
            .into_iter()
            .map(|c| CallerPolicy {
                key: c.key,
                name: c.name,
                mode: c.mode,
                allow: c.allow.iter().map(|x| x.as_str().to_owned()).collect(),
                deny: c.deny.iter().map(|x| x.as_str().to_owned()).collect(),
                shell: c.shell,
            })
            .collect(),
        warnings: l.warnings,
    })
}

// the default mode, or one machine's; a machine's approved name is kept with its entry
pub fn set_mode(
    store: &PolicyStore,
    who: Option<(PeerKey, Option<Name>)>,
    mode: Mode,
) -> Result<String, PolicyError> {
    store.set_mode(who.as_ref().map(|w| w.0), mode)?;
    if let Some((k, Some(n))) = &who {
        let _ = store.set_name(*k, n.clone());
    }
    Ok(match &who {
        Some((k, _)) => format!("exec mode {mode} for {}", k.fpr_hex()),
        None => format!("exec mode {mode} by default"),
    })
}

// true when the pattern was new
pub fn allow(store: &PolicyStore, key: PeerKey, pattern: &str) -> Result<bool, PolicyError> {
    store.allow(key, pattern)
}

// true when a shell string was new
pub fn allow_shell(store: &PolicyStore, key: PeerKey, literal: &str) -> Result<bool, PolicyError> {
    store.shell(key, literal)
}

// the lists of a machine's entry that hold the text
pub fn lists_with(
    store: &PolicyStore,
    key: &PeerKey,
    text: &str,
) -> Result<Vec<List>, PolicyError> {
    Ok(store.load()?.policy.lists_with(key, text))
}

// the text from one list of a machine's entry, and from no other; true when it was there
pub fn remove_from(
    store: &PolicyStore,
    key: &PeerKey,
    list: List,
    text: &str,
) -> Result<bool, PolicyError> {
    store.remove_from(key, list, text)
}

// one pattern or shell string from every list of a machine's entry that holds it, or its whole entry without one;
// true when something went
pub fn remove(store: &PolicyStore, key: &PeerKey, what: Option<&str>) -> Result<bool, PolicyError> {
    store.remove(key, what)
}

#[cfg(test)]
mod tests {
    use super::*;

    // a config directory that goes away with the test, also when it fails
    struct Config(std::path::PathBuf);

    impl Config {
        fn new(tag: &str) -> Self {
            let mut r = [0u8; 6];
            getrandom::fill(&mut r).unwrap();
            let p = std::env::temp_dir().join(format!(
                "proj-rules-{tag}-{}",
                crate::crypto::trust::hex(&r)
            ));
            crate::sys::private::create_dir(&p).unwrap();
            Self(p)
        }
    }

    impl Drop for Config {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const A: PeerKey = PeerKey([1; 32]);
    const B: PeerKey = PeerKey([2; 32]);

    #[test]
    fn an_empty_policy_decides_every_machine_by_the_default_mode() {
        let c = Config::new("empty");
        let r = load(&PolicyStore::new(&c.0)).unwrap();
        assert_eq!(r.default_mode, Mode::Off);
        assert!(r.callers.is_empty() && r.of(&A).is_none());
        assert_eq!(r.mode_for(&A), (Mode::Off, false));
    }

    #[test]
    fn a_machines_mode_entry_and_lists_are_read_back_as_set() {
        let c = Config::new("set");
        let store = PolicyStore::new(&c.0);
        let name = Name::new("ipad").unwrap();
        assert_eq!(
            set_mode(&store, Some((A, Some(name.clone()))), Mode::AllowList).unwrap(),
            format!("exec mode allow-list for {}", A.fpr_hex())
        );
        assert_eq!(
            set_mode(&store, None, Mode::Ask).unwrap(),
            "exec mode ask by default"
        );
        assert!(allow(&store, A, "git status").unwrap());
        assert!(
            !allow(&store, A, "git status").unwrap(),
            "a second time is no change"
        );
        assert!(allow_shell(&store, A, "make test").unwrap());
        store.deny(A, "rm").unwrap();
        let r = load(&store).unwrap();
        assert_eq!(r.default_mode, Mode::Ask);
        assert_eq!(r.mode_for(&A), (Mode::AllowList, true));
        assert_eq!(
            r.mode_for(&B),
            (Mode::Ask, false),
            "a machine without an entry follows the default"
        );
        let e = r.of(&A).unwrap();
        assert_eq!(e.name, Some(name));
        assert_eq!(
            (e.allow.clone(), e.shell.clone(), e.deny.clone()),
            (
                vec!["git status".to_owned()],
                vec!["make test".to_owned()],
                vec!["rm".to_owned()]
            )
        );
    }

    #[test]
    fn a_rule_or_a_whole_entry_is_removed_and_a_missing_one_reports_nothing_removed() {
        let c = Config::new("rm");
        let store = PolicyStore::new(&c.0);
        allow(&store, A, "git status").unwrap();
        allow(&store, A, "cargo test").unwrap();
        assert!(remove(&store, &A, Some("git status")).unwrap());
        assert!(!remove(&store, &A, Some("git status")).unwrap());
        assert_eq!(load(&store).unwrap().of(&A).unwrap().allow, ["cargo test"]);
        assert!(remove(&store, &A, None).unwrap());
        assert!(load(&store).unwrap().of(&A).is_none());
        assert!(!remove(&store, &B, None).unwrap());
    }

    #[test]
    fn a_pattern_the_policy_refuses_changes_nothing() {
        let c = Config::new("bad");
        let store = PolicyStore::new(&c.0);
        assert!(allow(&store, A, "git \"unterminated").is_err());
        assert!(load(&store).unwrap().callers.is_empty());
    }
}
