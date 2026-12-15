// keys this machine approved or denied, separate from the lan pairings in `peers`; a deny always wins. an approval
// holds in one scope only: a project id, or none for this machine's lan trust
use crate::crypto::trust::{
    PEERS_MAX_BYTES, PeerKey, PublicKeys, ensure_private_dir, hex, name_storable, now_unix,
    parse_keys, read_private_text, write_atomic,
};
use crate::proto::{Name, hs::Ceiling};
use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::SystemTime,
};

pub const APPROVED_FILE: &str = "approved";
pub const DENIED_FILE: &str = "denied";
pub const EPOCHS_FILE: &str = "shared-epochs";
// writers of the approvals and the epoch marks hold this, so two processes never drop each other's change
pub const LOCK_FILE: &str = "approvals.lock";
const VERSION: &str = "v3";
const EPOCHS_VERSION: &str = "v1";
// a full approvals file stays well under the size the reader accepts
pub const APPROVED_MAX: usize = 256;
// live approvals one guest's vouches may hold at once
pub const VOUCHED_MAX: usize = 32;
const SCOPE_MAX: usize = 128;
const EPOCHS_MAX: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Via {
    // the host user compared the pairing code
    Sas,
    // approved on the host machine itself, for example for a sandbox it created
    Local,
    // vouched for by an editor or owner guest with this key
    Vouch(PeerKey),
}

impl Via {
    pub fn encode(&self) -> String {
        match self {
            Self::Sas => "sas".to_owned(),
            Self::Local => "local".to_owned(),
            Self::Vouch(k) => format!("vouch:{}", k.to_b64()),
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "sas" => Some(Self::Sas),
            "local" => Some(Self::Local),
            _ => PeerKey::from_b64(s.strip_prefix("vouch:")?).map(Self::Vouch),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Approval {
    pub key: PeerKey,
    pub public: PublicKeys,
    pub ceiling: Ceiling,
    pub name: Name,
    pub added_unix: u64,
    pub via: Via,
}

// one stored approval: where it holds and until when
#[derive(Clone, Debug)]
pub struct Grant {
    pub approval: Approval,
    // the scope token of a project, see `project_token` and `relay_token`; None is this machine's lan trust
    pub scope: Option<String>,
    // the unix time it lapses; None keeps it until it is forgotten
    pub until: Option<u64>,
}

impl Grant {
    fn live(&self, now: u64) -> bool {
        self.until.is_none_or(|u| u > now)
    }
}

#[derive(Clone, Debug)]
pub struct Denial {
    pub key: PeerKey,
    pub unix: u64,
    pub name: Name,
}

// what a deny took away: the key's own approval and every approval its vouches led to, directly or not
#[derive(Clone, Debug, Default)]
pub struct Revoked {
    pub approval: Option<Approval>,
    pub vouched: Vec<Approval>,
}

#[derive(Clone, Debug)]
pub enum Standing {
    Denied(Denial),
    Approved(Approval),
    Unknown,
}

// what a store file looked like when it was read, so a change by another proj process is noticed
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
struct Stamp(Option<(u64, Option<SystemTime>, u64)>);

impl Stamp {
    fn of(p: &Path) -> Self {
        let Ok(m) = fs::symlink_metadata(p) else {
            return Self(None);
        };
        #[cfg(unix)]
        let ino = std::os::unix::fs::MetadataExt::ino(&m);
        #[cfg(not(unix))]
        let ino = 0;
        Self(Some((m.len(), m.modified().ok(), ino)))
    }
}

#[derive(Default)]
struct Lists {
    approved: Vec<Grant>,
    denied: Vec<Denial>,
    stamps: (Stamp, Stamp),
}

// one view of the store: every handle on a directory shares its lists, and each reads approvals in its own scope
pub struct Approvals {
    dir: PathBuf,
    lists: Arc<Mutex<Lists>>,
    scope: Option<String>,
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, what.to_owned())
}

fn plain_scope(s: &str) -> bool {
    (1..=SCOPE_MAX).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

fn digest_token(kind: &str, parts: &[&str]) -> String {
    let mut h = blake3::Hasher::new();
    h.update(kind.as_bytes());
    for p in parts {
        h.update(&(p.len() as u64).to_le_bytes());
        h.update(p.as_bytes());
    }
    format!("#{}", hex(&h.finalize().as_bytes()[..16]))
}

// a cloud project by its server and id, so another server naming the same id gets other approvals
pub fn project_token(server: &str, project: &str) -> String {
    digest_token("project", &[server, project])
}

// a relay project gets a new id every session, so its approvals hold for its server, whose it is and its name;
// `owner` is the owner's account on the host and the verified host machine on a guest
pub fn relay_token(server: &str, owner: &str, project: &str) -> String {
    digest_token("relay", &[server, owner, project])
}

fn token_ok(t: &str) -> bool {
    plain_scope(t)
        || t.strip_prefix('#').is_some_and(|h| {
            h.len() == 32 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
}

// an exclusive lock on the store's lock file while it lives; a filesystem without locks gets none
struct Held(Option<File>);

impl Held {
    fn take(dir: &Path) -> io::Result<Self> {
        use crate::sys::fs::{FlockOperation, flock};
        let p = dir.join(LOCK_FILE);
        let f = match crate::sys::private::open(&p) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                match crate::sys::private::create(&p) {
                    Ok(f) => f,
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                        crate::sys::private::open(&p)?
                    }
                    Err(e) => return Err(e),
                }
            }
            Err(e) => return Err(e),
        };
        let locked = flock(&f, FlockOperation::LockExclusive).is_ok();
        Ok(Self(locked.then_some(f)))
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        use crate::sys::fs::{FlockOperation, flock};
        if let Some(f) = &self.0 {
            let _ = flock(f, FlockOperation::Unlock);
        }
    }
}

pub fn ceiling_word(c: Ceiling) -> &'static str {
    match c {
        Ceiling::Viewer => "viewer",
        Ceiling::Editor => "editor",
    }
}

// a display name a store line can hold: control characters become spaces and the edges are trimmed
pub fn storable_name(name: &Name, key: &PeerKey) -> Name {
    if name_storable(name.as_str()) {
        return name.clone();
    }
    let s: String = name
        .as_str()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    Name::new(s.trim())
        .ok()
        .filter(|n| name_storable(n.as_str()))
        .unwrap_or_else(|| Name::new(&key.fpr_hex()).expect("hex digits are a valid name"))
}

// the approvals that exist because of `root`'s vouches, and theirs in turn
fn vouched_from(approved: &[Grant], root: &PeerKey) -> Vec<Approval> {
    let mut roots = vec![*root];
    let mut out: Vec<Approval> = Vec::new();
    while let Some(r) = roots.pop() {
        for g in approved.iter().filter(|g| g.approval.via == Via::Vouch(r)) {
            let a = &g.approval;
            if a.key != *root && !out.iter().any(|o| o.key == a.key) {
                roots.push(a.key);
                out.push(a.clone());
            }
        }
    }
    out
}

// one approval per key, the first grant's, for listings that name machines rather than grants
fn per_key<'a>(grants: impl Iterator<Item = &'a Grant>) -> Vec<Approval> {
    let mut out: Vec<Approval> = Vec::new();
    for g in grants {
        if !out.iter().any(|a| a.key == g.approval.key) {
            out.push(g.approval.clone());
        }
    }
    out
}

