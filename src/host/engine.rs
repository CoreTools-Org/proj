use super::local::LocalClient;
use super::unsaid::Unsaid;
use super::{
    COMMIT_QUEUE, Core, EVENT_QUEUE, FETCH_QUEUE, FETCH_THREADS, GUESTS_MAX, Guest, HASH_THREADS,
    INDEX_FILE, LIGHT_THREADS, LOCK_FILE, SessionCtx, apply, commit, content, hasher, lock, peek,
    prime_rules, rules_from_tree, serve, spawn, sweep_temps, write,
};
use crate::crypto::trust::{PeerKey, PublicKeys, Trust, ensure_private_dir};
use crate::ignore::rules::{Class, Rules};
use crate::index::persist;
use crate::index::scan::{SCANNED_DIRS, SCANNED_ENTRIES};
use crate::net::conn::{CloseReason, Session};
use crate::proto::{
    Bye, Change, Hello, Meta, Msg, Name, RelPath, Seq, WireErr,
    hs::{Ceiling, Role},
};
use crate::sys::fd::{AsFd, OwnedFd};
use crate::sys::fs::{FlockOperation, Mode, OFlags};
use crate::sys::{self, WatchEvent};
use crate::tui::{ConnState, LoadProgress, PeerView, UiBus};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, bounded};
use rustc_hash::FxHashMap;
use std::{
    collections::VecDeque,
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime},
};

pub type GuestId = u64;
pub use super::content::{ContentSource, RangeSource};

const SCAN_REPORT_EVERY: Duration = Duration::from_millis(100);
// how long a start waits for the state dir lock while a sweep or a stopping engine still holds it
const LOCK_WAIT: Duration = Duration::from_secs(15);

// how a lazy tree opens
pub enum Lazy {
    // the tree on disk was just prepared from the manifest: the manifest is the index
    Seed(Vec<(RelPath, Meta)>),
    // the saved index; when it cannot be read, the tree is rebuilt as `Recover` answers
    Resume(Recover),
    // the saved index is not trusted to hold every entry: the tree is rebuilt as `Rebuild::Merge` does
    Merge(Vec<(RelPath, Meta)>),
}

// how a lazy tree whose saved index cannot be read is rebuilt
pub enum Rebuild {
    // the tree on disk was prepared from the manifest again
    Fresh(Vec<(RelPath, Meta)>),
    // disk is indexed over the manifest; a manifest entry missing from disk stays still to fetch
    Merge(Vec<(RelPath, Meta)>),
}

pub type Recover = Box<dyn FnOnce() -> io::Result<Rebuild> + Send>;

// who a session is once its peer has been vouched for
#[derive(Clone, Debug)]
pub struct Attach {
    pub name: Name,
    pub read_only: bool,
}

// what a relay host asks its user before a guest attaches
#[derive(Clone, Debug)]
pub enum Approve {
    // first contact, or a guest that asked to see the code: approved by the code at the role the roster grants
    Code {
        name: Name,
        role: Ceiling,
        plan_read_only: bool,
    },
    // an approved key whose roster role is above its ceiling: it attaches at the ceiling and the user may raise it
    Raise {
        attach: Attach,
        from: Ceiling,
        to: Ceiling,
    },
}

// another machine's keys a guest vouched for over its own session
#[derive(Clone, Debug)]
pub struct Vouched {
    pub from: PeerKey,
    pub from_name: Name,
    pub public: PublicKeys,
    pub ceiling: Ceiling,
}

// answers whether a peer key may attach, and how; consulted again when a session arrives, so a revoked key is refused
pub trait Admit: Send + Sync {
    fn admitted(&self, key: &PeerKey) -> Option<Attach>;
}

impl Admit for Trust {
    fn admitted(&self, key: &PeerKey) -> Option<Attach> {
        self.get(key)
            .filter(|e| e.role == Role::Guest)
            .map(|e| Attach {
                name: e.name,
                read_only: false,
            })
    }
}

// called with the tree lock held, from the thread publishing the batch: it must not block
pub trait Tap: Send + Sync {
    fn batch(&self, seq: Seq, changes: &[Change], origin: Option<GuestId>);
}

// publishes the walk's counters to the interface while the index is built, and clears them when dropped
struct ScanReport {
    stop: Option<Sender<()>>,
    handle: Option<JoinHandle<()>>,
    ui: Arc<UiBus>,
}

impl ScanReport {
    // `total` is the entry count of the index being refreshed, 0 for a first scan
    fn start(ui: &Arc<UiBus>, total: u64) -> Self {
        SCANNED_DIRS.store(0, Ordering::Relaxed);
        SCANNED_ENTRIES.store(0, Ordering::Relaxed);
        let (stop, rx) = bounded::<()>(1);
        let u = ui.clone();
        let handle = std::thread::Builder::new()
            .name("proj-scan-progress".into())
            .spawn(move || {
                let mut last = u64::MAX;
                loop {
                    let done = SCANNED_ENTRIES.load(Ordering::Relaxed);
                    if done != last {
                        last = done;
                        u.update(|s| {
                            s.load = Some(LoadProgress {
                                step: "indexing",
                                done,
                                total,
                                bytes: 0,
                            })
                        });
                    }
                    if !matches!(
                        rx.recv_timeout(SCAN_REPORT_EVERY),
                        Err(RecvTimeoutError::Timeout)
                    ) {
                        break;
                    }
                }
            })
            .ok();
        Self {
            stop: Some(stop),
            handle,
            ui: ui.clone(),
        }
    }
}

impl Drop for ScanReport {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        self.ui.update(|s| s.load = None);
    }
}

// an admitted write, kept from upload until it is published to the tap or fails
pub struct Admission {
    grant: Box<dyn Grant>,
    pub(crate) ask: Ask,
}

impl Admission {
    pub(crate) fn new(grant: Box<dyn Grant>, ask: Ask) -> Self {
        Self { grant, ask }
    }

    pub(crate) fn reach(&mut self, bytes: u64) -> Result<(), WireErr> {
        self.grant.reach(bytes)
    }
}

// an admitted write as the engine sees it while the bytes arrive
pub trait Grant: Send {
    // `bytes` are about to be on disk: what an upload has received, then the whole size at commit
    fn reach(&mut self, _bytes: u64) -> Result<(), WireErr> {
        Ok(())
    }
}

impl Grant for () {}

// what one write asks of the admission hook
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ask {
    // the size a created or grown file is left at, counted against the quota; 0 when nothing grows
    pub size: u64,
    // the most the write puts on disk before it lands: its staged upload, then its new content
    pub disk: u64,
    // the write adds an entry the tree did not have
    pub entry: bool,
}

// asked before a write that creates, grows or stages; an Err refuses it before anything is staged
pub type AdmitWrite = Arc<dyn Fn(&RelPath, Ask) -> Result<Box<dyn Grant>, WireErr> + Send + Sync>;

// worker threads an engine keeps for its whole life; a pool never has fewer than one, or its queue would stall
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pools {
    // large fetches, ranges and streams
    pub fetch: usize,
    // small fetches, batches, resolves and hash checks, so they never queue behind a stream
    pub light: usize,
    // fills in the hashes of pending entries
    pub hash: usize,
}

impl Default for Pools {
    fn default() -> Self {
        Self {
            fetch: FETCH_THREADS,
            light: LIGHT_THREADS,
            hash: HASH_THREADS,
        }
    }
}

pub struct EngineCfg {
    pub root: PathBuf,
    pub state_dir: PathBuf,
    pub project: Name,
    // false: nothing but the engine writes the root, so no platform watcher runs
    pub watch: bool,
    pub tap: Option<Arc<dyn Tap>>,
    pub ui: Option<Arc<UiBus>>,
    // cloud projects: .git is writable by one editor session at a time (the claim); off keeps it read-only for guests
    pub git_claim: bool,
    // consulted before a commit creates or grows a file; None leaves writes unchecked, as on a LAN host
    pub admit_write: Option<AdmitWrite>,
    // someone else's upload (cloud projects): git never runs in it and its config, gitlinks and commondir are not followed outside the root
    pub untrusted_tree: bool,
}

#[derive(Clone, Debug)]
pub struct GuestInfo {
    pub id: GuestId,
    pub key: PeerKey,
    pub name: Name,
    pub read_only: bool,
    pub tx: u64,
    pub rx: u64,
    // this session holds the git claim
    pub git_claim: bool,
}

struct Live {
    h: JoinHandle<()>,
    key: PeerKey,
    link: crate::net::conn::Link,
    // admitted through a relay front, so it ends with that front and never reaches the lan hub
    relayed: bool,
}

// the index, the watcher, the committer and the serving pools of one project root; front doors hand it sessions
pub struct Engine {
    core: Arc<Core>,
    recovered: bool,
    jobs: Sender<commit::Job>,
    fetch: Sender<serve::FetchJob>,
    light: Sender<serve::FetchJob>,
    next_id: AtomicU64,
    live: Mutex<Vec<Live>>,
    wake: Receiver<()>,
    stop_tx: Sender<()>,
    commit_h: JoinHandle<()>,
    apply_h: JoinHandle<()>,
    unsaid: Option<Unsaid>,
    fetch_hs: Vec<JoinHandle<()>>,
    light_hs: Vec<JoinHandle<()>>,
    hasher: hasher::Hasher,
    // fetches whole the cold files that ranged reads keep asking for
    fill_h: Option<JoinHandle<()>>,
    spool: PathBuf,
    lock: OwnedFd,
}