fn full(what: String) -> io::Error {
    io::Error::other(what)
}

pub fn parse_ceiling(s: &str) -> Option<Ceiling> {
    match s {
        "viewer" => Some(Ceiling::Viewer),
        "editor" => Some(Ceiling::Editor),
        _ => None,
    }
}

impl Approvals {
    pub fn load(dir: &Path) -> io::Result<Self> {
        ensure_private_dir(dir)?;
        let lists = read_lists(dir)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            lists: Arc::new(Mutex::new(lists)),
            scope: None,
        })
    }

    fn with_token(&self, scope: Option<String>) -> Arc<Approvals> {
        Arc::new(Self {
            dir: self.dir.clone(),
            lists: self.lists.clone(),
            scope,
        })
    }

    // the same store read as this machine's lan trust
    pub fn lan(&self) -> Arc<Approvals> {
        self.with_token(None)
    }

    // the same store read in the cloud project with this id on this server
    pub fn in_project(&self, server: &str, project: &str) -> Arc<Approvals> {
        self.with_token(Some(project_token(server, project)))
    }

    // the same store read in a relay project, whatever session id it has now; see `relay_token`
    pub fn in_relay(&self, server: &str, owner: &str, project: &str) -> Arc<Approvals> {
        self.with_token(Some(relay_token(server, owner, project)))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn scope(&self) -> Option<&str> {
        self.scope.as_deref()
    }

    fn lock(&self) -> MutexGuard<'_, Lists> {
        self.lists.lock().unwrap_or_else(|e| e.into_inner())
    }

    // the lists as they are on disk now; `proj trust allow` and `proj forget` write them from another process
    fn fresh(&self) -> io::Result<MutexGuard<'_, Lists>> {
        let mut g = self.lock();
        let now = (
            Stamp::of(&self.dir.join(APPROVED_FILE)),
            Stamp::of(&self.dir.join(DENIED_FILE)),
        );
        if now != g.stamps {
            *g = read_lists(&self.dir)?;
        }
        Ok(g)
    }

    // a store that cannot be read again keeps the last lists it read; their denies still hold
    fn current(&self) -> MutexGuard<'_, Lists> {
        match self.fresh() {
            Ok(g) => g,
            Err(_) => self.lock(),
        }
    }

    // for a read-modify-write: the lists read again under the cross-process lock, which the caller holds
    fn writing(&self) -> io::Result<(MutexGuard<'_, Lists>, Held)> {
        let mut g = self.lock();
        let held = Held::take(&self.dir)?;
        *g = read_lists(&self.dir)?;
        Ok((g, held))
    }

    fn grant<'a>(&self, g: &'a Lists, key: &PeerKey, now: u64) -> Option<&'a Grant> {
        g.approved
            .iter()
            .find(|x| x.approval.key == *key && x.scope == self.scope && x.live(now))
    }

    pub fn standing(&self, key: &PeerKey) -> Standing {
        let g = self.current();
        if let Some(d) = g.denied.iter().find(|d| d.key == *key) {
            return Standing::Denied(d.clone());
        }
        match self.grant(&g, key, now_unix()) {
            Some(x) => Standing::Approved(x.approval.clone()),
            None => Standing::Unknown,
        }
    }

    // the ceiling of a key approved in this scope and not denied
    pub fn ceiling(&self, key: &PeerKey) -> Option<Ceiling> {
        match self.standing(key) {
            Standing::Approved(a) => Some(a.ceiling),
            Standing::Denied(_) | Standing::Unknown => None,
        }
    }

    // every live grant, in every scope
    pub fn grants(&self) -> Vec<Grant> {
        let now = now_unix();
        self.current()
            .approved
            .iter()
            .filter(|x| x.live(now))
            .cloned()
            .collect()
    }

    // the machines approved in any scope, once each
    pub fn approved(&self) -> Vec<Approval> {
        let now = now_unix();
        per_key(self.current().approved.iter().filter(|x| x.live(now)))
    }

    pub fn denied(&self) -> Vec<Denial> {
        self.current().denied.clone()
    }

    // the approvals a selector names, in any scope: name, key id or a fingerprint prefix of at least 4 hex digits
    pub fn matching(&self, selector: &str) -> Vec<Approval> {
        let sel = selector.trim();
        if sel.is_empty() {
            return Vec::new();
        }
        let now = now_unix();
        per_key(
            self.current()
                .approved
                .iter()
                .filter(|x| x.live(now) && selects(&x.approval.key, &x.approval.name, sel)),
        )
    }

    // every approval that goes when `key` is denied
    pub fn vouched_by(&self, key: &PeerKey) -> Vec<Approval> {
        vouched_from(&self.current().approved, key)
    }

    // adds or replaces the approval of a key in this scope; a denied key must be allowed again first
    pub fn approve(&self, a: Approval) -> io::Result<()> {
        self.put(a, None)
    }

    // an approval in this scope that lapses at `until` unless renewed, as a sandbox's does
    pub fn approve_until(&self, a: Approval, until: u64) -> io::Result<()> {
        self.put(a, Some(until))
    }

    fn put(&self, a: Approval, until: Option<u64>) -> io::Result<()> {
        if !name_storable(a.name.as_str()) {
            return Err(invalid("peer name contains control characters"));
        }
        if a.key != a.public.id() {
            return Err(invalid("peer key id does not match its public keys"));
        }
        let (mut g, _held) = self.writing()?;
        if g.denied.iter().any(|d| d.key == a.key) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "that key is denied; `proj trust allow` lifts the deny first",
            ));
        }
        if let Via::Vouch(v) = a.via
            && g.denied.iter().any(|d| d.key == v)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the machine that vouched for it is denied",
            ));
        }
        let now = now_unix();
        let mut next: Vec<Grant> = g.approved.iter().filter(|x| x.live(now)).cloned().collect();
        let key = a.key;
        let here = |x: &Grant| x.approval.key == key && x.scope == self.scope;
        if !next.iter().any(here) {
            if next.len() >= APPROVED_MAX {
                return Err(full(format!(
                    "{APPROVED_MAX} machines are approved already; `proj forget` one first"
                )));
            }
            if let Via::Vouch(v) = a.via
                && next
                    .iter()
                    .filter(|x| x.approval.via == Via::Vouch(v))
                    .count()
                    >= VOUCHED_MAX
            {
                return Err(full(format!(
                    "that guest has {VOUCHED_MAX} vouched machines approved already; `proj forget` one first"
                )));
            }
        }
        let grant = Grant {
            approval: a,
            scope: self.scope.clone(),
            until,
        };
        match next.iter_mut().find(|x| here(x)) {
            Some(x) => *x = grant,
            None => next.push(grant),
        }
        g.stamps.0 = self.persist_approved(&next)?;
        g.approved = next;
        Ok(())
    }

    // a new ceiling for a key approved in this scope, keeping when it lapses; false when it is not approved here
    pub fn raise(&self, key: &PeerKey, ceiling: Ceiling) -> io::Result<bool> {
        let (mut g, _held) = self.writing()?;
        if g.denied.iter().any(|d| d.key == *key) {
            return Ok(false);
        }
        let now = now_unix();
        let mut next = g.approved.clone();
        let Some(x) = next
            .iter_mut()
            .find(|x| x.approval.key == *key && x.scope == self.scope && x.live(now))
        else {
            return Ok(false);
        };
        x.approval.ceiling = ceiling;
        g.stamps.0 = self.persist_approved(&next)?;
        g.approved = next;
        Ok(true)
    }

    // pushes the lapse of this scope's expiring approvals of `keys` out to `until`; one without a lapse stays so
    pub fn renew(&self, keys: &[PeerKey], until: u64) -> io::Result<usize> {
        if keys.is_empty() {
            return Ok(0);
        }
        let (mut g, _held) = self.writing()?;
        let now = now_unix();
        let mut next = g.approved.clone();
        let mut n = 0;
        for x in next
            .iter_mut()
            .filter(|x| x.scope == self.scope && x.live(now) && keys.contains(&x.approval.key))
        {
            if let Some(u) = x.until.as_mut()
                && *u < until
            {
                *u = until;
                n += 1;
            }
        }
        if n > 0 {
            g.stamps.0 = self.persist_approved(&next)?;
            g.approved = next;
        }
        Ok(n)
    }

    // revokes a key for good: the approval goes and the deny stays until allowed again
    pub fn deny(&self, key: &PeerKey, name: Name, unix: u64) -> io::Result<Option<Approval>> {
        self.revoke(key, &name, unix).map(|r| r.approval)
    }

    // denies a key in every scope with every machine approved through its vouches, so a backdoor it planted goes with it
    pub fn revoke(&self, key: &PeerKey, name: &Name, unix: u64) -> io::Result<Revoked> {
        let (mut g, _held) = self.writing()?;
        let vouched = vouched_from(&g.approved, key);
        let mut denied = g.denied.clone();
        let named = std::iter::once((*key, storable_name(name, key))).chain(
            vouched
                .iter()
                .map(|a| (a.key, storable_name(&a.name, &a.key))),
        );
        for (k, name) in named {
            if !denied.iter().any(|d| d.key == k) {
                denied.push(Denial { key: k, unix, name });
            }
        }
        // the deny is written first, so a crash in between leaves the keys refused
        g.stamps.1 = self.persist_denied(&denied)?;
        g.denied = denied;
        let (gone, keep): (Vec<Grant>, Vec<Grant>) = g.approved.iter().cloned().partition(|x| {
            x.approval.key == *key || vouched.iter().any(|v| v.key == x.approval.key)
        });
        if !gone.is_empty() {
            g.stamps.0 = self.persist_approved(&keep)?;
            g.approved = keep;
        }
        let mine = gone
            .iter()
            .filter(|x| x.approval.key == *key)
            .find(|x| x.scope == self.scope)
            .or_else(|| gone.iter().find(|x| x.approval.key == *key));
        Ok(Revoked {
            approval: mine.map(|x| x.approval.clone()),
            vouched,
        })
    }

    // lifts the denies a selector matches: name, key id or a fingerprint prefix of at least 4 hex digits
    pub fn allow(&self, selector: &str) -> io::Result<Vec<Denial>> {
        let sel = selector.trim();
        if sel.is_empty() {
            return Err(invalid("empty selector"));
        }
        let (mut g, _held) = self.writing()?;
        let (gone, keep): (Vec<Denial>, Vec<Denial>) = g
            .denied
            .iter()
            .cloned()
            .partition(|d| selects(&d.key, &d.name, sel));
        if !gone.is_empty() {
            g.stamps.1 = self.persist_denied(&keep)?;
            g.denied = keep;
        }
        Ok(gone)
    }

    fn persist_approved(&self, list: &[Grant]) -> io::Result<Stamp> {
        let text = render_approved(list)?;
        write_atomic(&self.dir, APPROVED_FILE, text.as_bytes())?;
        Ok(Stamp::of(&self.dir.join(APPROVED_FILE)))
    }

    fn persist_denied(&self, list: &[Denial]) -> io::Result<Stamp> {
        let text = render_denied(list)?;
        write_atomic(&self.dir, DENIED_FILE, text.as_bytes())?;
        Ok(Stamp::of(&self.dir.join(DENIED_FILE)))
    }
}

// the highest shared key epoch this machine held per project and since when, so a server that answers with an older
// epoch is caught instead of getting new files sealed under a key a removed machine may still hold
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mark {
    pub epoch: u32,
    pub since: u64,
}

pub struct EpochMarks {
    dir: PathBuf,
}

impl EpochMarks {
    pub fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
        }
    }

    fn read(&self) -> io::Result<Vec<(String, Mark)>> {
        match read_private_text(&self.dir.join(EPOCHS_FILE), EPOCHS_FILE)? {
            Some(t) => parse_marks(&t),
            None => Ok(Vec::new()),
        }
    }

    // `scope` is the project's token, see `project_token`
    pub fn get(&self, scope: &str) -> io::Result<Option<Mark>> {
        Ok(self
            .read()?
            .into_iter()
            .find(|(p, _)| p == scope)
            .map(|(_, m)| m))
    }

    // the mark of a project once `epoch` was seen, which never goes down
    pub fn raise(&self, scope: &str, epoch: u32, now: u64) -> io::Result<Mark> {
        if !token_ok(scope) {
            return Err(invalid("bad shared key scope"));
        }
        ensure_private_dir(&self.dir)?;
        let _held = Held::take(&self.dir)?;
        let t = scope.to_owned();
        let mut all = self.read()?;
        let at = all.iter().position(|(p, _)| *p == t);
        let mark = match at.map(|i| all[i].1) {
            Some(m) if m.epoch >= epoch => return Ok(m),
            _ => Mark { epoch, since: now },
        };
        match at {
            Some(i) => all[i].1 = mark,
            None if all.len() >= EPOCHS_MAX => {
                return Err(full(format!(
                    "{EPOCHS_MAX} projects hold shared key marks already"
                )));
            }
            None => all.push((t, mark)),
        }
        self.store(&all)?;
        Ok(mark)
    }

    // the one way a mark goes down: `from` is what the caller saw and must still be held, `to` is below it, and
    // none drops the mark because the server holds no epoch at all; only that project's line changes
    pub fn lower(
        &self,
        scope: &str,
        from: u32,
        to: Option<u32>,
        now: u64,
    ) -> io::Result<Option<Mark>> {
        if !token_ok(scope) {
            return Err(invalid("bad shared key scope"));
        }
        if to.is_some_and(|e| e >= from) {
            return Err(invalid("a shared key mark only goes down"));
        }
        ensure_private_dir(&self.dir)?;
        let _held = Held::take(&self.dir)?;
        let mut all = self.read()?;
        let at = all
            .iter()
            .position(|(p, _)| p == scope)
            .ok_or_else(|| invalid("this machine holds no shared key mark for the project"))?;
        if all[at].1.epoch != from {
            return Err(invalid("the shared key mark changed since it was read"));
        }
        let mark = to.map(|epoch| Mark { epoch, since: now });
        match mark {
            Some(m) => all[at].1 = m,
            None => {
                all.remove(at);
            }
        }
        self.store(&all)?;
        Ok(mark)
    }

    fn store(&self, all: &[(String, Mark)]) -> io::Result<()> {
        let text: String = all
            .iter()
            .map(|(p, m)| format!("{EPOCHS_VERSION} {p} {} {}\n", m.epoch, m.since))
            .collect();
        write_atomic(
            &self.dir,
            EPOCHS_FILE,
            readable(text, EPOCHS_FILE)?.as_bytes(),
        )
    }
}