// held for the engine's life so a retention sweep never removes the dir; counts only while its file is still in place
fn lock_state_dir(dir: &Path) -> io::Result<OwnedFd> {
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        ensure_private_dir(dir)?;
        let path = dir.join(LOCK_FILE);
        let fd = crate::sys::fs::open(
            &path,
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )?;
        match crate::sys::fs::flock(&fd, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {
                let held = sys::stat_key(fd.as_fd())?;
                let named = sys::stat_key_path(&path, false).ok();
                if named.is_some_and(|n| n.dev == held.dev && n.ino == held.ino) {
                    return Ok(fd);
                }
            }
            Err(crate::sys::fs::Errno::WOULDBLOCK) => {}
            Err(e) => return Err(e.into()),
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("{} is in use by another proj engine", dir.display()),
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

impl Engine {
    pub fn start(cfg: EngineCfg) -> io::Result<Engine> {
        Self::start_pooled(cfg, Pools::default())
    }

    pub fn start_pooled(cfg: EngineCfg, pools: Pools) -> io::Result<Engine> {
        Self::start_inner(cfg, None, None, pools)
    }

    pub fn start_lazy(cfg: EngineCfg, open: Lazy, source: ContentSource) -> io::Result<Engine> {
        Self::start_lazy_pooled(cfg, open, source, Pools::default())
    }

    pub fn start_lazy_pooled(
        cfg: EngineCfg,
        open: Lazy,
        source: ContentSource,
        pools: Pools,
    ) -> io::Result<Engine> {
        if cfg.watch || !cfg.untrusted_tree {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "lazy content requires an exclusive untrusted tree",
            ));
        }
        Self::start_inner(cfg, Some(open), Some(source), pools)
    }

    fn start_inner(
        cfg: EngineCfg,
        open: Option<Lazy>,
        source: Option<ContentSource>,
        pools: Pools,
    ) -> io::Result<Engine> {
        let started = SystemTime::now();
        sys::keep_dataless();
        let lock = lock_state_dir(&cfg.state_dir)?;
        let index_path = cfg.state_dir.join(INDEX_FILE);
        // a lazy tree never falls back to a bare scan, which would hold only the files fetched so far
        let (manifest, merge, loaded) = match open {
            None => (None, false, persist::load_index(&index_path)),
            Some(Lazy::Seed(entries)) => (Some(entries), false, None),
            Some(Lazy::Merge(entries)) => (Some(entries), true, None),
            Some(Lazy::Resume(recover)) => match persist::load_index(&index_path) {
                Some(loaded) => (None, false, Some(loaded)),
                None => match recover()? {
                    Rebuild::Fresh(entries) => (Some(entries), false, None),
                    Rebuild::Merge(entries) => (Some(entries), true, None),
                },
            },
        };
        let root_path = crate::sys::paths::canonicalize(&cfg.root)?;

        let root_fd = crate::sys::fs::open(
            &root_path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let mut rules = Rules::new(&[]);
        rules.set_git_claim(cfg.git_claim);
        rules.set_untrusted_tree(cfg.untrusted_tree);
        let seeded = manifest.is_some() && !merge;
        let mut loaded = match manifest {
            Some(mut entries) => {
                if merge {
                    if source.is_some() {
                        content::replay_move_entries(&index_path, root_fd.as_fd(), &mut entries)?;
                    }
                    content::restore_missing(root_fd.as_fd(), &entries)?;
                }
                let tree = content::seed(&rules, entries)?;
                if !merge {
                    persist::save_index(&index_path, &tree, None)?;
                }
                Some((tree, None))
            }
            None => loaded,
        };
        match &loaded {
            Some((t, _)) => rules_from_tree(root_fd.as_fd(), &root_path, t, &mut rules),
            None => prime_rules(root_fd.as_fd(), &root_path, &mut rules),
        }
        // a directory rename cut off before the index recorded it moves its unfetched entries now
        let moved = match (&source, &mut loaded) {
            (Some(_), Some((t, _))) if !seeded && !merge => {
                content::replay_move(&index_path, root_fd.as_fd(), t, &rules)?
            }
            // replayed into the manifest above; the record goes once the merged index is saved
            _ if merge => false,
            _ => {
                content::drop_move(&index_path)?;
                false
            }
        };
        drop(root_fd);
        let rules = Arc::new(RwLock::new(rules));

        let (ev_tx, ev_rx) = bounded::<Vec<WatchEvent>>(EVENT_QUEUE);
        let resume = loaded.as_ref().and_then(|(_, r)| *r);
        // the watcher starts before the scan so nothing that changes during the walk is missed
        let echoes = Arc::new(sys::Echoes::default());
        let watcher: Box<dyn sys::Watcher> = if cfg.watch {
            let filter: sys::DirFilter = {
                let r = rules.clone();
                Arc::new(move |d: &RelPath| {
                    // the fsevents callback must not wait on the rules: fseventsd drops a stalled client's events
                    #[cfg(target_os = "macos")]
                    let rules = match r.try_read() {
                        Ok(g) => g,
                        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
                        Err(std::sync::TryLockError::WouldBlock) => return true,
                    };
                    #[cfg(not(target_os = "macos"))]
                    let rules = super::read(&r);
                    matches!(rules.classify(d, true), Class::Synced | Class::GitRo)
                })
            };
            sys::start_watcher_echoes(
                &root_path,
                resume,
                ev_tx.clone(),
                Some(filter),
                echoes.clone(),
            )?
        } else {
            Box::new(sys::NullWatcher)
        };
        let replay = cfg!(target_os = "macos")
            && resume.is_some_and(|t| {
                t.event_id != 0 && watcher.resume_token().is_some_and(|w| w.volume == t.volume)
            });
        // after an unclean exit guests may hold seqs past the saved index, so its seq space is retired
        let clean = loaded
            .as_ref()
            .is_some_and(|(t, _)| persist::take_clean(&index_path, t))
            && !merge
            && !moved;
        let stale = loaded.is_some() && !clean && !seeded;
        let before = loaded.as_ref().map_or(0, |(t, _)| t.len() as u64);
        let report = cfg
            .ui
            .as_ref()
            .filter(|_| !replay)
            .map(|ui| ScanReport::start(ui, before));
        let tree = {
            let mut r = write(&rules);
            let mut t = match loaded {
                Some((t, _)) if replay || seeded => t,
                Some((t, _)) => crate::index::scan::rescan(&root_path, &mut r, t)?,
                None => crate::index::scan::scan(&root_path, &mut r)?,
            };
            if stale {
                t.renew_index(crate::index::scan::new_index_id()?);
            }
            if merge || moved {
                persist::save_index(&index_path, &t, None)?;
                content::drop_move(&index_path)?;
            }
            t
        };
        drop(report);

        let (kick_tx, kick_rx) = bounded::<()>(1);
        let mut core = Core::new(root_path, cfg.project, tree, rules, ev_tx)?;
        core.ui = cfg.ui.clone();
        core.kick = Some(kick_tx);
        core.echoes = echoes;
        core.tap = cfg.tap;
        core.admit_write = cfg.admit_write;
        if let Some(source) = source {
            let content = content::Content::new(source, index_path.clone());
            content.promoted.store(stale, Ordering::Release);
            core.content = Some(content);
        }
        let core = Arc::new(core);
        if let Some(ui) = &cfg.ui {
            ui.feed().set_source(Arc::new(peek::HostPeek::new(&core)));
        }

        let (stop_tx, stop_rx) = bounded::<()>(1);
        let applier = apply::Applier::new(core.clone(), watcher, ev_rx, stop_rx, index_path);
        let apply_h = spawn("proj-apply", move || applier.run())?;
        let unsaid = (cfg!(target_os = "macos") && cfg.watch)
            .then(|| Unsaid::start(core.clone()))
            .transpose()?;
        let (job_tx, job_rx) = bounded::<commit::Job>(COMMIT_QUEUE);
        let commit_h = {
            let c = core.clone();
            spawn("proj-commit", move || commit::run(&c, &job_rx))?
        };
        let (fetch_tx, fetch_rx) = bounded::<serve::FetchJob>(FETCH_QUEUE);
        let pools = Pools {
            fetch: pools.fetch.max(1),
            light: pools.light.max(1),
            hash: pools.hash.max(1),
        };
        let mut fetch_hs = Vec::with_capacity(pools.fetch);
        for _ in 0..pools.fetch {
            let (c, rx) = (core.clone(), fetch_rx.clone());
            fetch_hs.push(spawn("proj-fetch", move || serve::run(&c, &rx))?);
        }
        drop(fetch_rx);
        let (light_tx, light_rx) = bounded::<serve::FetchJob>(FETCH_QUEUE);
        let mut light_hs = Vec::with_capacity(pools.light);
        for _ in 0..pools.light {
            let (c, rx) = (core.clone(), light_rx.clone());
            light_hs.push(spawn("proj-light", move || serve::run(&c, &rx))?);
        }
        drop(light_rx);
        {
            let c = core.clone();
            spawn("proj-sweep", move || sweep_temps(&c, started))?;
        }
        let hasher = hasher::start(core.clone(), pools.hash);
        let fill_h = match &core.content {
            Some(content) => {
                let (queue, weak) = (content.fill_queue(), Arc::downgrade(&core));
                Some(spawn("proj-fill", move || {
                    content::Content::fill_behind(&weak, &queue)
                })?)
            }
            None => None,
        };

        Ok(Engine {
            core,
            recovered: stale,
            jobs: job_tx,
            fetch: fetch_tx,
            light: light_tx,
            next_id: AtomicU64::new(1),
            live: Mutex::new(Vec::new()),
            wake: kick_rx,
            stop_tx,
            commit_h,
            apply_h,
            unsaid,
            fetch_hs,
            light_hs,
            hasher,
            fill_h,
            spool: cfg.state_dir,
            lock,
        })
    }

    // lets a ranged read of a file not yet on disk be answered without fetching it whole; only a lazy engine uses it
    pub fn serve_ranges(&self, ranges: RangeSource) {
        if let Some(content) = &self.core.content {
            content.serve_ranges(ranges);
        }
    }

    pub(crate) fn core(&self) -> &Arc<Core> {
        &self.core
    }

    pub(crate) fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    pub(crate) fn spool_dir(&self) -> &std::path::Path {
        &self.spool
    }

    // true while no further session can be taken
    pub(crate) fn full(&self) -> bool {
        let mut live = lock(&self.live);
        live.retain(|l| !l.h.is_finished());
        live.len() >= GUESTS_MAX
    }

    // the session starts at once and ends on its own; Err(Bye::Limit) when GUESTS_MAX are attached
    pub fn attach(&self, sess: Session, who: Attach) -> Result<GuestId, Bye> {
        self.attach_with(sess, who, None)
    }

    // an early hello is one the peer sent while its pairing was still being confirmed
    pub(crate) fn attach_with(
        &self,
        sess: Session,
        who: Attach,
        early: Option<Hello>,
    ) -> Result<GuestId, Bye> {
        self.attach_from(sess, who, early, false)
    }

    // a session a relay front admitted: it is cut when that front goes, and carries no lan peer signalling
    pub(crate) fn attach_relayed(
        &self,
        sess: Session,
        who: Attach,
        early: Option<Hello>,
    ) -> Result<GuestId, Bye> {
        self.attach_from(sess, who, early, true)
    }

    fn attach_from(
        &self,
        sess: Session,
        who: Attach,
        early: Option<Hello>,
        relayed: bool,
    ) -> Result<GuestId, Bye> {
        let mut live = lock(&self.live);
        live.retain(|l| !l.h.is_finished());
        let Session { link, inbox, .. } = sess;
        if live.len() >= GUESTS_MAX {
            let _ = link.send(Msg::Bye(Bye::Limit));
            link.close(CloseReason::Local);
            return Err(Bye::Limit);
        }
        let id = self.next_id();
        let mut guest = Guest::new(id, link, who.name);
        guest.read_only = who.read_only;
        guest.relayed = relayed;
        let g = Arc::new(guest);
        let view = PeerView {
            id,
            name: g.name.clone(),
            fpr: g.key.fpr(),
            state: ConnState::Handshaking,
            rtt_us: 0,
        };
        self.core.ui(|s| s.peers.push(view));
        let ctx = SessionCtx {
            core: self.core.clone(),
            g: g.clone(),
            inbox,
            jobs: self.jobs.clone(),
            fetch: self.fetch.clone(),
            light: self.light.clone(),
            uploads: FxHashMap::default(),
            order: VecDeque::new(),
            held: FxHashMap::default(),
            queued: 0,
            live: false,
            last_ping: Instant::now(),
            last_reap: Instant::now(),
        };
        match spawn("proj-guest", move || ctx.run(early)) {
            Ok(h) => {
                live.push(Live {
                    h,
                    key: g.key,
                    link: g.link.clone(),
                    relayed,
                });
                Ok(id)
            }
            Err(_) => {
                g.link.close(CloseReason::Local);
                self.core.ui(|s| s.peers.retain(|p| p.id != id));
                Err(Bye::Shutdown)
            }
        }
    }

    // sessions of this key end as revoked; how many were still running
    pub fn drop_key(&self, key: &PeerKey) -> usize {
        self.close_key(key, CloseReason::Revoked)
    }

    // ends every session a relay front admitted; lan sessions stay. how many were still running
    pub fn close_relayed(&self, why: CloseReason) -> usize {
        let mut live = lock(&self.live);
        live.retain(|l| !l.h.is_finished());
        let mut n = 0;
        for l in live.iter().filter(|l| l.relayed) {
            l.link.close(why.clone());
            n += 1;
        }
        n
    }

    // the server revoked a machine on the relay: only the sessions the relay admitted end, so a lan guest that
    // shares the key keeps the trust this host gave it locally
    pub fn drop_relayed_key(&self, key: &PeerKey) -> usize {
        let mut live = lock(&self.live);
        live.retain(|l| !l.h.is_finished());
        let mut n = 0;
        for l in live.iter().filter(|l| l.relayed && l.key == *key) {
            l.link.close(CloseReason::Revoked);
            n += 1;
        }
        n
    }

    // a local close tells the guest to dial again, so it attaches with the rights it has now
    pub fn reattach_key(&self, key: &PeerKey) -> usize {
        self.close_key(key, CloseReason::Local)
    }

    fn close_key(&self, key: &PeerKey, why: CloseReason) -> usize {
        let mut live = lock(&self.live);
        live.retain(|l| !l.h.is_finished());
        let mut n = 0;
        for l in live.iter().filter(|l| l.key == *key) {
            l.link.close(why.clone());
            n += 1;
        }
        n
    }

    // a relay host hears here of every machine a guest vouches for
    pub fn on_vouch(&self, tx: Sender<Vouched>) {
        *lock(&self.core.vouch) = Some(tx);
    }

    // a host that took its relay front down hears of no more vouches
    pub fn clear_vouch(&self) {
        *lock(&self.core.vouch) = None;
    }

    // every guest's mutations are refused while on; fetches keep working
    pub fn set_read_only(&self, on: bool) {
        self.core.read_only.store(on, Ordering::Release);
    }

    pub fn guests(&self) -> Vec<GuestInfo> {
        let holder = self.git_claim_holder();
        lock(&self.core.hub.guests)
            .iter()
            .map(|g| GuestInfo {
                id: g.id,
                key: g.key,
                name: g.name.clone(),
                read_only: g.read_only,
                tx: g.tx.load(Ordering::Relaxed),
                rx: g.rx.load(Ordering::Relaxed),
                git_claim: holder == Some(g.id),
            })
            .collect()
    }

    // the session holding the git claim, if any; a holder idle past the limit no longer counts
    pub fn git_claim_holder(&self) -> Option<GuestId> {
        self.core.git_claim.holder(Instant::now()).map(|(id, _)| id)
    }

    // frees the claim if `guest` holds it; false when it did not
    pub fn release_git_claim(&self, guest: GuestId) -> bool {
        let freed = self.core.git_claim.release(guest);
        if freed {
            self.core.git_freed();
        }
        freed
    }

    // how long the claim holder may go without changing .git before the claim frees itself (30 s by default)
    pub fn set_git_claim_idle(&self, idle: Duration) {
        self.core.git_claim.set_idle(idle);
    }

    // every indexed entry, directories included, with the metadata guests are shown
    pub fn snapshot(&self) -> Vec<(RelPath, Meta)> {
        let tree = self.core.tree();
        let mut out = Vec::with_capacity(tree.len());
        apply::each_entry(&tree, &mut |p, e| out.push((p.clone(), e.meta.clone())));
        out
    }

    pub fn recovered(&self) -> bool {
        self.recovered
    }

    pub fn snapshot_for_reconcile(&self) -> io::Result<Vec<(RelPath, Meta)>> {
        let pending = {
            let tree = self.core.tree();
            let index = tree.index_id();
            let mut pending = Vec::with_capacity(tree.pending());
            tree.walk_matching_paths(
                |_, e| e.is_pending(),
                |path, e| {
                    pending.push((
                        path.clone(),
                        crate::proto::VerKey {
                            index,
                            ver: e.seq,
                            size: e.stat.size,
                        },
                    ))
                },
            );
            pending
        };
        for (path, key) in pending {
            serve::resolve_blob(&self.core, &path, &key, false)
                .map_err(|err| io::Error::other(format!("resolving {}: {err:?}", path.as_str())))?;
        }
        Ok(self.snapshot())
    }

    pub fn with_local_bytes<T>(&self, f: impl FnOnce(u64) -> T) -> T {
        let tree = self.core.tree();
        f(tree.local_bytes())
    }

    // None while any guest is attached, otherwise when the last one left (or the engine started)
    pub fn idle_since(&self) -> Option<Instant> {
        let mut live = lock(&self.live);
        live.retain(|l| !l.h.is_finished());
        if !live.is_empty() {
            return None;
        }
        Some(*lock(&self.core.last_guest))
    }

    // an in-process guest for writing into the tree under the same rules as a remote one
    pub fn local(&self) -> io::Result<LocalClient> {
        let name = Name::new("restore").map_err(|_| io::Error::other("client name"))?;
        LocalClient::connect(
            self,
            Attach {
                name,
                read_only: false,
            },
        )
    }

    pub fn lost(&self) -> bool {
        self.core.is_lost()
    }

    // ticks whenever something changed that a front door may want to show
    pub fn wake(&self) -> Receiver<()> {
        self.wake.clone()
    }

    // closes every session, drains the pools and saves the index as clean
    pub fn stop(self) -> io::Result<()> {
        let Engine {
            core,
            jobs,
            fetch,
            light,
            live,
            stop_tx,
            commit_h,
            apply_h,
            unsaid,
            fetch_hs,
            light_hs,
            hasher,
            fill_h,
            lock,
            ..
        } = self;
        let live = live.into_inner().unwrap_or_else(|e| e.into_inner());
        for l in &live {
            l.link.close(CloseReason::Local);
        }
        for l in live {
            let _ = l.h.join();
        }
        drop(jobs);
        let _ = commit_h.join();
        drop(fetch);
        drop(light);
        for h in fetch_hs.into_iter().chain(light_hs) {
            let _ = h.join();
        }
        if let Some(content) = &core.content {
            content.stop_filling();
        }
        if let Some(h) = fill_h {
            let _ = h.join();
        }
        hasher.stop();
        drop(unsaid);
        let _ = stop_tx.send(());
        let _ = apply_h.join();
        // a child forked mid-spawn shares the description until it execs, so closing alone can leave it locked
        let _ = crate::sys::fs::flock(&lock, FlockOperation::Unlock);
        drop(lock);
        core.ui(|s| s.peers.clear());
        if core.is_lost() {
            return Err(io::Error::other(
                "the project root was moved, removed or replaced; start proj again on the new tree",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::host::local::LocalErr;
    use crate::net::rpc::RpcError;
    use crate::proto::{
        Body, Expect, INLINE_MAX, Kind, LinkTarget, Mk, Op, Reply, Version, WireErr,
    };
    use std::path::Path;

    pub(crate) struct Tmp(pub(crate) PathBuf);
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub(crate) fn tmp() -> Tmp {
        let mut r = [0u8; 8];
        getrandom::fill(&mut r).unwrap();
        let p = std::env::temp_dir().join(format!(
            "proj-engine-{}-{:016x}",
            std::process::id(),
            u64::from_le_bytes(r)
        ));
        std::fs::create_dir_all(p.join("root")).unwrap();
        Tmp(p)
    }

    pub(crate) fn cfg(t: &Tmp, tap: Option<Arc<dyn Tap>>) -> EngineCfg {
        EngineCfg {
            root: t.0.join("root"),
            state_dir: t.0.join("state"),
            project: Name::new("t").unwrap(),
            watch: false,
            tap,
            ui: None,
            git_claim: false,
            admit_write: None,
            untrusted_tree: false,
        }
    }

    fn claim_cfg(t: &Tmp) -> EngineCfg {
        EngineCfg {
            git_claim: true,
            ..cfg(t, None)
        }
    }

    pub(crate) fn started(prep: impl FnOnce(&Path)) -> (Tmp, Engine) {
        let t = tmp();
        prep(&t.0.join("root"));
        let e = Engine::start(cfg(&t, None)).unwrap();
        (t, e)
    }

    fn wait_until(what: &str, f: impl Fn() -> bool) {
        wait_long(what, std::time::Duration::from_secs(10), f);
    }

    fn wait_long(what: &str, longest: std::time::Duration, f: impl Fn() -> bool) {
        let deadline = Instant::now() + longest;
        while !f() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn rp(s: &str) -> RelPath {
        RelPath::new(s).unwrap()
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_file_that_was_linked_leaves_the_index_when_deleted() {
        let t = tmp();
        let root = t.0.join("root");
        std::fs::create_dir(root.join("d")).unwrap();
        std::fs::write(root.join("d/tmp"), "x").unwrap();
        std::fs::hard_link(root.join("d/tmp"), root.join("d/obj")).unwrap();
        std::fs::remove_file(root.join("d/tmp")).unwrap();
        let on = EngineCfg {
            watch: true,
            ..cfg(&t, None)
        };
        let e = Engine::start(on).unwrap();
        let held = |p: &str| e.core.tree().get(&rp(p)).is_some();
        assert!(held("d/obj"));
        // the events of its creation have all been read once this one has, so none of them can give the deletion away
        std::fs::write(root.join("last"), "x").unwrap();
        let busy = std::time::Duration::from_secs(60);
        wait_long("the last event", busy, || held("last"));
        std::fs::remove_file(root.join("d/obj")).unwrap();
        wait_until("the deletion", || !held("d/obj"));
        e.stop().unwrap();
    }

    fn version_of(b: &[u8]) -> Version {
        Version {
            hash: *blake3::hash(b).as_bytes(),
            size: b.len() as u64,
        }
    }

    fn lazy_cfg(t: &Tmp) -> EngineCfg {
        EngineCfg {
            untrusted_tree: true,
            ..cfg(t, None)
        }
    }

    fn lazy_file(path: &str, bytes: &[u8]) -> (RelPath, Meta) {
        (
            rp(path),
            Meta {
                kind: Kind::File,
                perm: 0o640,
                size: bytes.len() as u64,
                mtime_ns: 1_600_000_000_000_000_000,
                ctime_ns: 0,
                hash: Some(version_of(bytes).hash),
                link: None,
                git_ro: false,
            },
        )
    }

    fn lazy_fetch(client: &LocalClient, path: &str) -> Result<Reply, RpcError> {
        client.call(Op::Fetch {
            path: rp(path),
            want: None,
            have: None,
            range: None,
        })
    }

    #[test]
    fn pool_sizes_default_to_the_built_in_counts_and_never_drop_below_one() {
        assert_eq!(
            Pools::default(),
            Pools {
                fetch: FETCH_THREADS,
                light: LIGHT_THREADS,
                hash: HASH_THREADS
            }
        );
        let t = tmp();
        let e = Engine::start(cfg(&t, None)).unwrap();
        assert_eq!(
            (e.fetch_hs.len(), e.light_hs.len()),
            (FETCH_THREADS, LIGHT_THREADS)
        );
        e.stop().unwrap();

        let t = tmp();
        let small = Pools {
            fetch: 0,
            light: 1,
            hash: 0,
        };
        let e = Engine::start_pooled(cfg(&t, None), small).unwrap();
        assert_eq!((e.fetch_hs.len(), e.light_hs.len()), (1, 1));
        e.stop().unwrap();
    }

    #[test]
    fn lazy_open_and_reopen_use_metadata_and_concurrent_reads_share_one_fill() {
        use std::io::Write;
        use std::sync::atomic::AtomicUsize;

        let t = tmp();
        let calls = Arc::new(AtomicUsize::new(0));
        let (started, entered) = bounded(1);
        let (release, gate) = bounded(1);
        let source: ContentSource = Arc::new({
            let calls = calls.clone();
            move |version, mut dest| {
                calls.fetch_add(1, Ordering::SeqCst);
                assert_eq!(version, version_of(b"cloud contents"));
                started
                    .send_timeout((), Duration::from_secs(5))
                    .map_err(io::Error::other)?;
                gate.recv_timeout(Duration::from_secs(5))
                    .map_err(io::Error::other)?;
                dest.write_all(b"cloud contents")?;
                Ok(Box::new(|| {}))
            }
        });
        let files = vec![
            lazy_file("first", b"cloud contents"),
            lazy_file("second", b"cloud contents"),
        ];
        let e =
            Engine::start_lazy(lazy_cfg(&t), Lazy::Seed(files.clone()), source.clone()).unwrap();
        let sorted = |mut entries: Vec<(RelPath, Meta)>| {
            entries.sort_by(|(a, _), (b, _)| a.as_str().cmp(b.as_str()));
            entries
        };
        assert_eq!(sorted(e.snapshot()), files);
        assert_eq!(sorted(e.snapshot_for_reconcile().unwrap()), files);
        assert_eq!(e.with_local_bytes(|n| n), 0);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let c1 = e.local().unwrap();
        let c2 = e.local().unwrap();
        std::thread::scope(|s| {
            let one = s.spawn(|| lazy_fetch(&c1, "first"));
            let two = s.spawn(|| lazy_fetch(&c2, "first"));
            entered.recv_timeout(Duration::from_secs(5)).unwrap();
            release.send(()).unwrap();
            for reply in [one.join().unwrap(), two.join().unwrap()] {
                assert!(
                    matches!(reply, Ok(Reply::Blob { body: Body::Inline(b), .. }) if b.0 == b"cloud contents")
                );
            }
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(e.with_local_bytes(|n| n), 14);
        drop((c1, c2));
        e.stop().unwrap();

        let e = Engine::start_lazy(lazy_cfg(&t), resumed(), source).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(sorted(e.snapshot()), files);
        let c = e.local().unwrap();
        assert!(
            matches!(lazy_fetch(&c, "first"), Ok(Reply::Blob { body: Body::Inline(b), .. }) if b.0 == b"cloud contents")
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!t.0.join("root/second").exists());
        drop(c);
        e.stop().unwrap();
    }

    // collects the chunks of a ranged read, checking they start where it asked
    struct Sink(u64, Arc<Mutex<Vec<u8>>>);

    impl crate::net::rpc::ChunkSink for Sink {
        fn chunk(&mut self, off: u64, data: &[u8], _: bool) -> io::Result<()> {
            let mut got = lock(&self.1);
            assert_eq!(off, self.0 + got.len() as u64);
            got.extend_from_slice(data);
            Ok(())
        }
    }

    // the bytes of one ranged read
    fn ranged(client: &LocalClient, path: &str, off: u64, len: u32) -> Result<Vec<u8>, RpcError> {
        let chunks = Arc::new(Mutex::new(Vec::new()));
        let reply = client.call_stream(
            Op::Fetch {
                path: rp(path),
                want: None,
                have: None,
                range: Some((off, len)),
            },
            Box::new(Sink(off, chunks.clone())),
        )?;
        let got = std::mem::take(&mut *lock(&chunks));
        assert!(
            matches!(reply, Reply::Blob { body: Body::Stream { len }, .. } if len == got.len() as u64),
            "{reply:?}"
        );
        Ok(got)
    }

    fn ranges_of(body: Vec<u8>, asked: &Arc<Mutex<Vec<(u64, u32)>>>) -> super::RangeSource {
        let asked = asked.clone();
        Arc::new(move |v, off, len| {
            assert_eq!(v, version_of(&body));
            lock(&asked).push((off, len));
            Ok(Some(
                body[off as usize..off as usize + len as usize].to_vec(),
            ))
        })
    }

    #[test]
    fn a_ranged_read_of_a_cold_file_is_answered_without_fetching_it_whole() {
        use std::sync::atomic::AtomicUsize;
        let t = tmp();
        let body: Vec<u8> = (0..1_000_000u32).map(|i| (i % 251) as u8).collect();
        let calls = Arc::new(AtomicUsize::new(0));
        let asked = Arc::new(Mutex::new(Vec::new()));
        let e = Engine::start_lazy(
            lazy_cfg(&t),
            Lazy::Seed(vec![lazy_file("big", &body)]),
            lazy_source(&[("big", &body)], &calls),
        )
        .unwrap();
        e.serve_ranges(ranges_of(body.clone(), &asked));
        let c = e.local().unwrap();
        assert_eq!(ranged(&c, "big", 0, 100).unwrap(), body[..100]);
        assert_eq!(
            ranged(&c, "big", 70_000, 100_000).unwrap(),
            body[70_000..170_000]
        );
        assert_eq!(ranged(&c, "big", 999_990, 100).unwrap(), body[999_990..]);
        assert!(ranged(&c, "big", 1_000_000, 100).unwrap().is_empty());
        assert!(matches!(
            ranged(&c, "big", 1_000_001, 1),
            Err(RpcError::Wire(WireErr::Invalid))
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(!t.0.join("root/big").exists());
        assert_eq!(
            *lock(&asked),
            vec![(0, 100), (70_000, 100_000), (999_990, 10)]
        );

        // past a quarter of the file the whole of it is fetched behind the reads
        assert_eq!(ranged(&c, "big", 0, 200_000).unwrap(), body[..200_000]);
        let at = t.0.join("root/big");
        wait_until("the file to be filled", || at.exists());
        wait_until("the fill to be indexed", || e.with_local_bytes(|n| n) > 0);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let before = lock(&asked).len();
        assert_eq!(ranged(&c, "big", 5, 10).unwrap(), body[5..15]);
        assert_eq!(lock(&asked).len(), before, "read from disk now");
        drop(c);
        e.stop().unwrap();
    }

    #[test]
    fn a_file_whose_ranges_cannot_be_served_is_fetched_whole() {
        use std::sync::atomic::AtomicUsize;
        let t = tmp();
        let body = vec![5u8; 300_000];
        let calls = Arc::new(AtomicUsize::new(0));
        let e = Engine::start_lazy(
            lazy_cfg(&t),
            Lazy::Seed(vec![lazy_file("whole", &body)]),
            lazy_source(&[("whole", &body)], &calls),
        )
        .unwrap();
        e.serve_ranges(Arc::new(|_, _, _| Ok(None)));
        let c = e.local().unwrap();
        assert_eq!(ranged(&c, "whole", 10, 100).unwrap(), body[10..110]);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(t.0.join("root/whole").exists());
        drop(c);
        e.stop().unwrap();
    }

    #[test]
    fn a_range_source_that_fails_or_answers_short_gives_an_error_and_no_bytes() {
        use std::sync::atomic::AtomicUsize;
        let t = tmp();
        let body = vec![5u8; 300_000];
        let calls = Arc::new(AtomicUsize::new(0));
        let e = Engine::start_lazy(
            lazy_cfg(&t),
            Lazy::Seed(vec![lazy_file("file", &body)]),
            lazy_source(&[("file", &body)], &calls),
        )
        .unwrap();
        e.serve_ranges(Arc::new(|_, off, _| match off {
            0 => Err(io::ErrorKind::NotFound.into()),
            _ => Ok(Some(vec![5])),
        }));
        let c = e.local().unwrap();
        for off in [0, 1] {
            assert!(matches!(
                ranged(&c, "file", off, 100),
                Err(RpcError::Wire(WireErr::Io))
            ));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        drop(c);
        e.stop().unwrap();
    }

    #[test]
    fn a_ranged_read_of_an_entry_that_changed_while_it_was_read_is_an_error() {
        use std::sync::atomic::AtomicUsize;
        let t = tmp();
        let body = vec![5u8; 300_000];
        let calls = Arc::new(AtomicUsize::new(0));
        let e = Engine::start_lazy(
            lazy_cfg(&t),
            Lazy::Seed(vec![lazy_file("file", &body)]),
            lazy_source(&[("file", &body)], &calls),
        )
        .unwrap();
        let (entered, started) = bounded(1);
        let (release, gate) = bounded::<()>(1);
        e.serve_ranges(Arc::new(move |_, _, len| {
            entered.send(()).map_err(io::Error::other)?;
            gate.recv_timeout(Duration::from_secs(10))
                .map_err(io::Error::other)?;
            Ok(Some(vec![5; len as usize]))
        }));
        let c = e.local().unwrap();
        let writer = e.local().unwrap();
        std::thread::scope(|s| {
            let read = s.spawn(|| ranged(&c, "file", 0, 100));
            started.recv_timeout(Duration::from_secs(10)).unwrap();
            assert!(matches!(
                writer.call(commit_op("file", Expect::Any, b"new", false)),
                Ok(Reply::Done { .. })
            ));
            release.send(()).unwrap();
            assert!(matches!(
                read.join().unwrap(),
                Err(RpcError::Wire(WireErr::Gone))
            ));
        });
        drop((c, writer));
        e.stop().unwrap();
    }

    #[test]
    fn lazy_reads_refuse_a_same_size_corrupt_blob() {
        use std::io::Write;
        let t = tmp();
        let source: ContentSource = Arc::new(|_, mut dest| {
            dest.write_all(b"fake")?;
            Ok(Box::new(|| panic!("corrupt bytes were installed")))
        });
        let files = vec![lazy_file("file", b"real")];
        let e = Engine::start_lazy(lazy_cfg(&t), Lazy::Seed(files.clone()), source).unwrap();
        let c = e.local().unwrap();
        assert!(matches!(
            lazy_fetch(&c, "file"),
            Err(RpcError::Wire(WireErr::Io))
        ));
        assert_eq!(e.snapshot(), files);
        assert_eq!(e.with_local_bytes(|n| n), 0);
        assert_eq!(std::fs::read_dir(t.0.join("root")).unwrap().count(), 0);
        drop(c);
        e.stop().unwrap();
    }

    #[test]
    fn a_lazy_batch_read_preserves_a_read_only_parent() {
        use std::io::Write;

        let t = tmp();
        let root = t.0.join("root");
        let dir = root.join("dir");
        std::fs::create_dir(&dir).unwrap();
        crate::sys::chmod(&dir, 0o555).unwrap();
        let (_, mut meta) = lazy_file("dir", b"");
        meta.kind = Kind::Dir;
        meta.hash = None;
        meta.perm = 0o555;
        let files = vec![(rp("dir"), meta), lazy_file("dir/file", b"data")];
        let source: ContentSource = Arc::new(|_, mut dest| {
            dest.write_all(b"data")?;
            Ok(Box::new(|| {}))
        });
        let e = Engine::start_lazy(lazy_cfg(&t), Lazy::Seed(files), source).unwrap();
        let c = e.local().unwrap();
        let reply = c.call(Op::FetchMany {
            items: vec![(
                rp("dir/file"),
                crate::proto::Want::Hash(version_of(b"data").hash),
            )],
        });
        assert!(
            matches!(reply, Ok(Reply::Blobs { items }) if items.len() == 1 && items[0].1.is_ok())
        );
        assert_eq!(std::fs::read(dir.join("file")).unwrap(), b"data");
        assert_eq!(crate::sys::mode_of(&dir) & 0o777, 0o555);
        drop(c);
        e.stop().unwrap();
        crate::sys::chmod(&dir, 0o755).unwrap();
    }

    #[test]
    fn lazy_open_lists_metadata_beneath_an_unreadable_directory() {
        let t = tmp();
        let private = t.0.join("root/private");
        std::fs::create_dir_all(private.join("sub")).unwrap();
        crate::sys::chmod(&private, 0o0).unwrap();
        let entries = [("private", 0), ("private/sub", 0o755)].map(|(path, perm)| {
            let (path, mut meta) = lazy_file(path, b"");
            meta.kind = Kind::Dir;
            meta.hash = None;
            meta.perm = perm;
            (path, meta)
        });
        let result = Engine::start_lazy(
            lazy_cfg(&t),
            Lazy::Seed(entries.to_vec()),
            Arc::new(|_, _| panic!("opening a project must not fetch a blob")),
        );
        crate::sys::chmod(&private, 0o755).unwrap();
        let e = result.unwrap();
        let snapshot = e.snapshot();
        assert_eq!(snapshot.len(), 2);
        for entry in entries {
            assert!(snapshot.contains(&entry));
        }
        e.stop().unwrap();
    }

    // a source serving the bytes each version names, counting the fetches it makes
    fn lazy_source(
        files: &[(&str, &[u8])],
        calls: &Arc<std::sync::atomic::AtomicUsize>,
    ) -> ContentSource {
        use std::io::Write;
        let by_hash: FxHashMap<[u8; 32], Vec<u8>> = files
            .iter()
            .map(|(_, b)| (version_of(b).hash, b.to_vec()))
            .collect();
        let calls = calls.clone();
        Arc::new(move |version, mut dest| {
            calls.fetch_add(1, Ordering::SeqCst);
            let b = by_hash
                .get(&version.hash)
                .ok_or_else(|| io::Error::other("unknown blob"))?;
            dest.write_all(b)?;
            Ok(Box::new(|| {}))
        })
    }

    #[test]
    fn a_lazy_tree_fetches_nothing_on_open_or_welcome_only_what_is_read() {
        use std::sync::atomic::AtomicUsize;
        let t = tmp();
        let blobs: [(&str, &[u8]); 3] = [
            ("a", b"first"),
            ("b", b"second"),
            (".gitignore", b"target/\n"),
        ];
        let calls = Arc::new(AtomicUsize::new(0));
        let files: Vec<_> = blobs.iter().map(|(p, b)| lazy_file(p, b)).collect();
        let e = Engine::start_lazy(lazy_cfg(&t), Lazy::Seed(files), lazy_source(&blobs, &calls))
            .unwrap();
        let g = e.local().unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "neither the open nor a welcome fetches anything"
        );
        assert_eq!(e.with_local_bytes(|n| n), 0);
        assert!(
            matches!(lazy_fetch(&g, "a"), Ok(Reply::Blob { body: Body::Inline(b), .. }) if b.0 == b"first")
        );
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "a read fetches only what it reads"
        );
        let root = t.0.join("root");
        assert!(root.join("a").exists() && !root.join("b").exists());
        drop(g);
        e.stop().unwrap();
    }

    #[test]
    fn a_batch_read_fills_its_cold_files_side_by_side() {
        use std::io::Write;
        let t = tmp();
        let n = 6;
        let names: Vec<String> = (0..n).map(|i| format!("f{i}")).collect();
        let bodies: Vec<Vec<u8>> = (0..n).map(|i| format!("body {i}").into_bytes()).collect();
        let files: Vec<_> = names
            .iter()
            .zip(&bodies)
            .map(|(p, b)| lazy_file(p, b))
            .collect();
        let by_hash: FxHashMap<[u8; 32], Vec<u8>> = bodies
            .iter()
            .map(|b| (version_of(b).hash, b.clone()))
            .collect();
        // every fetch waits until all of them are in flight together, so a serial fill would time out
        let active = Arc::new((Mutex::new(0usize), std::sync::Condvar::new()));
        let source: ContentSource = Arc::new({
            let active = active.clone();
            move |version, mut dest| {
                let (m, cv) = &*active;
                let mut k = lock(m);
                *k += 1;
                cv.notify_all();
                let (k, timeout) = cv
                    .wait_timeout_while(k, Duration::from_secs(5), |k| *k < n)
                    .unwrap_or_else(|e| e.into_inner());
                drop(k);
                if timeout.timed_out() {
                    return Err(io::Error::other("fetched one at a time"));
                }
                dest.write_all(&by_hash[&version.hash])?;
                Ok(Box::new(|| {}))
            }
        });
        let e = Engine::start_lazy(lazy_cfg(&t), Lazy::Seed(files), source).unwrap();
        let c = e.local().unwrap();
        let reply = c.call(Op::FetchMany {
            items: names
                .iter()
                .zip(&bodies)
                .map(|(p, b)| (rp(p), crate::proto::Want::Hash(version_of(b).hash)))
                .collect(),
        });
        let Ok(Reply::Blobs { items }) = reply else {
            panic!("{reply:?}")
        };
        assert_eq!(items.len(), n);
        for ((_, r), b) in items.iter().zip(&bodies) {
            assert!(matches!(r, Ok((_, got)) if got.0 == *b), "{r:?}");
        }
        drop(c);
        e.stop().unwrap();
    }

    // api death mid-download or after a fill was renamed in: no read yields other bytes, reconcile uploads nothing
    #[test]
    fn a_fill_cut_off_by_a_restart_never_yields_other_bytes_or_a_change_to_upload() {
        use std::io::Write;
        use std::sync::atomic::AtomicUsize;
        let t = tmp();
        let blobs: [(&str, &[u8]); 2] = [
            ("file", b"the bytes the manifest names"),
            ("other", b"other bytes"),
        ];
        let files: Vec<_> = blobs.iter().map(|(p, b)| lazy_file(p, b)).collect();
        let cut = version_of(blobs[0].1).hash;
        let first: ContentSource = Arc::new(move |version, mut dest| {
            if version.hash == cut {
                dest.write_all(&blobs[0].1[..9])?;
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionReset,
                    "connection reset",
                ));
            }
            dest.write_all(blobs[1].1)?;
            Ok(Box::new(|| {}))
        });
        let index = t.0.join("state").join(INDEX_FILE);
        let e = Engine::start_lazy(lazy_cfg(&t), Lazy::Seed(files.clone()), first).unwrap();
        let stale = std::fs::read(&index).unwrap();
        let c = e.local().unwrap();
        assert!(matches!(
            lazy_fetch(&c, "file"),
            Err(RpcError::Wire(WireErr::Io))
        ));
        assert!(
            matches!(lazy_fetch(&c, "other"), Ok(Reply::Blob { body: Body::Inline(b), .. }) if b.0 == blobs[1].1)
        );
        let root = t.0.join("root");
        assert!(!root.join("file").exists());
        let names: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .map(|d| d.unwrap().file_name())
            .collect();
        assert_eq!(names, ["other"], "a cut-off fill leaves nothing behind");
        drop(c);
        e.stop().unwrap();

        // the crash: the index from before the fill landed, no clean marker, and a torn temp file of a fill
        std::fs::write(&index, &stale).unwrap();
        let _ = std::fs::remove_file(t.0.join("state").join(format!("{INDEX_FILE}.clean")));
        let torn = root.join(format!("{}00torn", crate::proto::path::TMP_PREFIX));
        std::fs::write(&torn, &blobs[0].1[..9]).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let e = Engine::start_lazy(lazy_cfg(&t), resumed(), lazy_source(&blobs, &calls)).unwrap();
        assert!(e.recovered());
        let key = |m: &Meta| (m.kind, m.size, m.hash, m.perm, m.mtime_ns);
        let mut seen: Vec<_> = e
            .snapshot_for_reconcile()
            .unwrap()
            .iter()
            .map(|(p, m)| (p.clone(), key(m)))
            .collect();
        seen.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
        let want: Vec<_> = files.iter().map(|(p, m)| (p.clone(), key(m))).collect();
        assert_eq!(seen, want, "the reconcile sees the manifest unchanged");
        let c = e.local().unwrap();
        for (path, bytes) in blobs {
            assert!(
                matches!(lazy_fetch(&c, path), Ok(Reply::Blob { body: Body::Inline(b), .. }) if b.0 == bytes)
            );
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "only the cut-off file is fetched again"
        );
        wait_until("the torn temp file to be swept", || !torn.exists());
        drop(c);
        e.stop().unwrap();
    }

    #[test]
    fn a_delta_can_commit_against_an_unmaterialised_base() {
        use std::{io::Write, sync::atomic::AtomicUsize};
        let t = tmp();
        let calls = Arc::new(AtomicUsize::new(0));
        let source: ContentSource = Arc::new({
            let calls = calls.clone();
            move |_, mut dest| {
                calls.fetch_add(1, Ordering::SeqCst);
                dest.write_all(b"abcdef")?;
                Ok(Box::new(|| {}))
            }
        });
        let e = Engine::start_lazy(
            lazy_cfg(&t),
            Lazy::Seed(vec![lazy_file("file", b"abcdef")]),
            source,
        )
        .unwrap();
        let c = e.local().unwrap();
        let r = c.call(Op::Commit {
            path: rp("file"),
            base: Expect::Is(version_of(b"abcdef")),
            new: version_of(b"bcd"),
            perm: None,
            body: Body::Delta {
                ops: vec![crate::proto::DeltaOp::Copy { off: 1, len: 3 }],
                data_len: 0,
            },
            sync: false,
            mtime_ns: None,
        });
        assert!(matches!(r, Ok(Reply::Done { .. })), "{r:?}");
        assert_eq!(std::fs::read(t.0.join("root/file")).unwrap(), b"bcd");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        drop(c);
        e.stop().unwrap();
    }

    fn commit_op(path: &str, base: Expect, body: &[u8], stream: bool) -> Op {
        Op::Commit {
            path: rp(path),
            base,
            new: version_of(body),
            perm: Some(0o644),
            body: if stream {
                Body::Stream {
                    len: body.len() as u64,
                }
            } else {
                Body::Inline(crate::proto::Bytes(body.to_vec()))
            },
            sync: false,
            mtime_ns: None,
        }
    }

    fn is_read_only(r: Result<Reply, RpcError>) -> bool {
        matches!(r, Err(RpcError::Wire(WireErr::ReadOnly)))
    }

    fn attach_as(e: &Engine, name: &str, read_only: bool) -> LocalClient {
        LocalClient::connect(
            e,
            Attach {
                name: Name::new(name).unwrap(),
                read_only,
            },
        )
        .unwrap()
    }

    #[test]
    fn a_viewer_is_refused_every_mutation_and_may_still_fetch() {
        let (_t, e) = started(|root| std::fs::write(root.join("hello"), b"hello").unwrap());
        let viewer = attach_as(&e, "viewer", true);
        let refused = [
            commit_op("new", Expect::Absent, b"x", false),
            commit_op("big", Expect::Absent, &vec![7u8; INLINE_MAX + 1], true),
            Op::Mk {
                path: rp("d"),
                what: Mk::Dir { perm: 0o755 },
            },
            Op::Remove {
                path: rp("hello"),
                expect: Expect::Any,
            },
            Op::Rename {
                from: rp("hello"),
                to: rp("moved"),
                from_expect: Expect::Any,
                to_expect: Expect::Absent,
                body: None,
            },
            Op::SetAttr {
                path: rp("hello"),
                expect: Expect::Any,
                perm: Some(0o600),
                mtime_ns: None,
            },
        ];
        for op in refused {
            assert!(is_read_only(viewer.call(op.clone())), "{op:?}");
        }
        match viewer.call(Op::Fetch {
            path: rp("hello"),
            want: None,
            have: None,
            range: None,
        }) {
            Ok(Reply::Blob {
                body: Body::Inline(b),
                ..
            }) => assert_eq!(b.0, b"hello"),
            other => panic!("expected the file, got {other:?}"),
        }
        let root = e.core().root_path.clone();
        assert!(root.join("hello").exists());
        assert!(!root.join("new").exists() && !root.join("d").exists());
        let info = e.guests();
        assert_eq!(info.len(), 1);
        assert!(info[0].read_only);
        drop(viewer);
        e.stop().unwrap();
    }

    #[test]
    fn set_read_only_refuses_editors_until_it_is_lifted() {
        let (_t, e) = started(|_| {});
        let editor = attach_as(&e, "editor", false);
        let path = rp("a");
        assert!(
            editor
                .commit(&path, Expect::Absent, &mut &b"one"[..], 3, None, None)
                .is_ok()
        );
        e.set_read_only(true);
        assert_eq!(
            editor.commit(&rp("b"), Expect::Absent, &mut &b"two"[..], 3, None, None),
            Err(LocalErr::Wire(WireErr::ReadOnly))
        );
        e.set_read_only(false);
        assert!(
            editor
                .commit(&rp("b"), Expect::Absent, &mut &b"two"[..], 3, None, None)
                .is_ok()
        );
        drop(editor);
        e.stop().unwrap();
    }

    fn gated(t: &Tmp, admit: AdmitWrite) -> Engine {
        Engine::start(EngineCfg {
            admit_write: Some(admit),
            ..cfg(t, None)
        })
        .unwrap()
    }

    #[test]
    fn the_admission_hook_refuses_and_admits_commits_before_anything_is_written() {
        let t = tmp();
        let seen: Arc<Mutex<Vec<(String, u64)>>> = Arc::default();
        let allow = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (log, gate) = (seen.clone(), allow.clone());
        let e = gated(
            &t,
            Arc::new(move |p: &RelPath, ask: Ask| {
                lock(&log).push((p.as_str().to_owned(), ask.size));
                if gate.load(Ordering::Acquire) {
                    Ok(Box::new(()))
                } else {
                    Err(WireErr::TooLarge)
                }
            }),
        );
        let c = attach_as(&e, "editor", false);
        let root = e.core().root_path.clone();
        let small = commit_op("a", Expect::Absent, b"abc", false);
        assert!(matches!(
            c.call(small.clone()),
            Err(RpcError::Wire(WireErr::TooLarge))
        ));
        let big = vec![7u8; INLINE_MAX + 1];
        let streamed = commit_op("b", Expect::Absent, &big, true);
        assert!(matches!(
            c.call(streamed),
            Err(RpcError::Wire(WireErr::TooLarge))
        ));
        assert!(!root.join("a").exists() && !root.join("b").exists());
        assert_eq!(
            *lock(&seen),
            vec![("a".to_owned(), 3), ("b".to_owned(), big.len() as u64)]
        );

        allow.store(true, Ordering::Release);
        assert!(c.call(small).is_ok());
        assert!(
            c.commit(
                &rp("b"),
                Expect::Absent,
                &mut &big[..],
                big.len() as u64,
                None,
                None
            )
            .is_ok()
        );
        assert_eq!(std::fs::read(root.join("a")).unwrap(), b"abc");
        assert_eq!(std::fs::read(root.join("b")).unwrap(), big);
        drop(c);
        e.stop().unwrap();
    }

    #[test]
    fn the_admission_hook_is_skipped_for_writes_that_do_not_grow_a_file() {
        let t = tmp();
        std::fs::write(t.0.join("root").join("f"), b"hello").unwrap();
        let calls = Arc::new(AtomicU64::new(0));
        let n = calls.clone();
        let e = gated(
            &t,
            Arc::new(move |_: &RelPath, _: Ask| {
                n.fetch_add(1, Ordering::SeqCst);
                Err(WireErr::TooLarge)
            }),
        );
        let c = attach_as(&e, "editor", false);
        assert!(c.call(commit_op("f", Expect::Any, b"hi", false)).is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(matches!(
            c.call(commit_op("f", Expect::Any, b"much longer now", false)),
            Err(RpcError::Wire(WireErr::TooLarge))
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        drop(c);
        e.stop().unwrap();
    }

    #[test]
    fn without_a_hook_commits_are_unchecked() {
        let (_t, e) = started(|_| {});
        let c = attach_as(&e, "editor", false);
        assert!(
            c.call(commit_op("a", Expect::Absent, b"abc", false))
                .is_ok()
        );
        drop(c);
        e.stop().unwrap();
    }

    type Batch = (Seq, Vec<Change>, Option<GuestId>);

    struct Rec(Mutex<Vec<Batch>>);
    impl Tap for Rec {
        fn batch(&self, seq: Seq, changes: &[Change], origin: Option<GuestId>) {
            lock(&self.0).push((seq, changes.to_vec(), origin));
        }
    }

    fn paths_of(batch: &[Change]) -> Vec<String> {
        batch
            .iter()
            .filter_map(|c| match c {
                Change::Upsert { path, .. } => Some(path.as_str().to_owned()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_tap_sees_every_batch_in_seq_order_with_its_origin() {
        let t = tmp();
        let rec = Arc::new(Rec(Mutex::new(Vec::new())));
        let e = Engine::start(cfg(&t, Some(rec.clone() as Arc<dyn Tap>))).unwrap();
        let a = attach_as(&e, "a", false);
        let b = attach_as(&e, "b", false);
        for i in 0..3 {
            a.commit(
                &rp(&format!("a{i}")),
                Expect::Absent,
                &mut &b"x"[..],
                1,
                None,
                None,
            )
            .unwrap();
            b.commit(
                &rp(&format!("b{i}")),
                Expect::Absent,
                &mut &b"y"[..],
                1,
                None,
                None,
            )
            .unwrap();
        }
        std::fs::write(t.0.join("root/ext"), b"external").unwrap();
        e.core().request_rescan(&rp("ext"));
        wait_until("the external change", || {
            lock(&rec.0)
                .iter()
                .any(|(_, ch, _)| paths_of(ch).contains(&"ext".to_owned()))
        });
        let got = lock(&rec.0).clone();
        assert!(
            got.windows(2).all(|w| w[0].0 < w[1].0),
            "out of order: {got:?}"
        );
        let origin_of = |name: &str| {
            got.iter()
                .find(|(_, ch, _)| paths_of(ch).contains(&name.to_owned()))
                .map(|(_, _, o)| *o)
        };
        assert_eq!(origin_of("a1"), Some(Some(a.id())));
        assert_eq!(origin_of("b2"), Some(Some(b.id())));
        assert_eq!(origin_of("ext"), Some(None));
        drop((a, b));
        e.stop().unwrap();
    }

    type Dropped = Arc<Mutex<Vec<(String, usize)>>>;

    // records, when the engine lets go of it, how many batches the tap had seen with its path
    struct Token {
        path: String,
        rec: Arc<Rec>,
        dropped: Dropped,
    }

    impl Drop for Token {
        fn drop(&mut self) {
            let published = lock(&self.rec.0)
                .iter()
                .filter(|(_, ch, _)| paths_of(ch).contains(&self.path))
                .count();
            lock(&self.dropped).push((self.path.clone(), published));
        }
    }

    impl Grant for Token {}

    #[test]
    fn an_admission_is_kept_until_its_write_is_published_or_has_failed() {
        let t = tmp();
        let rec = Arc::new(Rec(Mutex::new(Vec::new())));
        let dropped: Dropped = Arc::default();
        let (r, d) = (rec.clone(), dropped.clone());
        let admit: AdmitWrite = Arc::new(
            move |p: &RelPath, _: Ask| -> Result<Box<dyn Grant>, WireErr> {
                Ok(Box::new(Token {
                    path: p.as_str().to_owned(),
                    rec: r.clone(),
                    dropped: d.clone(),
                }))
            },
        );
        let e = Engine::start(EngineCfg {
            admit_write: Some(admit),
            ..cfg(&t, Some(rec.clone() as Arc<dyn Tap>))
        })
        .unwrap();
        let c = attach_as(&e, "editor", false);
        assert!(
            c.call(commit_op("a", Expect::Absent, b"abc", false))
                .is_ok()
        );
        let big = vec![7u8; INLINE_MAX + 1];
        assert!(
            c.commit(
                &rp("b"),
                Expect::Absent,
                &mut &big[..],
                big.len() as u64,
                None,
                None
            )
            .is_ok()
        );
        // admitted, then refused by the committer: a exists
        assert!(matches!(
            c.call(commit_op("a", Expect::Absent, b"longer", false)),
            Ok(Reply::Conflict { .. })
        ));
        wait_until("every admission to be let go", || lock(&dropped).len() == 3);
        assert_eq!(
            *lock(&dropped),
            vec![
                ("a".to_owned(), 1),
                ("b".to_owned(), 1),
                ("a".to_owned(), 1)
            ]
        );
        drop(c);
        e.stop().unwrap();
    }

    #[test]
    fn the_snapshot_lists_the_indexed_tree_with_directories() {
        let (_t, e) = started(|root| {
            std::fs::create_dir_all(root.join("d/e")).unwrap();
            std::fs::write(root.join("a"), b"A").unwrap();
            std::fs::write(root.join("d/b"), b"BB").unwrap();
        });
        let mut got = e.snapshot();
        got.sort_by(|x, y| x.0.cmp(&y.0));
        let names: Vec<&str> = got.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(names, ["a", "d", "d/b", "d/e"]);
        let kinds: Vec<Kind> = got.iter().map(|(_, m)| m.kind).collect();
        assert_eq!(kinds, [Kind::File, Kind::Dir, Kind::File, Kind::Dir]);
        {
            let tree = e.core().tree();
            assert_eq!(got.len(), tree.len());
            for (p, m) in &got {
                let live = &tree.get(p).unwrap().meta;
                // hashing runs in the background, so the tree may have gained a hash since the snapshot
                let snap = Meta {
                    hash: m.hash.or(live.hash),
                    ..m.clone()
                };
                assert_eq!(live, &snap);
            }
        }
        e.stop().unwrap();
    }

    #[test]
    fn an_engine_without_a_watcher_leaves_a_clean_index_and_resumes_it() {
        let t = tmp();
        std::fs::write(t.0.join("root/f"), b"data").unwrap();
        let e = Engine::start(cfg(&t, None)).unwrap();
        let index = e.core().tree().index_id();
        e.stop().unwrap();
        assert!(t.0.join("state").join(INDEX_FILE).exists());
        assert!(
            t.0.join("state")
                .join(format!("{INDEX_FILE}.clean"))
                .exists()
        );
        let e = Engine::start(cfg(&t, None)).unwrap();
        assert_eq!(e.core().tree().index_id(), index);
        assert!(e.snapshot().iter().any(|(p, _)| p.as_str() == "f"));
        e.stop().unwrap();
    }

    #[test]
    fn dropping_a_key_ends_its_sessions_and_idle_since_follows_the_guests() {
        let (_t, e) = started(|_| {});
        assert!(e.idle_since().is_some());
        let c = attach_as(&e, "c", false);
        assert!(e.idle_since().is_none());
        assert_eq!(e.drop_key(&PeerKey([9; 32])), 0);
        assert_eq!(e.drop_key(&c.key()), 1);
        wait_until("the revoked session to end", || {
            matches!(
                c.commit(&rp("x"), Expect::Absent, &mut &b"1"[..], 1, None, None),
                Err(LocalErr::Closed)
            )
        });
        drop(c);
        wait_until("the engine to go idle", || e.idle_since().is_some());
        e.stop().unwrap();
    }

    #[test]
    fn no_more_than_the_guest_limit_attach_at_once() {
        let (_t, e) = started(|_| {});
        let held: Vec<LocalClient> = (0..GUESTS_MAX)
            .map(|i| attach_as(&e, &format!("g{i}"), false))
            .collect();
        assert!(e.full());
        let extra = LocalClient::connect(
            &e,
            Attach {
                name: Name::new("extra").unwrap(),
                read_only: false,
            },
        );
        assert!(extra.is_err());
        drop(held);
        e.stop().unwrap();
    }

    fn claim_started() -> (Tmp, Engine) {
        let t = tmp();
        std::fs::create_dir_all(t.0.join("root/.git")).unwrap();
        std::fs::write(t.0.join("root/.git/HEAD"), b"ref: refs/heads/main\n").unwrap();
        std::fs::write(t.0.join("root/plain"), b"plain").unwrap();
        let e = Engine::start(claim_cfg(&t)).unwrap();
        (t, e)
    }

    fn put_git(c: &LocalClient, path: &str) -> Result<Meta, LocalErr> {
        c.commit(&rp(path), Expect::Absent, &mut &b"x"[..], 1, None, None)
    }

    fn claimed<T: std::fmt::Debug>(r: Result<T, LocalErr>) -> bool {
        matches!(r, Err(LocalErr::Wire(WireErr::GitClaimed)))
    }

    fn claimed_rpc(r: Result<Reply, RpcError>) -> bool {
        matches!(r, Err(RpcError::Wire(WireErr::GitClaimed)))
    }

    fn holders(e: &Engine) -> Vec<String> {
        e.guests()
            .into_iter()
            .filter(|g| g.git_claim)
            .map(|g| g.name.as_str().to_owned())
            .collect()
    }

    #[test]
    fn the_first_editor_to_change_git_holds_the_claim_and_a_second_is_refused() {
        let (t, e) = claim_started();
        let a = attach_as(&e, "alice", false);
        let b = attach_as(&e, "bob", false);
        assert!(holders(&e).is_empty());
        assert!(e.git_claim_holder().is_none());

        put_git(&a, ".git/one").unwrap();
        assert_eq!(e.git_claim_holder(), Some(a.id()));
        assert_eq!(holders(&e), ["alice"]);
        assert!(t.0.join("root/.git/one").exists());

        assert!(claimed(put_git(&b, ".git/two")));
        assert!(claimed(b.mkdir(&rp(".git/refs"), 0o755)));
        assert!(claimed(b.remove(&rp(".git/one"), Expect::Any)));
        assert!(claimed_rpc(b.call(Op::SetAttr {
            path: rp(".git/one"),
            expect: Expect::Any,
            perm: Some(0o600),
            mtime_ns: None,
        })));
        assert!(claimed_rpc(b.call(Op::Rename {
            from: rp("plain"),
            to: rp(".git/plain"),
            from_expect: Expect::Any,
            to_expect: Expect::Absent,
            body: None,
        })));
        assert!(claimed_rpc(b.call(Op::Rename {
            from: rp(".git/one"),
            to: rp(".git/moved"),
            from_expect: Expect::Any,
            to_expect: Expect::Absent,
            body: None,
        })));
        for gone in [".git/two", ".git/refs", ".git/plain", ".git/moved"] {
            assert!(!t.0.join("root").join(gone).exists(), "{gone}");
        }
        assert!(t.0.join("root/plain").exists() && t.0.join("root/.git/one").exists());
        assert_eq!(holders(&e), ["alice"]);

        put_git(&b, "outside").unwrap();
        assert!(matches!(
            b.call(Op::Fetch {
                path: rp(".git/HEAD"),
                want: None,
                have: None,
                range: None,
            }),
            Ok(Reply::Blob { .. })
        ));

        a.mkdir(&rp(".git/refs"), 0o755).unwrap();
        put_git(&a, ".git/refs/head").unwrap();
        assert!(matches!(
            a.call(Op::Rename {
                from: rp(".git/refs/head"),
                to: rp(".git/refs/main"),
                from_expect: Expect::Any,
                to_expect: Expect::Absent,
                body: None,
            }),
            Ok(Reply::Done { .. })
        ));
        a.remove(&rp(".git/one"), Expect::Any).unwrap();
        assert!(t.0.join("root/.git/refs/main").exists());
        assert!(!t.0.join("root/.git/one").exists());
        drop((a, b));
        e.stop().unwrap();
    }

    #[test]
    fn with_the_claim_on_git_entries_are_writable_in_the_index_and_keep_their_git_domain() {
        use crate::index::tree::Domain;
        let (_t, e) = claim_started();
        let a = attach_as(&e, "alice", false);
        put_git(&a, ".git/new").unwrap();
        let snap = e.snapshot();
        for p in [".git", ".git/HEAD", ".git/new"] {
            let m = &snap.iter().find(|(q, _)| q.as_str() == p).unwrap().1;
            assert!(!m.git_ro, "{p}");
        }
        let tree = e.core().tree();
        for p in [".git", ".git/HEAD", ".git/new"] {
            assert_eq!(tree.get(&rp(p)).unwrap().domain, Domain::GitRo, "{p}");
        }
        assert_eq!(tree.get(&rp("plain")).unwrap().domain, Domain::Synced);
        drop(tree);
        drop(a);
        e.stop().unwrap();
    }

    #[test]
    fn a_viewer_never_gets_the_git_claim() {
        let (t, e) = claim_started();
        let v = attach_as(&e, "viewer", true);
        assert_eq!(
            put_git(&v, ".git/v"),
            Err(LocalErr::Wire(WireErr::ReadOnly))
        );
        assert!(e.git_claim_holder().is_none());
        assert!(holders(&e).is_empty());
        let a = attach_as(&e, "alice", false);
        put_git(&a, ".git/a").unwrap();
        assert_eq!(
            put_git(&v, ".git/v"),
            Err(LocalErr::Wire(WireErr::ReadOnly))
        );
        assert_eq!(holders(&e), ["alice"]);
        assert!(!t.0.join("root/.git/v").exists());
        drop((v, a));
        e.stop().unwrap();
    }

    #[test]
    fn the_claim_frees_when_its_holder_disconnects() {
        let (_t, e) = claim_started();
        let a = attach_as(&e, "alice", false);
        let b = attach_as(&e, "bob", false);
        put_git(&a, ".git/a").unwrap();
        assert!(claimed(put_git(&b, ".git/b")));
        drop(a);
        wait_until("the holder's session to end", || {
            e.git_claim_holder().is_none()
        });
        put_git(&b, ".git/b").unwrap();
        assert_eq!(holders(&e), ["bob"]);
        drop(b);
        wait_until("the claim to free again", || e.git_claim_holder().is_none());
        e.stop().unwrap();
    }

    #[test]
    fn an_explicit_release_frees_the_claim_only_for_its_holder() {
        let (_t, e) = claim_started();
        let a = attach_as(&e, "alice", false);
        let b = attach_as(&e, "bob", false);
        assert!(!e.release_git_claim(a.id()));
        put_git(&a, ".git/a").unwrap();
        assert!(!e.release_git_claim(b.id()));
        assert!(claimed(put_git(&b, ".git/b")));
        assert!(e.release_git_claim(a.id()));
        assert!(!e.release_git_claim(a.id()));
        assert!(holders(&e).is_empty());
        put_git(&b, ".git/b").unwrap();
        assert_eq!(holders(&e), ["bob"]);
        assert!(claimed(put_git(&a, ".git/a2")));
        drop((a, b));
        e.stop().unwrap();
    }

    #[test]
    fn the_claim_lapses_after_the_idle_limit_and_changes_keep_it_alive() {
        let (_t, e) = claim_started();
        e.set_git_claim_idle(std::time::Duration::from_millis(600));
        let a = attach_as(&e, "alice", false);
        let b = attach_as(&e, "bob", false);
        put_git(&a, ".git/k0").unwrap();
        for i in 1..6 {
            std::thread::sleep(std::time::Duration::from_millis(100));
            put_git(&a, &format!(".git/k{i}")).unwrap();
            assert!(claimed(put_git(&b, ".git/b")), "round {i}");
        }
        assert_eq!(holders(&e), ["alice"]);
        wait_until("the idle claim to lapse", || e.git_claim_holder().is_none());
        assert!(holders(&e).is_empty());
        put_git(&b, ".git/b").unwrap();
        assert_eq!(holders(&e), ["bob"]);
        assert!(claimed(put_git(&a, ".git/late")));
        drop((a, b));
        e.stop().unwrap();
    }

    fn put(c: &LocalClient, path: &str, body: &[u8]) -> Result<Meta, LocalErr> {
        c.commit(
            &rp(path),
            Expect::Absent,
            &mut &body[..],
            body.len() as u64,
            None,
            None,
        )
    }

    fn denied<T: std::fmt::Debug>(r: Result<T, LocalErr>) -> bool {
        matches!(r, Err(LocalErr::Wire(WireErr::Denied)))
    }

    fn rename_op(from: &str, to: &str) -> Op {
        Op::Rename {
            from: rp(from),
            to: rp(to),
            from_expect: Expect::Any,
            to_expect: Expect::Any,
            body: None,
        }
    }

    #[test]
    fn the_claim_never_lets_a_guest_plant_hooks_or_command_running_config() {
        let (t, e) = claim_started();
        let a = attach_as(&e, "alice", false);
        let root = t.0.join("root");

        assert!(denied(put(
            &a,
            ".git/hooks/pre-commit",
            b"#!/bin/sh\ntouch /tmp/x\n"
        )));
        assert!(denied(a.mkdir(&rp(".git/hooks"), 0o755)));
        assert!(denied(put(&a, ".git/modules/m/hooks/post-checkout", b"x")));
        assert!(!root.join(".git/hooks").exists());

        assert!(denied(put(
            &a,
            ".git/config",
            b"[core]\n\tfsmonitor = touch /tmp/x\n"
        )));
        assert!(denied(put(&a, ".git/config", b"[alias]\n\tco = !sh\n")));
        assert!(denied(put(
            &a,
            ".git/config.lock",
            b"[core]\n\thooksPath = /tmp\n"
        )));
        assert!(!root.join(".git/config").exists());
        let good =
            b"[core]\n\tbare = false\n[remote \"origin\"]\n\turl = https://example.com/r.git\n";
        put(&a, ".git/config.lock", good).unwrap();
        assert!(matches!(
            a.call(rename_op(".git/config.lock", ".git/config")),
            Ok(Reply::Done { .. })
        ));
        assert_eq!(std::fs::read(root.join(".git/config")).unwrap(), good);

        // an unchecked file inside .git cannot be renamed over the config either
        put(&a, ".git/stash-msg", b"[core]\n\tpager = sh\n").unwrap();
        assert!(matches!(
            a.call(rename_op(".git/stash-msg", ".git/config")),
            Err(RpcError::Wire(WireErr::Denied))
        ));
        assert_eq!(std::fs::read(root.join(".git/config")).unwrap(), good);

        // nothing written outside .git, where it was never checked, moves in
        for d in [
            "evil",
            ".git/info",
            ".git/modules",
            "sub",
            ".git/worktrees",
            ".git/worktrees/w",
        ] {
            a.mkdir(&rp(d), 0o755).unwrap();
        }
        put(&a, "evil/config", b"[core]\n\tfsmonitor = x\n").unwrap();
        assert!(matches!(
            a.call(rename_op("evil", ".git/modules/evil")),
            Err(RpcError::Wire(WireErr::Denied))
        ));
        assert!(matches!(
            a.call(rename_op("evil/config", ".git/info/x")),
            Err(RpcError::Wire(WireErr::Denied))
        ));
        assert!(denied(a.symlink(
            &rp(".git/modules/x"),
            &LinkTarget::new("../../evil").unwrap()
        )));

        // a gitlink or commondir may only point into a .git tree
        assert!(denied(put(&a, "sub/.git", b"gitdir: ../evil\n")));
        put(&a, "sub/.git", b"gitdir: ../.git/modules/sub\n").unwrap();
        assert!(denied(put(
            &a,
            ".git/worktrees/w/commondir",
            b"../../../evil\n"
        )));
        put(&a, ".git/worktrees/w/commondir", b"../..\n").unwrap();

        put(&a, ".git/HEAD.lock", b"ref: refs/heads/x\n").unwrap();
        drop(a);
        e.stop().unwrap();
    }

    #[test]
    fn without_the_claim_git_stays_read_only_for_every_guest() {
        let t = tmp();
        std::fs::create_dir_all(t.0.join("root/.git")).unwrap();
        std::fs::write(t.0.join("root/.git/HEAD"), b"ref\n").unwrap();
        let e = Engine::start(cfg(&t, None)).unwrap();
        let a = attach_as(&e, "alice", false);
        let read_only = |r: Result<Meta, LocalErr>| r == Err(LocalErr::Wire(WireErr::ReadOnly));
        assert!(read_only(put_git(&a, ".git/x")));
        assert!(read_only(a.mkdir(&rp(".git/d"), 0o755)));
        assert!(read_only(a.remove(&rp(".git/HEAD"), Expect::Any)));
        assert!(!t.0.join("root/.git/x").exists() && t.0.join("root/.git/HEAD").exists());
        assert!(e.git_claim_holder().is_none());
        assert!(e.guests().iter().all(|g| !g.git_claim));
        let snap = e.snapshot();
        assert!(
            snap.iter()
                .filter(|(p, _)| p.as_str() == ".git" || p.as_str().starts_with(".git/"))
                .all(|(_, m)| m.git_ro)
        );
        put_git(&a, "ok").unwrap();
        drop(a);
        e.stop().unwrap();
    }

    fn lazy_dir(path: &str) -> (RelPath, Meta) {
        let (path, mut meta) = lazy_file(path, b"");
        meta.kind = Kind::Dir;
        meta.hash = None;
        meta.perm = 0o755;
        (path, meta)
    }

    fn sorted(mut entries: Vec<(RelPath, Meta)>) -> Vec<(RelPath, Meta)> {
        entries.sort_by(|(a, _), (b, _)| a.as_str().cmp(b.as_str()));
        entries
    }

    // a reopen whose saved index must load
    fn resumed() -> Lazy {
        Lazy::Resume(Box::new(|| {
            Err(io::Error::other("the saved index was expected to load"))
        }))
    }

    fn lazy_link(path: &str, target: &str) -> (RelPath, Meta) {
        let (path, mut meta) = lazy_file(path, b"");
        meta.kind = Kind::Symlink;
        meta.hash = None;
        meta.perm = 0o777;
        meta.size = target.len() as u64;
        meta.link = Some(LinkTarget::new(target).unwrap());
        (path, meta)
    }

    fn paths(entries: Vec<(RelPath, Meta)>) -> Vec<String> {
        sorted(entries)
            .into_iter()
            .map(|(p, _)| p.as_str().to_owned())
            .collect()
    }

    fn unreadable(index: &Path, how: &str) {
        let mut raw = std::fs::read(index).unwrap();
        match how {
            // a format bump
            "format" => raw[8] = raw[8].wrapping_add(1),
            _ => {
                let n = raw.len();
                raw[n - 1] ^= 0xff;
            }
        }
        std::fs::write(index, &raw).unwrap();
    }

    #[test]
    fn a_file_whose_content_is_gone_can_be_saved_over_removed_and_renamed_onto() {
        let t = tmp();
        let old = |name: &str| format!("the old {name}").into_bytes();
        let names = ["edited", "same", "removed", "onto", "later"];
        let files: Vec<_> = names.iter().map(|n| lazy_file(n, &old(n))).collect();
        let later = version_of(&old("later"));
        let source: ContentSource = Arc::new(move |v, _| {
            Err(if v == later {
                io::Error::other("not now")
            } else {
                io::ErrorKind::NotFound.into()
            })
        });
        let e = Engine::start_lazy(lazy_cfg(&t), Lazy::Seed(files), source.clone()).unwrap();
        let c = e.local().unwrap();
        let is = |name: &str| Expect::Is(version_of(&old(name)));
        let done = |r| matches!(r, Ok(Reply::Done { .. }));
        let conflicts = |r| {
            matches!(
                r,
                Ok(Reply::Conflict {
                    current: Some(_),
                    ..
                })
            )
        };
        let holds = |c: &LocalClient, path: &str, want: &[u8]| matches!(lazy_fetch(c, path), Ok(Reply::Blob { body: Body::Inline(b), .. }) if b.0 == want);
        assert!(matches!(
            lazy_fetch(&c, "edited"),
            Err(RpcError::Wire(WireErr::Io))
        ));

        // it still counts as the file it was
        assert!(conflicts(c.call(commit_op(
            "edited",
            Expect::Absent,
            b"new",
            false
        ))));
        assert!(conflicts(c.call(commit_op(
            "edited",
            is("same"),
            b"new",
            false
        ))));
        assert!(done(c.call(commit_op(
            "edited",
            is("edited"),
            b"new",
            false
        ))));
        assert!(done(c.call(commit_op(
            "same",
            Expect::Absent,
            &old("same"),
            false
        ))));
        let remove = |name: &str, expect| Op::Remove {
            path: rp(name),
            expect,
        };
        assert!(conflicts(c.call(remove("removed", is("same")))));
        assert!(done(c.call(remove("removed", is("removed")))));
        assert!(done(c.call(commit_op(
            "tmp",
            Expect::Absent,
            b"swapped in",
            false
        ))));
        let onto = |to_expect| Op::Rename {
            from: rp("tmp"),
            to: rp("onto"),
            from_expect: Expect::Any,
            to_expect,
            body: None,
        };
        assert!(conflicts(c.call(onto(Expect::Absent))));
        assert!(done(c.call(onto(is("onto")))));
        // content that may still come is not written over
        assert!(matches!(
            c.call(commit_op("later", is("later"), b"new", false)),
            Err(RpcError::Wire(WireErr::Io))
        ));
        assert!(matches!(
            c.call(remove("later", is("later"))),
            Err(RpcError::Wire(WireErr::Io))
        ));

        let check = |c: &LocalClient| {
            assert!(holds(c, "edited", b"new"));
            assert!(holds(c, "same", &old("same")));
            assert!(holds(c, "onto", b"swapped in"));
            for gone in ["removed", "tmp"] {
                assert!(matches!(
                    lazy_fetch(c, gone),
                    Err(RpcError::Wire(WireErr::NotFound))
                ));
            }
        };
        check(&c);
        drop(c);
        e.stop().unwrap();
        let e = Engine::start_lazy(lazy_cfg(&t), resumed(), source).unwrap();
        check(&e.local().unwrap());
        e.stop().unwrap();
    }

    #[test]
    fn a_lost_ignore_file_holds_up_every_change_but_the_one_that_mends_it() {
        for mend in ["save", "remove"] {
            let t = tmp();
            let mut files = vec![lazy_dir(".git")];
            files.extend(
                [".gitignore", ".git/HEAD", ".git/index", "a"]
                    .iter()
                    .map(|p| lazy_file(p, p.as_bytes())),
            );
            let head = version_of(b".git/HEAD");
            let source: ContentSource = Arc::new(move |v, mut dest| {
                if v != head {
                    return Err(io::ErrorKind::NotFound.into());
                }
                io::Write::write_all(&mut dest, b".git/HEAD")?;
                Ok(Box::new(|| {}))
            });
            std::fs::create_dir(t.0.join("root/.git")).unwrap();
            let e = Engine::start_lazy(lazy_cfg(&t), Lazy::Seed(files), source).unwrap();
            let c = e.local().unwrap();
            let blocked = c.call(commit_op("new", Expect::Absent, b"x", false));
            assert!(
                matches!(blocked, Err(RpcError::Wire(WireErr::Io))),
                "{blocked:?}"
            );
            let r = match mend {
                "save" => c.call(commit_op(".gitignore", Expect::Any, b"target/\n", false)),
                _ => c.call(Op::Remove {
                    path: rp(".gitignore"),
                    expect: Expect::Any,
                }),
            };
            assert!(matches!(r, Ok(Reply::Done { .. })), "{mend}: {r:?}");
            // git's own lost index is no reason to refuse anything
            let r = c.call(commit_op("new", Expect::Absent, b"x", false));
            assert!(matches!(r, Ok(Reply::Done { .. })), "{mend}: {r:?}");
            drop(c);
            e.stop().unwrap();
        }
    }

    #[test]
    fn a_lazy_reopen_with_an_unreadable_index_never_scans_it_into_only_the_fetched_files() {
        use std::sync::atomic::AtomicUsize;
        for how in ["format", "corrupt"] {
            let t = tmp();
            let blobs: [(&str, &[u8]); 3] =
                [("a", b"first"), ("d/b", b"second"), ("d/c", b"third")];
            let calls = Arc::new(AtomicUsize::new(0));
            let mut files = vec![lazy_dir("d")];
            files.extend(blobs.iter().map(|(p, b)| lazy_file(p, b)));
            std::fs::create_dir(t.0.join("root/d")).unwrap();
            let e = Engine::start_lazy(
                lazy_cfg(&t),
                Lazy::Seed(files.clone()),
                lazy_source(&blobs, &calls),
            )
            .unwrap();
            let c = e.local().unwrap();
            assert!(matches!(lazy_fetch(&c, "a"), Ok(Reply::Blob { .. })));
            drop(c);
            e.stop().unwrap();
            unreadable(&t.0.join("state").join(INDEX_FILE), how);

            assert!(
                Engine::start_lazy(lazy_cfg(&t), resumed(), lazy_source(&blobs, &calls)).is_err(),
                "{how}"
            );
            // a clean tree is rebuilt from the manifest, as a hydrate prepares it
            let root = t.0.join("root");
            let rebuild: Recover = Box::new({
                let (root, files) = (root.clone(), files.clone());
                move || {
                    std::fs::remove_dir_all(&root)?;
                    std::fs::create_dir_all(root.join("d"))?;
                    Ok(Rebuild::Fresh(files))
                }
            });
            let e = Engine::start_lazy(
                lazy_cfg(&t),
                Lazy::Resume(rebuild),
                lazy_source(&blobs, &calls),
            )
            .unwrap();
            assert_eq!(
                sorted(e.snapshot()),
                sorted(files.clone()),
                "{how}: nothing is lost"
            );
            assert_eq!(
                sorted(e.snapshot_for_reconcile().unwrap()),
                sorted(files.clone())
            );
            let c = e.local().unwrap();
            for (p, b) in blobs {
                assert!(
                    matches!(lazy_fetch(&c, p), Ok(Reply::Blob { body: Body::Inline(got), .. }) if got.0 == b),
                    "{how}: {p}"
                );
            }
            drop(c);
            e.stop().unwrap();
        }
    }

    #[test]
    fn a_dirty_lazy_reopen_with_a_corrupt_index_keeps_unfetched_entries_and_indexes_the_local_edit()
    {
        use std::sync::atomic::AtomicUsize;
        let t = tmp();
        let blobs: [(&str, &[u8]); 4] = [
            ("a", b"first"),
            ("d/b", b"second"),
            ("d/c", b"third"),
            ("e/f", b"fourth"),
        ];
        let calls = Arc::new(AtomicUsize::new(0));
        let mut files = vec![lazy_dir("d"), lazy_dir("e"), lazy_link("l", "a")];
        files.extend(blobs.iter().map(|(p, b)| lazy_file(p, b)));
        let root = t.0.join("root");
        std::fs::create_dir_all(root.join("d")).unwrap();
        std::fs::create_dir_all(root.join("e")).unwrap();
        crate::sys::symlink("a", root.join("l")).unwrap();
        let e = Engine::start_lazy(
            lazy_cfg(&t),
            Lazy::Seed(files.clone()),
            lazy_source(&blobs, &calls),
        )
        .unwrap();
        let c = e.local().unwrap();
        for p in ["a", "d/b"] {
            assert!(matches!(lazy_fetch(&c, p), Ok(Reply::Blob { .. })));
        }
        drop(c);
        e.stop().unwrap();
        // a local edit the manifest lacks, and directories and links gone with nothing recording why
        std::fs::write(root.join("a"), b"edited locally").unwrap();
        std::fs::remove_dir(root.join("e")).unwrap();
        std::fs::remove_file(root.join("l")).unwrap();
        let index = t.0.join("state").join(INDEX_FILE);
        unreadable(&index, "corrupt");

        let merge: Recover = Box::new({
            let files = files.clone();
            move || Ok(Rebuild::Merge(files))
        });
        let e = Engine::start_lazy(
            lazy_cfg(&t),
            Lazy::Resume(merge),
            lazy_source(&blobs, &calls),
        )
        .unwrap();
        assert!(e.recovered());
        let seen = sorted(e.snapshot_for_reconcile().unwrap());
        let want = sorted(files.clone());
        assert_eq!(
            paths(seen.clone()),
            paths(want.clone()),
            "every manifest entry is kept"
        );
        let hash_of = |entries: &[(RelPath, Meta)], p: &str| {
            entries
                .iter()
                .find(|(q, _)| q.as_str() == p)
                .unwrap()
                .1
                .hash
        };
        assert_eq!(
            hash_of(&seen, "a"),
            Some(version_of(b"edited locally").hash),
            "the local edit is indexed"
        );
        for p in ["d/b", "d/c", "e/f"] {
            assert_eq!(hash_of(&seen, p), hash_of(&want, p), "{p}");
        }
        assert!(root.join("e").is_dir() && root.join("l").symlink_metadata().is_ok());
        let fetched = calls.load(Ordering::SeqCst);
        let c = e.local().unwrap();
        for p in ["d/c", "e/f"] {
            assert!(matches!(lazy_fetch(&c, p), Ok(Reply::Blob { .. })), "{p}");
        }
        assert_eq!(calls.load(Ordering::SeqCst), fetched + 2);
        drop(c);
        e.stop().unwrap();

        // the merged index was saved, so the next open loads it
        let e = Engine::start_lazy(lazy_cfg(&t), resumed(), lazy_source(&blobs, &calls)).unwrap();
        assert_eq!(paths(e.snapshot()), paths(want));
        e.stop().unwrap();
    }

    #[test]
    fn a_second_engine_is_refused_the_state_dir_while_the_first_holds_it() {
        let t = tmp();
        let e = Engine::start(cfg(&t, None)).unwrap();
        let lock = std::fs::File::open(t.0.join("state").join(LOCK_FILE)).unwrap();
        assert!(matches!(
            crate::sys::fs::flock(&lock, FlockOperation::NonBlockingLockExclusive),
            Err(crate::sys::fs::Errno::WOULDBLOCK)
        ));
        e.stop().unwrap();
        crate::sys::fs::flock(&lock, FlockOperation::NonBlockingLockExclusive).unwrap();
        crate::sys::fs::flock(&lock, FlockOperation::Unlock).unwrap();
        Engine::start(cfg(&t, None)).unwrap().stop().unwrap();
    }

    #[test]
    fn stop_frees_the_state_dir_even_while_a_forked_child_shares_the_lock() {
        let t = tmp();
        let e = Engine::start(cfg(&t, None)).unwrap();
        // the same open description a child forked mid-spawn inherits until it execs
        let inherited = e.lock.try_clone().unwrap();
        e.stop().unwrap();
        let lock = std::fs::File::open(t.0.join("state").join(LOCK_FILE)).unwrap();
        crate::sys::fs::flock(&lock, FlockOperation::NonBlockingLockExclusive).unwrap();
        drop((lock, inherited));
    }

    #[test]
    fn renaming_a_cold_directory_moves_its_entries_without_fetching_them() {
        use std::sync::atomic::AtomicUsize;
        let t = tmp();
        let n = 40;
        let names: Vec<String> = (0..n)
            .map(|i| {
                if i % 2 == 0 {
                    format!("big/f{i}")
                } else {
                    format!("big/sub/f{i}")
                }
            })
            .collect();
        let bodies: Vec<Vec<u8>> = (0..n)
            .map(|i| format!("cold body {i}").into_bytes())
            .collect();
        let blobs: Vec<(&str, &[u8])> = names
            .iter()
            .zip(&bodies)
            .map(|(p, b)| (p.as_str(), b.as_slice()))
            .collect();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut files = vec![lazy_dir("big"), lazy_dir("big/sub")];
        files.extend(blobs.iter().map(|(p, b)| lazy_file(p, b)));
        std::fs::create_dir_all(t.0.join("root/big/sub")).unwrap();
        let e = Engine::start_lazy(lazy_cfg(&t), Lazy::Seed(files), lazy_source(&blobs, &calls))
            .unwrap();
        let c = e.local().unwrap();
        assert!(matches!(
            c.call(rename_op("big", "moved")),
            Ok(Reply::Done { .. })
        ));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "a rename fetches no work-tree blob"
        );
        let root = t.0.join("root");
        assert!(!root.join("big").exists() && root.join("moved/sub").is_dir());
        for (p, b) in &blobs {
            let moved = p.replacen("big", "moved", 1);
            assert!(
                matches!(lazy_fetch(&c, &moved), Ok(Reply::Blob { body: Body::Inline(got), .. }) if got.0 == *b),
                "{moved}"
            );
            assert!(
                matches!(lazy_fetch(&c, p), Err(RpcError::Wire(WireErr::NotFound))),
                "{p}"
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), n);
        assert!(
            !t.0.join("state").join("index.move").exists(),
            "the record goes once the index holds the move"
        );
        drop(c);
        e.stop().unwrap();
    }

    // the api dies after the directory was renamed on disk and before the index recorded it
    #[test]
    fn a_cold_directory_rename_cut_off_before_the_index_saved_it_keeps_every_entry() {
        use std::sync::atomic::AtomicUsize;
        let t = tmp();
        let blobs: [(&str, &[u8]); 3] = [
            ("big/a", b"one"),
            ("big/sub/b", b"two"),
            ("big/c", b"three"),
        ];
        let calls = Arc::new(AtomicUsize::new(0));
        let mut files = vec![lazy_dir("big"), lazy_dir("big/sub")];
        files.extend(blobs.iter().map(|(p, b)| lazy_file(p, b)));
        std::fs::create_dir_all(t.0.join("root/big/sub")).unwrap();
        let state = t.0.join("state");
        let e = Engine::start_lazy(lazy_cfg(&t), Lazy::Seed(files), lazy_source(&blobs, &calls))
            .unwrap();
        let before = std::fs::read(state.join(INDEX_FILE)).unwrap();
        let c = e.local().unwrap();
        let first = lazy_fetch(&c, "big/c");
        assert!(matches!(first, Ok(Reply::Blob { .. })), "{first:?}");
        let renamed = c.call(rename_op("big", "moved"));
        assert!(matches!(renamed, Ok(Reply::Done { .. })), "{renamed:?}");
        drop(c);
        e.stop().unwrap();

        // the crash: the index from before the rename, with the record written ahead of it
        std::fs::write(state.join(INDEX_FILE), &before).unwrap();
        let _ = std::fs::remove_file(state.join(format!("{INDEX_FILE}.clean")));
        std::fs::write(state.join("index.move"), b"big\0moved").unwrap();
        let e = Engine::start_lazy(lazy_cfg(&t), resumed(), lazy_source(&blobs, &calls)).unwrap();
        assert_eq!(
            paths(e.snapshot()),
            ["moved", "moved/a", "moved/c", "moved/sub", "moved/sub/b"]
        );
        assert!(!state.join("index.move").exists());
        let c = e.local().unwrap();
        for (p, b) in blobs {
            let moved = p.replacen("big", "moved", 1);
            assert!(
                matches!(lazy_fetch(&c, &moved), Ok(Reply::Blob { body: Body::Inline(got), .. }) if got.0 == b),
                "{moved}"
            );
        }
        drop(c);
        e.stop().unwrap();

        // a record of a rename that never reached the disk changes nothing
        std::fs::write(state.join("index.move"), b"moved\0elsewhere").unwrap();
        std::fs::create_dir(t.0.join("root/elsewhere")).unwrap();
        let e = Engine::start_lazy(lazy_cfg(&t), resumed(), lazy_source(&blobs, &calls)).unwrap();
        assert!(
            paths(e.snapshot())
                .iter()
                .all(|p| !p.starts_with("elsewhere/"))
        );
        assert!(paths(e.snapshot()).contains(&"moved/sub/b".to_owned()));
        assert!(!state.join("index.move").exists());
        e.stop().unwrap();
    }

    // `mkdir src` then `mv lib src/lib`, cut off before any index recorded `src`
    #[test]
    fn a_cold_directory_rename_into_a_directory_newer_than_the_index_keeps_every_entry() {
        use std::sync::atomic::AtomicUsize;
        let t = tmp();
        let blobs: [(&str, &[u8]); 3] = [
            ("lib/a", b"one"),
            ("lib/sub/b", b"two"),
            ("lib/c", b"three"),
        ];
        let calls = Arc::new(AtomicUsize::new(0));
        let mut files = vec![lazy_dir("lib"), lazy_dir("lib/sub")];
        files.extend(blobs.iter().map(|(p, b)| lazy_file(p, b)));
        std::fs::create_dir_all(t.0.join("root/lib/sub")).unwrap();
        let state = t.0.join("state");
        let e = Engine::start_lazy(lazy_cfg(&t), Lazy::Seed(files), lazy_source(&blobs, &calls))
            .unwrap();
        let before = std::fs::read(state.join(INDEX_FILE)).unwrap();
        let c = e.local().unwrap();
        c.mkdir(&rp("src"), 0o755).unwrap();
        assert!(matches!(
            c.call(rename_op("lib", "src/lib")),
            Ok(Reply::Done { .. })
        ));
        drop(c);
        e.stop().unwrap();

        std::fs::write(state.join(INDEX_FILE), &before).unwrap();
        let _ = std::fs::remove_file(state.join(format!("{INDEX_FILE}.clean")));
        std::fs::write(state.join("index.move"), b"lib\0src/lib").unwrap();
        let e = Engine::start_lazy(lazy_cfg(&t), resumed(), lazy_source(&blobs, &calls)).unwrap();
        assert_eq!(
            paths(e.snapshot()),
            [
                "src",
                "src/lib",
                "src/lib/a",
                "src/lib/c",
                "src/lib/sub",
                "src/lib/sub/b"
            ]
        );
        assert!(!state.join("index.move").exists());
        let c = e.local().unwrap();
        for (p, b) in blobs {
            let moved = format!("src/{p}");
            assert!(
                matches!(lazy_fetch(&c, &moved), Ok(Reply::Blob { body: Body::Inline(got), .. }) if got.0 == b),
                "{moved}"
            );
        }
        drop(c);
        e.stop().unwrap();
    }

    // a rebuild over the manifest still knows only the old path; the pending record says where the entries went
    #[test]
    fn a_merge_rebuild_honours_a_pending_cold_directory_rename() {
        use std::sync::atomic::AtomicUsize;
        let t = tmp();
        let blobs: [(&str, &[u8]); 3] = [
            ("big/a", b"one"),
            ("big/sub/b", b"two"),
            ("big/c", b"three"),
        ];
        let calls = Arc::new(AtomicUsize::new(0));
        let mut files = vec![lazy_dir("big"), lazy_dir("big/sub")];
        files.extend(blobs.iter().map(|(p, b)| lazy_file(p, b)));
        std::fs::create_dir_all(t.0.join("root/big/sub")).unwrap();
        let state = t.0.join("state");
        let e = Engine::start_lazy(
            lazy_cfg(&t),
            Lazy::Seed(files.clone()),
            lazy_source(&blobs, &calls),
        )
        .unwrap();
        let c = e.local().unwrap();
        assert!(matches!(
            c.call(rename_op("big", "moved")),
            Ok(Reply::Done { .. })
        ));
        drop(c);
        e.stop().unwrap();

        std::fs::write(state.join("index.move"), b"big\0moved").unwrap();
        let e = Engine::start_lazy(
            lazy_cfg(&t),
            Lazy::Merge(files),
            lazy_source(&blobs, &calls),
        )
        .unwrap();
        assert_eq!(
            paths(e.snapshot()),
            ["moved", "moved/a", "moved/c", "moved/sub", "moved/sub/b"]
        );
        assert!(
            !t.0.join("root/big").exists(),
            "the old path is not recreated"
        );
        assert!(!state.join("index.move").exists());
        let c = e.local().unwrap();
        for (p, b) in blobs {
            let moved = p.replacen("big", "moved", 1);
            assert!(
                matches!(lazy_fetch(&c, &moved), Ok(Reply::Blob { body: Body::Inline(got), .. }) if got.0 == b),
                "{moved}"
            );
        }
        drop(c);
        e.stop().unwrap();
    }

    #[test]
    fn a_cold_directory_rename_saves_the_index_before_it_records_the_move() {
        use std::sync::atomic::AtomicUsize;
        let t = tmp();
        let blobs: [(&str, &[u8]); 1] = [("lib/a", b"one")];
        let calls = Arc::new(AtomicUsize::new(0));
        let mut files = vec![lazy_dir("lib")];
        files.extend(blobs.iter().map(|(p, b)| lazy_file(p, b)));
        std::fs::create_dir_all(t.0.join("root/lib")).unwrap();
        let state = t.0.join("state");
        let e = Engine::start_lazy(lazy_cfg(&t), Lazy::Seed(files), lazy_source(&blobs, &calls))
            .unwrap();
        let c = e.local().unwrap();
        c.mkdir(&rp("src"), 0o755).unwrap();
        let record = content::Content::begin_move(e.core(), &rp("lib"), &rp("src/lib")).unwrap();
        assert!(record.is_some() && state.join("index.move").exists());
        let (saved, _) = persist::load_index(&state.join(INDEX_FILE)).unwrap();
        assert!(
            saved.get(&rp("src")).is_some(),
            "the index the record relies on holds the destination's parent"
        );
        drop(record);
        assert!(
            !state.join("index.move").exists(),
            "a rename that never happened leaves no record"
        );
        drop(c);
        e.stop().unwrap();
    }

    #[test]
    fn a_cold_directory_rename_is_refused_while_a_stranded_record_is_outstanding() {
        use std::sync::atomic::AtomicUsize;
        let t = tmp();
        let blobs: [(&str, &[u8]); 2] = [("lib/a", b"one"), ("other/b", b"two")];
        let calls = Arc::new(AtomicUsize::new(0));
        let mut files = vec![lazy_dir("lib"), lazy_dir("other")];
        files.extend(blobs.iter().map(|(p, b)| lazy_file(p, b)));
        std::fs::create_dir_all(t.0.join("root/lib")).unwrap();
        std::fs::create_dir_all(t.0.join("root/other")).unwrap();
        let state = t.0.join("state");
        let e = Engine::start_lazy(lazy_cfg(&t), Lazy::Seed(files), lazy_source(&blobs, &calls))
            .unwrap();
        // renamed on disk and never indexed: only the record knows where lib's entries went
        let mut record = content::Content::begin_move(e.core(), &rp("lib"), &rp("moved"))
            .unwrap()
            .unwrap();
        record.renamed();
        drop(record);
        assert_eq!(
            std::fs::read(state.join("index.move")).unwrap(),
            b"lib\0moved"
        );
        assert!(content::Content::begin_move(e.core(), &rp("other"), &rp("elsewhere")).is_err());
        let c = e.local().unwrap();
        assert!(
            c.call(rename_op("other", "elsewhere")).is_err(),
            "the caller sees the refusal"
        );
        assert!(t.0.join("root/other").is_dir());
        assert_eq!(
            std::fs::read(state.join("index.move")).unwrap(),
            b"lib\0moved",
            "the record is kept"
        );
        drop(c);
        e.stop().unwrap();
    }

    #[test]
    fn cold_directory_renames_still_check_git_redirects_and_config_where_they_land() {
        use std::sync::atomic::AtomicUsize;
        let t = tmp();
        let blobs: [(&str, &[u8]); 11] = [
            (".git/a/sub/.git", b"gitdir: ../x\n"),
            (".git/a/b/commondir", b"../..\n"),
            ("x/a/sub/.git", b"gitdir: ../../../.git/modules/sub\n"),
            ("repo/.git/HEAD", b"ref: refs/heads/main\n"),
            ("repo/.git/config", b"[core]\n\tbare = false\n"),
            ("repo/.git/hooks/pre-commit.sample", b"#!/bin/sh\n"),
            ("repo/.git/objects/ab/cdef", b"x"),
            ("repo/lib/.git", b"gitdir: ../.git/modules/lib\n"),
            ("repo/src.rs", b"fn main() {}\n"),
            ("evil/.git/config", b"[core]\n\tfsmonitor = touch /tmp/x\n"),
            ("x/a/readme", b"a work-tree file\n"),
        ];
        let dirs = [
            ".git",
            ".git/a",
            ".git/a/sub",
            ".git/a/b",
            ".git/a/x",
            ".git/c",
            "x",
            "x/a",
            "x/a/sub",
            "repo",
            "repo/.git",
            "repo/.git/hooks",
            "repo/.git/objects",
            "repo/.git/objects/ab",
            "repo/lib",
            "evil",
            "evil/.git",
            "plain",
            "y",
        ];
        let root = t.0.join("root");
        let mut files: Vec<_> = dirs.iter().map(|d| lazy_dir(d)).collect();
        for d in dirs {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        files.extend(blobs.iter().map(|(p, b)| lazy_file(p, b)));
        let calls = Arc::new(AtomicUsize::new(0));
        let e = Engine::start_lazy(
            EngineCfg {
                git_claim: true,
                ..lazy_cfg(&t)
            },
            Lazy::Seed(files),
            lazy_source(&blobs, &calls),
        )
        .unwrap();
        let a = attach_as(&e, "alice", false);
        let mv = |from, to| a.call(rename_op(from, to));
        let denied = |r: Result<Reply, RpcError>| {
            let is = matches!(r, Err(RpcError::Wire(WireErr::Denied)));
            assert!(is, "answered with {r:?}");
            is
        };
        let done = |r: Result<Reply, RpcError>| matches!(r, Ok(Reply::Done { .. }));

        assert!(denied(mv(".git/a/sub", "plain/sub")));
        assert!(denied(mv(".git/a/b", ".git/b")));
        assert!(denied(mv("x/a", "a")));
        assert!(denied(mv("evil", "evil2")));
        for p in ["plain/sub", ".git/b", "a", "evil2"] {
            assert!(!root.join(p).exists(), "{p}");
        }

        assert!(done(mv(".git/a/b", ".git/c/b")));
        assert!(done(mv("x/a", "y/a")));
        assert!(done(mv("repo", "repo2")));
        let snap = paths(e.snapshot());
        for p in [
            ".git/c/b/commondir",
            "y/a/sub/.git",
            "y/a/readme",
            "repo2/.git/hooks/pre-commit.sample",
            "repo2/lib/.git",
            "repo2/src.rs",
        ] {
            assert!(snap.contains(&p.to_owned()), "{p}");
        }
        for p in ["y/a/readme", "repo2/src.rs", "repo2/.git/objects/ab/cdef"] {
            assert!(!root.join(p).exists(), "{p} moved without being fetched");
        }
        assert!(
            matches!(lazy_fetch(&a, "repo2/src.rs"), Ok(Reply::Blob { body: Body::Inline(b), .. }) if b.0 == b"fn main() {}\n")
        );
        drop(a);
        e.stop().unwrap();
    }
}