pub fn parse_marks(text: &str) -> io::Result<Vec<(String, Mark)>> {
    let bad = |what: &str| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{EPOCHS_FILE} file: {what}"),
        )
    };
    let mut out: Vec<(String, Mark)> = Vec::new();
    for line in lines(text) {
        let f: Vec<&str> = line.split(' ').collect();
        let [v, p, e, s] = f.as_slice() else {
            return Err(bad("malformed line"));
        };
        if *v != EPOCHS_VERSION {
            return Err(bad("unknown version"));
        }
        if !token_ok(p) {
            return Err(bad("bad project"));
        }
        let epoch = e.parse::<u32>().map_err(|_| bad("bad epoch"))?;
        let since = s.parse::<u64>().map_err(|_| bad("bad timestamp"))?;
        if out.iter().any(|(q, _)| q == p) {
            return Err(bad("duplicate project"));
        }
        out.push(((*p).to_owned(), Mark { epoch, since }));
    }
    Ok(out)
}

// a file the reader would refuse is never written
fn readable(text: String, what: &str) -> io::Result<String> {
    if text.len() as u64 > PEERS_MAX_BYTES {
        return Err(full(format!(
            "the {what} file would pass its {PEERS_MAX_BYTES} byte limit"
        )));
    }
    Ok(text)
}

// a lan approval has no scope token, so a file from before scopes reads as one
fn render_approved(list: &[Grant]) -> io::Result<String> {
    let mut text = String::with_capacity(list.len() * 1_900);
    for g in list {
        let a = &g.approval;
        text.push_str(&format!(
            "{VERSION} {} {} {} {} {} {}",
            a.key.to_b64(),
            ceiling_word(a.ceiling),
            a.public.to_b64(),
            a.name.as_str(),
            a.added_unix,
            a.via.encode()
        ));
        if let Some(s) = &g.scope {
            if !token_ok(s) {
                return Err(invalid("bad approval scope"));
            }
            text.push_str(&format!(" in:{s}"));
        }
        if let Some(u) = g.until {
            text.push_str(&format!(" until:{u}"));
        }
        text.push('\n');
    }
    readable(text, APPROVED_FILE)
}

fn render_denied(list: &[Denial]) -> io::Result<String> {
    let mut text = String::with_capacity(list.len() * 96);
    for d in list {
        text.push_str(&format!(
            "{VERSION} {} {} {}\n",
            d.key.to_b64(),
            d.unix,
            d.name.as_str()
        ));
    }
    readable(text, DENIED_FILE)
}

fn read_lists(dir: &Path) -> io::Result<Lists> {
    let (pa, pd) = (dir.join(APPROVED_FILE), dir.join(DENIED_FILE));
    let stamps = (Stamp::of(&pa), Stamp::of(&pd));
    let approved = match read_private_text(&pa, APPROVED_FILE)? {
        Some(t) => parse_approved(&t)?,
        None => Vec::new(),
    };
    let denied = match read_private_text(&pd, DENIED_FILE)? {
        Some(t) => parse_denied(&t)?,
        None => Vec::new(),
    };
    Ok(Lists {
        approved,
        denied,
        stamps,
    })
}

fn selects(key: &PeerKey, name: &Name, sel: &str) -> bool {
    name.as_str() == sel || key_selected(key, sel)
}

// a key named by its key id or a fingerprint prefix of at least 4 hex digits
pub fn key_selected(key: &PeerKey, sel: &str) -> bool {
    if key.to_b64() == sel {
        return true;
    }
    sel.len() >= 4
        && sel.bytes().all(|b| b.is_ascii_hexdigit())
        && key.fpr_hex().starts_with(&sel.to_ascii_lowercase())
}

fn lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
}

pub fn parse_approved(text: &str) -> io::Result<Vec<Grant>> {
    let bad = |what: &str| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{APPROVED_FILE} file: {what}"),
        )
    };
    let mut out: Vec<Grant> = Vec::new();
    for line in lines(text) {
        let mut it = line.splitn(5, ' ');
        let (Some(v), Some(key), Some(ceiling), Some(public), Some(rest)) =
            (it.next(), it.next(), it.next(), it.next(), it.next())
        else {
            return Err(bad("malformed line"));
        };
        if v != VERSION {
            return Err(bad("unknown version"));
        }
        let (key, public) = parse_keys(key, public).ok_or_else(|| bad("bad key"))?;
        let ceiling = parse_ceiling(ceiling).ok_or_else(|| bad("bad ceiling"))?;
        // the scope and the lapse follow the via, so a name, which comes before it, never reads as either
        let (mut rest, mut scope, mut until) = (rest, None, None);
        while let Some((head, last)) = rest.rsplit_once(' ') {
            if let Some(s) = last.strip_prefix("in:") {
                if scope.is_some() || !token_ok(s) {
                    return Err(bad("bad scope"));
                }
                scope = Some(s.to_owned());
            } else if let Some(u) = last.strip_prefix("until:") {
                if until.is_some() {
                    return Err(bad("bad lapse"));
                }
                until = Some(u.parse::<u64>().map_err(|_| bad("bad lapse"))?);
            } else {
                break;
            }
            rest = head;
        }
        let mut tail = rest.rsplitn(3, ' ');
        let (Some(via), Some(added), Some(name)) = (tail.next(), tail.next(), tail.next()) else {
            return Err(bad("malformed line"));
        };
        let via = Via::parse(via).ok_or_else(|| bad("bad via"))?;
        let added_unix = added.parse::<u64>().map_err(|_| bad("bad timestamp"))?;
        let name = Name::new(name).map_err(|_| bad("bad name"))?;
        if out
            .iter()
            .any(|g| g.approval.key == key && g.scope == scope)
        {
            return Err(bad("duplicate key"));
        }
        out.push(Grant {
            approval: Approval {
                key,
                public,
                ceiling,
                name,
                added_unix,
                via,
            },
            scope,
            until,
        });
    }
    Ok(out)
}

pub fn parse_denied(text: &str) -> io::Result<Vec<Denial>> {
    let bad = |what: &str| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{DENIED_FILE} file: {what}"),
        )
    };
    let mut out: Vec<Denial> = Vec::new();
    for line in lines(text) {
        let mut it = line.splitn(4, ' ');
        let (Some(v), Some(key), Some(unix), Some(name)) =
            (it.next(), it.next(), it.next(), it.next())
        else {
            return Err(bad("malformed line"));
        };
        if v != VERSION {
            return Err(bad("unknown version"));
        }
        let key = PeerKey::from_b64(key).ok_or_else(|| bad("bad key"))?;
        let unix = unix.parse::<u64>().map_err(|_| bad("bad timestamp"))?;
        let name = Name::new(name).map_err(|_| bad("bad name"))?;
        if out.iter().any(|d| d.key == key) {
            return Err(bad("duplicate key"));
        }
        out.push(Denial { key, unix, name });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::trust::{Identity, hex, test_keys};
    use std::fs;

    const S: &str = "proj.test";

    fn tmpdir(tag: &str) -> PathBuf {
        let mut r = [0u8; 8];
        getrandom::fill(&mut r).unwrap();
        let d = std::env::temp_dir().join(format!("proj-test-{tag}-{}", hex(&r)));
        crate::sys::private::create_new_dir(&d).unwrap();
        d
    }

    fn approval(n: u8, ceiling: Ceiling, name: &str, via: Via) -> Approval {
        let public = test_keys(n);
        Approval {
            key: public.id(),
            public,
            ceiling,
            name: Name::new(name).unwrap(),
            added_unix: 100 + u64::from(n),
            via,
        }
    }

    #[test]
    fn approvals_persist_and_round_trip_every_field() {
        let d = tmpdir("approvals");
        let a = Approvals::load(&d).unwrap();
        let voucher = test_keys(9).id();
        let x = approval(1, Ceiling::Editor, "dev box", Via::Sas);
        let y = approval(2, Ceiling::Viewer, "ci runner 2", Via::Vouch(voucher));
        let z = approval(3, Ceiling::Viewer, "sandbox", Via::Local);
        for e in [&x, &y, &z] {
            a.approve(e.clone()).unwrap();
        }
        let b = Approvals::load(&d).unwrap();
        let got = b.approved();
        assert_eq!(got.len(), 3);
        assert_eq!(got[1].name.as_str(), "ci runner 2");
        assert_eq!(got[1].via, Via::Vouch(voucher));
        assert_eq!(got[1].public, y.public);
        assert_eq!(got[1].added_unix, 102);
        assert_eq!(b.ceiling(&x.key), Some(Ceiling::Editor));
        assert_eq!(b.ceiling(&z.key), Some(Ceiling::Viewer));

        // re-approving replaces the ceiling of the one entry for the key
        b.approve(approval(1, Ceiling::Viewer, "dev box", Via::Sas))
            .unwrap();
        let c = Approvals::load(&d).unwrap();
        assert_eq!(c.approved().len(), 3);
        assert_eq!(c.ceiling(&x.key), Some(Ceiling::Viewer));
        let text = fs::read_to_string(d.join(APPROVED_FILE)).unwrap();
        assert!(text.lines().all(|l| l.starts_with("v3 ")), "{text}");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_deny_wins_until_allowed_and_then_needs_a_fresh_approval() {
        let d = tmpdir("denied");
        let a = Approvals::load(&d).unwrap();
        let x = approval(1, Ceiling::Editor, "laptop", Via::Sas);
        a.approve(x.clone()).unwrap();
        let gone = a.deny(&x.key, x.name.clone(), 7).unwrap().unwrap();
        assert_eq!(gone.key, x.key);
        assert!(matches!(a.standing(&x.key), Standing::Denied(_)));
        assert_eq!(a.ceiling(&x.key), None);
        assert_eq!(
            a.approve(x.clone()).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );

        // a deny file entry overrides an approval that is still on disk
        let reloaded = Approvals::load(&d).unwrap();
        assert!(matches!(reloaded.standing(&x.key), Standing::Denied(_)));
        assert!(reloaded.approved().is_empty());
        let mut f = crate::sys::private::create(&d.join(".approved.in")).unwrap();
        use std::io::Write;
        f.write_all(
            format!(
                "v3 {} editor {} laptop 1 sas\n",
                x.key.to_b64(),
                x.public.to_b64()
            )
            .as_bytes(),
        )
        .unwrap();
        drop(f);
        fs::rename(d.join(".approved.in"), d.join(APPROVED_FILE)).unwrap();
        let both = Approvals::load(&d).unwrap();
        assert_eq!(both.approved().len(), 1);
        assert!(matches!(both.standing(&x.key), Standing::Denied(_)));
        assert_eq!(both.ceiling(&x.key), None);

        assert!(both.allow("zz").unwrap().is_empty());
        let lifted = both.allow(&x.key.fpr_hex()[..6]).unwrap();
        assert_eq!(lifted.len(), 1);
        assert!(matches!(both.standing(&x.key), Standing::Approved(_)));
        let fresh = Approvals::load(&d).unwrap();
        assert!(fresh.denied().is_empty());
        assert!(matches!(
            Approvals::load(&d).unwrap().standing(&test_keys(5).id()),
            Standing::Unknown
        ));
        fs::remove_dir_all(&d).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn stores_are_private_and_loose_files_are_refused() {
        let d = tmpdir("approvals-perm");
        let a = Approvals::load(&d).unwrap();
        let x = approval(1, Ceiling::Viewer, "v", Via::Local);
        a.approve(x.clone()).unwrap();
        a.deny(&test_keys(2).id(), Name::new("gone").unwrap(), 3)
            .unwrap();
        for f in [APPROVED_FILE, DENIED_FILE] {
            let p = d.join(f);
            assert!(crate::sys::private::is_private(&p), "{f}");
            crate::sys::chmod(&p, 0o644).unwrap();
            assert_eq!(
                Approvals::load(&d).err().map(|e| e.kind()),
                Some(io::ErrorKind::PermissionDenied),
                "{f}"
            );
            crate::sys::chmod(&p, 0o600).unwrap();
        }
        assert!(Approvals::load(&d).is_ok());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_deny_never_fails_on_the_display_name() {
        let d = tmpdir("deny-names");
        let a = Approvals::load(&d).unwrap();
        let long = format!("{}\x1b[2J", "n".repeat(crate::proto::NAME_MAX - 4));
        for (n, raw) in [
            (1u8, "lap\ttop"),
            (2, "\x1b[31mred"),
            (3, long.as_str()),
            (4, "\t\x1b"),
        ] {
            let x = approval(n, Ceiling::Editor, "ok", Via::Sas);
            a.approve(x.clone()).unwrap();
            let name = Name::new(raw).unwrap();
            assert!(!name_storable(name.as_str()));
            let gone = a.deny(&x.key, name, 9).unwrap();
            assert_eq!(gone.map(|g| g.key), Some(x.key), "{raw:?}");
            assert!(matches!(a.standing(&x.key), Standing::Denied(_)), "{raw:?}");
        }
        let fresh = Approvals::load(&d).unwrap();
        let denied = fresh.denied();
        assert_eq!(denied.len(), 4);
        assert!(denied.iter().all(|x| name_storable(x.name.as_str())));
        assert_eq!(denied[0].name.as_str(), "lap top");
        assert_eq!(denied[1].name.as_str(), "[31mred");
        assert_eq!(denied[3].name.as_str(), test_keys(4).id().fpr_hex());
        assert!(fresh.approved().is_empty());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn denying_a_voucher_denies_every_machine_its_vouches_led_to() {
        let d = tmpdir("cascade");
        let a = Approvals::load(&d).unwrap();
        let k = approval(1, Ceiling::Editor, "editor", Via::Sas);
        let k2 = approval(2, Ceiling::Editor, "backdoor", Via::Vouch(k.key));
        let k3 = approval(3, Ceiling::Viewer, "second hop", Via::Vouch(k2.key));
        let other = approval(4, Ceiling::Editor, "other", Via::Sas);
        let kept = approval(5, Ceiling::Editor, "kept", Via::Vouch(other.key));
        for x in [&k, &k2, &k3, &other, &kept] {
            a.approve(x.clone()).unwrap();
        }
        let chain: Vec<PeerKey> = a.vouched_by(&k.key).iter().map(|x| x.key).collect();
        assert_eq!(chain.len(), 2);
        let r = a.revoke(&k.key, &k.name, 7).unwrap();
        assert_eq!(r.approval.map(|x| x.key), Some(k.key));
        let mut vouched: Vec<PeerKey> = r.vouched.iter().map(|x| x.key).collect();
        vouched.sort_by_key(|x| x.0);
        let mut want = vec![k2.key, k3.key];
        want.sort_by_key(|x| x.0);
        assert_eq!(vouched, want);
        for x in [&k, &k2, &k3] {
            assert!(
                matches!(a.standing(&x.key), Standing::Denied(_)),
                "{}",
                x.name.as_str()
            );
        }
        for x in [&other, &kept] {
            assert!(
                matches!(a.standing(&x.key), Standing::Approved(_)),
                "{}",
                x.name.as_str()
            );
        }
        let fresh = Approvals::load(&d).unwrap();
        assert_eq!(fresh.denied().len(), 3);
        assert_eq!(fresh.approved().len(), 2);

        // one of them comes back only by name, and needs a fresh approval after that
        assert_eq!(fresh.allow("backdoor").unwrap().len(), 1);
        assert!(matches!(fresh.standing(&k2.key), Standing::Unknown));
        assert!(matches!(fresh.standing(&k3.key), Standing::Denied(_)));
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn approvals_are_capped_per_voucher_and_in_total() {
        let d = tmpdir("caps");
        let a = Approvals::load(&d).unwrap();
        let voucher = test_keys(200).id();
        for n in 0..VOUCHED_MAX as u8 {
            a.approve(approval(n, Ceiling::Editor, "box", Via::Vouch(voucher)))
                .unwrap();
        }
        let over = approval(
            VOUCHED_MAX as u8,
            Ceiling::Editor,
            "box",
            Via::Vouch(voucher),
        );
        let e = a.approve(over.clone()).unwrap_err();
        assert!(e.to_string().contains("vouched"), "{e}");
        assert!(matches!(a.standing(&over.key), Standing::Unknown));
        // re-approving one it holds is not a new vouch
        a.approve(approval(0, Ceiling::Viewer, "box", Via::Vouch(voucher)))
            .unwrap();
        a.approve(approval(
            VOUCHED_MAX as u8,
            Ceiling::Editor,
            "box",
            Via::Local,
        ))
        .unwrap();
        fs::remove_dir_all(&d).unwrap();

        let d = tmpdir("caps-total");
        let many: Vec<Approval> = (0..APPROVED_MAX)
            .map(|i| {
                let public = Identity::generate().unwrap().public;
                Approval {
                    key: public.id(),
                    public,
                    ceiling: Ceiling::Viewer,
                    name: Name::new(&"n".repeat(crate::proto::NAME_MAX)).unwrap(),
                    added_unix: i as u64,
                    via: Via::Vouch(test_keys(9).id()),
                }
            })
            .collect();
        let grants: Vec<Grant> = many
            .iter()
            .map(|a| Grant {
                approval: a.clone(),
                scope: None,
                until: None,
            })
            .collect();
        let text = render_approved(&grants).unwrap();
        assert!((text.len() as u64) < PEERS_MAX_BYTES / 2, "{}", text.len());
        let longest: Vec<Grant> = many
            .iter()
            .map(|a| Grant {
                approval: a.clone(),
                scope: Some("p".repeat(SCOPE_MAX)),
                until: Some(u64::MAX),
            })
            .collect();
        // a full store of the longest scopes still fits what the reader accepts
        let long = render_approved(&longest).unwrap();
        assert!(parse_approved(&long).unwrap().len() == APPROVED_MAX);
        write_atomic(&d, APPROVED_FILE, text.as_bytes()).unwrap();
        let a = Approvals::load(&d).unwrap();
        assert_eq!(a.approved().len(), APPROVED_MAX);
        let e = a
            .approve(approval(1, Ceiling::Viewer, "one more", Via::Local))
            .unwrap_err();
        assert!(e.to_string().contains("approved already"), "{e}");
        fs::remove_dir_all(&d).unwrap();

        // the writer refuses what the reader would refuse
        let flood: Vec<Grant> = grants
            .iter()
            .cycle()
            .take(APPROVED_MAX * 3)
            .cloned()
            .collect();
        assert!(render_approved(&flood).is_err());
    }

    #[test]
    fn malformed_lines_and_mismatched_keys_are_refused() {
        let x = test_keys(1);
        let y = test_keys(2);
        let line = |id: &PeerKey, ceiling: &str, via: &str| {
            format!(
                "v3 {} {ceiling} {} my box 5 {via}\n",
                id.to_b64(),
                x.to_b64()
            )
        };
        let ok = parse_approved(&line(&x.id(), "editor", "sas")).unwrap();
        assert_eq!(ok[0].approval.name.as_str(), "my box");
        assert_eq!(ok[0].approval.ceiling, Ceiling::Editor);
        assert_eq!((ok[0].scope.as_deref(), ok[0].until), (None, None));
        assert!(parse_approved(&line(&y.id(), "editor", "sas")).is_err());
        assert!(parse_approved(&line(&x.id(), "owner", "sas")).is_err());
        assert!(parse_approved(&line(&x.id(), "viewer", "vouch:xyz")).is_err());
        assert!(parse_approved(&line(&x.id(), "viewer", "pairing")).is_err());
        assert!(parse_approved(&line(&x.id(), "viewer", "sas").replacen("v3", "v2", 1)).is_err());
        assert!(
            parse_approved(
                &[
                    line(&x.id(), "viewer", "sas"),
                    line(&x.id(), "editor", "local")
                ]
                .concat()
            )
            .is_err()
        );
        assert!(parse_denied(&format!("v3 {} 4 old laptop\n", x.id().to_b64())).is_ok());
        assert!(parse_denied(&format!("v3 {} x old\n", x.id().to_b64())).is_err());
        assert!(parse_denied(&format!("v3 {}\n", x.id().to_b64())).is_err());
    }

    // a test directory that goes when the test ends, passed or not
    struct Tmp(PathBuf);

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn tmp(tag: &str) -> Tmp {
        Tmp(tmpdir(tag))
    }

    #[test]
    fn an_approval_holds_only_in_the_scope_it_was_given_in() {
        let d = tmp("scopes");
        let lan = Approvals::load(&d.0).unwrap();
        let (a, b) = (lan.in_project(S, "prj_a"), lan.in_project(S, "prj_b"));
        let x = approval(1, Ceiling::Viewer, "guest", Via::Sas);
        b.approve(x.clone()).unwrap();
        assert!(matches!(b.standing(&x.key), Standing::Approved(_)));
        assert!(matches!(a.standing(&x.key), Standing::Unknown));
        assert!(matches!(lan.standing(&x.key), Standing::Unknown));

        // the same key may hold a different ceiling in another project
        a.approve(approval(1, Ceiling::Editor, "guest", Via::Sas))
            .unwrap();
        assert_eq!(a.ceiling(&x.key), Some(Ceiling::Editor));
        assert_eq!(b.ceiling(&x.key), Some(Ceiling::Viewer));
        assert_eq!(lan.approved().len(), 1, "one machine, listed once");
        assert_eq!(lan.grants().len(), 2);

        let fresh = Approvals::load(&d.0).unwrap();
        assert_eq!(
            fresh.in_project(S, "prj_a").ceiling(&x.key),
            Some(Ceiling::Editor)
        );
        assert_eq!(
            fresh.in_project(S, "prj_b").ceiling(&x.key),
            Some(Ceiling::Viewer)
        );
        assert_eq!(fresh.ceiling(&x.key), None);

        // a deny takes the key out of every scope
        assert!(fresh.deny(&x.key, x.name.clone(), 3).unwrap().is_some());
        for s in [&a, &b, &lan] {
            assert!(matches!(s.standing(&x.key), Standing::Denied(_)));
        }
        assert!(Approvals::load(&d.0).unwrap().grants().is_empty());
    }

    #[test]
    fn a_file_without_scopes_reads_as_lan_trust_only() {
        let d = tmp("legacy");
        let x = test_keys(1);
        let legacy = format!(
            "v3 {} editor {} old box 5 sas\n",
            x.id().to_b64(),
            x.to_b64()
        );
        write_atomic(&d.0, APPROVED_FILE, legacy.as_bytes()).unwrap();
        let lan = Approvals::load(&d.0).unwrap();
        assert_eq!(lan.ceiling(&x.id()), Some(Ceiling::Editor));
        assert_eq!(lan.in_project(S, "prj_a").ceiling(&x.id()), None);
        // writing keeps the old line as it was
        lan.in_project(S, "prj_a")
            .approve(approval(2, Ceiling::Viewer, "new", Via::Sas))
            .unwrap();
        let text = fs::read_to_string(d.0.join(APPROVED_FILE)).unwrap();
        assert!(text.starts_with(&legacy), "{text}");
        let tail = format!(" sas in:{}", project_token(S, "prj_a"));
        assert!(text.lines().nth(1).unwrap().ends_with(&tail), "{text}");
    }

    #[test]
    fn scope_and_lapse_round_trip_and_bad_tokens_are_refused() {
        let x = test_keys(1);
        let line = |tail: &str| {
            format!(
                "v3 {} viewer {} a name in:x 5 local{tail}\n",
                x.id().to_b64(),
                x.to_b64()
            )
        };
        let ok = parse_approved(&line(" in:prj_1 until:99")).unwrap();
        assert_eq!(ok[0].approval.name.as_str(), "a name in:x");
        assert_eq!(
            (ok[0].scope.as_deref(), ok[0].until),
            (Some("prj_1"), Some(99))
        );
        let rev = parse_approved(&line(" until:99 in:prj_1")).unwrap();
        assert_eq!(
            (rev[0].scope.as_deref(), rev[0].until),
            (Some("prj_1"), Some(99))
        );
        for bad in [
            " in:",
            " in:a b",
            " in:#zz",
            " until:x",
            " in:a in:b",
            " until:1 until:2",
        ] {
            assert!(parse_approved(&line(bad)).is_err(), "{bad:?}");
        }
        let two = [line(" in:p1"), line(" in:p2"), line("")].concat();
        assert_eq!(parse_approved(&two).unwrap().len(), 3);
        assert!(parse_approved(&[line(" in:p1"), line(" in:p1")].concat()).is_err());

        // a relay project is one scope across its sessions, its owner's and its server's alone, and never a cloud
        // project's scope
        let relay = Approvals::load(&tmp("relay-scope").0).unwrap();
        let web = relay.in_relay("proj.sh", "owner:u1", "web");
        assert_eq!(
            web.scope(),
            relay.in_relay("proj.sh", "owner:u1", "web").scope()
        );
        assert_ne!(
            web.scope(),
            relay.in_relay("proj.sh", "owner:u1", "web2").scope()
        );
        assert_ne!(
            web.scope(),
            relay.in_relay("proj.sh", "owner:u2", "web").scope()
        );
        assert_ne!(
            web.scope(),
            relay.in_relay("other.host", "owner:u1", "web").scope()
        );
        assert_ne!(web.scope(), relay.in_project("proj.sh", "web").scope());
        assert!(token_ok(web.scope().unwrap()));

        // a cloud project's scope names its server, and every id, plain or not, is a digest
        let a = relay.in_project("proj.sh", "prj_1");
        assert_ne!(a.scope(), relay.in_project("evil.example", "prj_1").scope());
        assert_ne!(a.scope(), Some("prj_1"));
        for id in ["prj_1", "a b/c"] {
            let t = project_token("proj.sh", id);
            assert!(
                t.starts_with('#') && token_ok(&t) && !plain_scope(&t),
                "{t}"
            );
        }
    }

    #[test]
    fn a_lapsed_approval_stops_counting_and_only_lapsing_ones_renew() {
        let d = tmp("lapse");
        let p = Approvals::load(&d.0).unwrap().in_project(S, "prj_a");
        let now = now_unix();
        let boxed = approval(1, Ceiling::Editor, "box", Via::Local);
        let kept = approval(2, Ceiling::Editor, "laptop", Via::Sas);
        p.approve_until(boxed.clone(), now + 60).unwrap();
        p.approve(kept.clone()).unwrap();
        assert_eq!(p.renew(&[boxed.key, kept.key], now + 3600).unwrap(), 1);
        let g = p.grants();
        let until = |k: &PeerKey| g.iter().find(|x| x.approval.key == *k).unwrap().until;
        assert_eq!(until(&boxed.key), Some(now + 3600));
        assert_eq!(
            until(&kept.key),
            None,
            "a lasting approval never gains a lapse"
        );

        // raising the ceiling keeps the lapse
        assert!(p.raise(&boxed.key, Ceiling::Viewer).unwrap());
        assert_eq!(p.grants()[0].until, Some(now + 3600));

        p.approve_until(boxed.clone(), now.saturating_sub(1))
            .unwrap();
        assert!(matches!(p.standing(&boxed.key), Standing::Unknown));
        assert_eq!(
            p.renew(&[boxed.key], now + 3600).unwrap(),
            0,
            "a lapsed one is gone"
        );
        assert!(!p.raise(&boxed.key, Ceiling::Editor).unwrap());
        p.approve(approval(3, Ceiling::Viewer, "other", Via::Sas))
            .unwrap();
        let text = fs::read_to_string(d.0.join(APPROVED_FILE)).unwrap();
        assert!(
            !text.contains(" box "),
            "a lapsed approval is dropped on the next write: {text}"
        );
    }

    #[test]
    fn two_writers_never_drop_each_others_change() {
        let d = tmp("writers");
        const EACH: u8 = 24;
        let run = |base: u8| {
            let dir = d.0.clone();
            std::thread::spawn(move || {
                let store = Approvals::load(&dir).unwrap().in_project(S, "prj_a");
                for n in 0..EACH {
                    store
                        .approve(approval(base + n, Ceiling::Viewer, "m", Via::Sas))
                        .unwrap();
                }
            })
        };
        let (x, y) = (run(0), run(100));
        x.join().unwrap();
        y.join().unwrap();
        let all = Approvals::load(&d.0).unwrap().grants();
        assert_eq!(all.len(), usize::from(EACH) * 2);
    }

    #[test]
    fn a_vouch_from_a_denied_voucher_is_refused() {
        let d = tmp("vouch-denied");
        let a = Approvals::load(&d.0).unwrap().in_relay(S, "owner:u", "web");
        let voucher = approval(1, Ceiling::Editor, "editor", Via::Sas);
        a.approve(voucher.clone()).unwrap();
        a.deny(&voucher.key, voucher.name.clone(), 3).unwrap();
        let boxed = approval(2, Ceiling::Editor, "box", Via::Vouch(voucher.key));
        assert_eq!(
            a.approve_until(boxed.clone(), now_unix() + 60)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(matches!(a.standing(&boxed.key), Standing::Unknown));
    }

    #[test]
    fn epoch_marks_only_rise_and_survive_a_restart() {
        let d = tmp("marks");
        let m = EpochMarks::new(&d.0);
        let (pa, pb, odd) = (
            project_token(S, "prj_a"),
            project_token(S, "prj_b"),
            project_token(S, "odd id/x"),
        );
        assert_eq!(m.get(&pa).unwrap(), None);
        assert_eq!(
            m.raise(&pa, 3, 10).unwrap(),
            Mark {
                epoch: 3,
                since: 10
            }
        );
        assert_eq!(
            m.raise(&pa, 2, 20).unwrap(),
            Mark {
                epoch: 3,
                since: 10
            }
        );
        assert_eq!(
            m.raise(&pa, 3, 30).unwrap(),
            Mark {
                epoch: 3,
                since: 10
            }
        );
        m.raise(&odd, 1, 5).unwrap();
        let again = EpochMarks::new(&d.0);
        assert_eq!(
            again.get(&pa).unwrap(),
            Some(Mark {
                epoch: 3,
                since: 10
            })
        );
        assert_eq!(again.get(&odd).unwrap(), Some(Mark { epoch: 1, since: 5 }));
        assert_eq!(again.get(&pb).unwrap(), None);
        assert!(m.raise("not a token", 1, 1).is_err());
        #[cfg(unix)]
        assert!(crate::sys::private::is_private(&d.0.join(EPOCHS_FILE)));
        assert!(parse_marks("v1 prj_a 3 1\nv1 prj_a 4 1\n").is_err());
        assert!(parse_marks("v1 a b 3\n").is_err());
        assert!(parse_marks("v2 a 3 1\n").is_err());
    }

    #[test]
    fn epoch_marks_lower_only_the_named_project_and_only_downwards() {
        let d = tmp("marks-lower");
        let m = EpochMarks::new(&d.0);
        let (pa, pb) = (project_token(S, "prj_a"), project_token(S, "prj_b"));
        m.raise(&pa, 5, 10).unwrap();
        m.raise(&pb, 4, 11).unwrap();
        let file = || fs::read_to_string(d.0.join(EPOCHS_FILE)).unwrap();
        let before = file();

        for (from, to) in [(5, Some(5)), (5, Some(6)), (5, Some(9))] {
            let e = m.lower(&pa, from, to, 99).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{from} {to:?}");
        }
        assert_eq!(
            m.lower(&pa, 4, Some(2), 99).unwrap_err().kind(),
            io::ErrorKind::InvalidInput,
            "a mark that is not the one read"
        );
        assert_eq!(
            m.lower(&project_token(S, "prj_none"), 5, Some(2), 99)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(m.lower("not a token", 5, Some(2), 99).is_err());
        assert_eq!(file(), before, "a refusal leaves the file as it was");

        assert_eq!(
            m.lower(&pa, 5, Some(2), 99).unwrap(),
            Some(Mark {
                epoch: 2,
                since: 99
            })
        );
        assert_eq!(
            m.get(&pa).unwrap(),
            Some(Mark {
                epoch: 2,
                since: 99
            })
        );
        assert_eq!(
            m.get(&pb).unwrap(),
            Some(Mark {
                epoch: 4,
                since: 11
            })
        );
        assert_eq!(file(), format!("v1 {pa} 2 99\nv1 {pb} 4 11\n"));
        #[cfg(unix)]
        assert!(crate::sys::private::is_private(&d.0.join(EPOCHS_FILE)));
        let leftovers: Vec<_> = fs::read_dir(&d.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains("tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");

        assert_eq!(m.lower(&pb, 4, None, 100).unwrap(), None);
        assert_eq!(m.get(&pb).unwrap(), None);
        assert_eq!(file(), format!("v1 {pa} 2 99\n"));
        assert_eq!(
            m.raise(&pa, 1, 200).unwrap(),
            Mark {
                epoch: 2,
                since: 99
            },
            "raising still never lowers"
        );
    }
}
