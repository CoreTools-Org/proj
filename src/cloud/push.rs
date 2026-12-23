// an ordinary guest session, so the server applies the same compare-and-set, ignore and git rules as for a mounted guest

use crate::host::gitguard::{self, Guard};
use crate::host::{RULE_MAX, apply};
use crate::ignore::{repo, rules::Rules};
use crate::index::{scan, tree::Domain};
use crate::net::conn::{Out, Session};
use crate::net::rpc::{Rpc, RpcError};
use crate::proto::{
    Body, Bytes, CHUNK_MAX, Expect, FILE_MAX, Hash32, Hello, INLINE_MAX, Kind, Meta, Mk, Msg, Name,
    Notice, NoticeKind, Op, PROTO, Push, RelPath, Reply, Version, WireErr,
};
use crate::sys;
use crate::sys::fd::{AsFd, BorrowedFd};
use crate::sys::fs::{Mode, OFlags};
use crossbeam_channel::{TryRecvError, bounded, unbounded};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::Path,
    sync::{
        Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const WORKERS: usize = 8;
// the host caps bytes parked behind the first mutation at 64 mib
const UPLOAD_BYTES: u64 = 64 << 20;
const INLINE_RESERVE: u64 = WORKERS as u64 * INLINE_MAX as u64;
const REPLY_WAIT: Duration = Duration::from_secs(60);
const RELEASE_WAIT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(250);
const NOTES_MAX: usize = 20;
// a busy host had its queues full and refused nothing, so the same entry is tried again
const BUSY: Backoff = Backoff {
    first: Duration::from_millis(100),
    max: Duration::from_secs(2),
    total: Duration::from_secs(120),
};

#[derive(Clone, Copy, Debug)]
struct Backoff {
    first: Duration,
    max: Duration,
    total: Duration,
}

#[derive(Clone, Debug)]
pub struct Job {
    pub path: RelPath,
    pub meta: Meta,
    // the host serves it read-only: the server may refuse it unless this session may hold the git claim
    pub git: bool,
}

#[derive(Debug, Default)]
pub struct Plan {
    pub dirs: Vec<Job>,
    pub links: Vec<Job>,
    pub files: Vec<Job>,
    pub bytes: u64,
    // git's inert hook samples, left out because a project never takes hooks
    pub hook_samples: u64,
    // git remotes whose url carries a credential: uploaded all the same, and reported
    pub warnings: Vec<String>,
}

fn credential_warning(config: &str, text: &[u8]) -> Option<String> {
    let names = gitguard::remotes_with_secrets(&String::from_utf8_lossy(text));
    (!names.is_empty()).then(|| {
        format!(
            "{config}: remote {} holds a password or token in its url, which everyone with the project can read",
            names.join(", ")
        )
    })
}

// the warning for the config of the repository at root, None without a repository or a credential
pub fn secret_remote_warning(root: &Path) -> Option<String> {
    let config = repo::inspect(root, &RelPath::root()).common?.join("config");
    let text = repo::read_bounded(&config, gitguard::CONTENT_MAX).ok()??;
    credential_warning(".git/config", &text)
}

// a project refuses everything under hooks and a *.sample never runs, so neither is sent; real hooks are sent and refused
enum HookSkip {
    No,
    Dir,
    Sample,
}

fn hook_skip(j: &Job) -> HookSkip {
    if !j.git || gitguard::guard(&j.path) != Guard::Hooks {
        return HookSkip::No;
    }
    let sample = j
        .path
        .split_last()
        .is_some_and(|(_, n)| n.to_ascii_lowercase().ends_with(".sample"));
    match j.meta.kind {
        Kind::Dir => HookSkip::Dir,
        Kind::File if sample => HookSkip::Sample,
        _ => HookSkip::No,
    }
}

// walks the tree with the rules a host would use, so what is uploaded is what a host would sync
pub fn plan(root: &Path) -> io::Result<Plan> {
    let root = crate::sys::paths::canonicalize(root)?;
    let mut rules = Rules::new(&[]);
    if root.join(".git").symlink_metadata().is_ok() {
        repo::register(&mut rules, &root, &RelPath::root());
    } else {
        repo::register_plain_root(&mut rules, &root);
    }
    let gi = RelPath::new(".gitignore").map_err(|_| io::Error::other("bad path"))?;
    if let Some(t) = repo::read_bounded(&root.join(".gitignore"), RULE_MAX as usize)? {
        rules.update_rule_file(&gi, Some(&t));
    }
    let tree = scan::scan(&root, &mut rules)?;
    let mut plan = Plan::default();
    apply::each_entry(&tree, &mut |p, e| {
        let job = Job {
            path: p.clone(),
            meta: e.meta.clone(),
            git: e.domain == Domain::GitRo,
        };
        match hook_skip(&job) {
            HookSkip::No => {}
            HookSkip::Dir => return,
            HookSkip::Sample => {
                plan.hook_samples += 1;
                return;
            }
        }
        match e.meta.kind {
            Kind::Dir => plan.dirs.push(job),
            Kind::Symlink => plan.links.push(job),
            Kind::File => {
                plan.bytes += e.meta.size;
                plan.files.push(job);
            }
        }
    });
    for j in &plan.files {
        if j.git
            && gitguard::guard(&j.path) == Guard::Config
            && let Ok(Some(text)) =
                repo::read_bounded(&root.join(j.path.as_str()), gitguard::CONTENT_MAX)
            && let Some(w) = credential_warning(j.path.as_str(), &text)
        {
            plan.warnings.push(w);
        }
    }
    Ok(plan)
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    pub dirs: u64,
    pub files: u64,
    pub links: u64,
    pub bytes: u64,
    // already in the project with the same content
    pub unchanged: u64,
    // present with different content; never overwritten
    pub conflicts: u64,
    // entries not uploaded, the refused ones included
    pub failed: u64,
    // every path the project refused, sorted; each refusal is about that path alone
    pub refused: Vec<String>,
    pub hook_samples: u64,
    pub notes: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Progress {
    pub done: u64,
    pub total: u64,
    pub bytes: u64,
    pub bytes_total: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Done,
    Unchanged,
    Conflict,
    Refused,
    // the host's queues were full; worth trying again
    Busy,
    Failed(String),
    Closed,
}

pub fn classify(r: Result<Reply, RpcError>, ours: Option<&Hash32>) -> Outcome {
    match r {
        Ok(Reply::Done { .. }) => Outcome::Done,
        Ok(Reply::Conflict { current, .. }) => match (current.and_then(|m| m.hash), ours) {
            (Some(a), Some(b)) if a == *b => Outcome::Unchanged,
            (None, None) => Outcome::Unchanged,
            _ => Outcome::Conflict,
        },
        Ok(_) => Outcome::Failed("unexpected reply".into()),
        Err(RpcError::Wire(WireErr::Exists)) => Outcome::Unchanged,
        Err(RpcError::Wire(WireErr::ReadOnly | WireErr::Denied | WireErr::Ignored)) => {
            Outcome::Refused
        }
        Err(RpcError::Wire(WireErr::Busy) | RpcError::Busy) => Outcome::Busy,
        Err(RpcError::Wire(e)) => Outcome::Failed(format!("{e:?}")),
        Err(RpcError::Closed) => Outcome::Closed,
        Err(RpcError::Timeout) => Outcome::Failed("timed out".into()),
    }
}

// trips once nothing but Busy has come back for `bound`, so an always-busy host cannot hold a push open per entry
struct Stall {
    began: Instant,
    bound: Duration,
    last_answer_ms: AtomicU64,
    tripped: AtomicBool,
}

impl Stall {
    fn new(bound: Duration) -> Self {
        Self {
            began: Instant::now(),
            bound,
            last_answer_ms: AtomicU64::new(0),
            tripped: AtomicBool::new(false),
        }
    }

    fn now_ms(&self) -> u64 {
        self.began.elapsed().as_millis() as u64
    }

    fn answered(&self) {
        self.last_answer_ms
            .fetch_max(self.now_ms(), Ordering::Relaxed);
    }

    // true once the whole push has gone `bound` with nothing but Busy
    fn stalled(&self) -> bool {
        let idle = self
            .now_ms()
            .saturating_sub(self.last_answer_ms.load(Ordering::Relaxed));
        if idle >= self.bound.as_millis() as u64 {
            self.tripped.store(true, Ordering::Relaxed);
        }
        self.tripped.load(Ordering::Relaxed)
    }
}

// retries with growing pauses; fails once b.total has passed or the whole push has stalled
fn while_busy(
    b: Backoff,
    path: &RelPath,
    stall: &Stall,
    mut work: impl FnMut() -> (Outcome, u64),
) -> (Outcome, u64) {
    let end = Instant::now() + b.total;
    let mut pause = b.first;
    loop {
        let r = work();
        if r.0 != Outcome::Busy {
            if matches!(
                r.0,
                Outcome::Done | Outcome::Unchanged | Outcome::Conflict | Outcome::Refused
            ) {
                stall.answered();
            }
            return r;
        }
        if stall.stalled() {
            return (
                Outcome::Failed(format!("{}: the project stayed busy", path.as_str())),
                0,
            );
        }
        if Instant::now() + pause > end {
            return (
                Outcome::Failed(format!(
                    "{}: the project stayed busy for {} s",
                    path.as_str(),
                    b.total.as_secs()
                )),
                0,
            );
        }
        thread::sleep(pause);
        pause = (pause * 2).min(b.max);
    }
}

struct Uploader {
    rpc: std::sync::Arc<Rpc>,
    budget: UploadBudget,
}

#[derive(Default)]
struct UploadBudget {
    active: Mutex<Vec<u64>>,
    available: Condvar,
}

impl UploadBudget {
    fn acquire(&self, len: u64) -> UploadSpace<'_> {
        let active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let mut active = self
            .available
            .wait_while(active, |active| !fits_upload(active, len))
            .unwrap_or_else(|e| e.into_inner());
        active.push(len);
        UploadSpace { budget: self, len }
    }
}

fn fits_upload(active: &[u64], len: u64) -> bool {
    let (total, smallest) = active.iter().fold((len, len), |(total, smallest), &size| {
        (total + size, smallest.min(size))
    });
    // the smallest stream gives the upper bound for any order the host sees
    total - smallest + INLINE_RESERVE <= UPLOAD_BYTES
}

struct UploadSpace<'a> {
    budget: &'a UploadBudget,
    len: u64,
}

impl Drop for UploadSpace<'_> {
    fn drop(&mut self) {
        let mut active = self.budget.active.lock().unwrap_or_else(|e| e.into_inner());
        let i = active
            .iter()
            .position(|&size| size == self.len)
            .expect("active stream");
        active.swap_remove(i);
        drop(active);
        self.budget.available.notify_all();
    }
}

impl Uploader {
    fn start(sess: Session) -> io::Result<Self> {
        let Session { link, inbox, .. } = sess;
        let rpc = Rpc::new(link.clone());
        let build = Name::new(env!("CARGO_PKG_VERSION"))
            .map_err(|_| io::Error::other("invalid build name"))?;
        link.send(Msg::Hello(Hello {
            proto: PROTO,
            build,
            have: None,
        }))
        .map_err(|_| io::Error::other("the session closed"))?;
        // pushes are acknowledged so the server never counts this session as lagging
        let (r, l) = (rpc.clone(), link);
        thread::Builder::new()
            .name("proj-push".into())
            .spawn(move || {
                for i in inbox.iter() {
                    if let Some(Msg::Push(Push::Changes { seq, .. })) = r.dispatch(i) {
                        let _ = l.send(Msg::Ack { seq });
                    }
                }
            })?;
        Ok(Self {
            rpc,
            budget: UploadBudget::default(),
        })
    }

    fn call(&self, op: Op) -> Result<Reply, RpcError> {
        self.rpc.call(op, Instant::now() + REPLY_WAIT)
    }

    // gives the git claim back, or git on every machine would stay refused until the claim lapses. the host reads in
    // order, so any answer to the request behind the notice means it was heard before this session goes
    fn release_git(&self) {
        let freed = Notice {
            kind: NoticeKind::GitRelease,
            path: RelPath::root(),
        };
        if self.rpc.link().send(Msg::Push(Push::Notice(freed))).is_ok() {
            let heard = Op::Fetch {
                path: RelPath::root(),
                want: None,
                have: None,
                range: Some((0, 0)),
            };
            let _ = self.rpc.call(heard, Instant::now() + RELEASE_WAIT);
        }
    }

    fn mkdir(&self, j: &Job) -> Outcome {
        classify(
            self.call(Op::Mk {
                path: j.path.clone(),
                what: Mk::Dir { perm: j.meta.perm },
            }),
            None,
        )
    }

    fn symlink(&self, j: &Job) -> Outcome {
        match &j.meta.link {
            Some(t) => classify(
                self.call(Op::Mk {
                    path: j.path.clone(),
                    what: Mk::Symlink { target: t.clone() },
                }),
                None,
            ),
            None => Outcome::Failed("symlink without a target".into()),
        }
    }

    // returns the outcome and the bytes sent
    fn file(&self, root: BorrowedFd<'_>, j: &Job) -> (Outcome, u64) {
        let fail = |m: String| (Outcome::Failed(m), 0);
        let fd = match sys::open_beneath(root, &j.path, OFlags::RDONLY | OFlags::NONBLOCK) {
            Ok(fd) => fd,
            Err(e) => return fail(format!("{}: {e}", j.path.as_str())),
        };
        let mut f = File::from(fd);
        let len = match f.metadata() {
            Ok(m) if m.is_file() => m.len(),
            _ => return fail(format!("{}: not a regular file any more", j.path.as_str())),
        };
        if len > FILE_MAX {
            return fail(format!("{}: too large", j.path.as_str()));
        }
        let changed = || fail(format!("{}: changed while uploading", j.path.as_str()));
        let mut hasher = blake3::Hasher::new();
        let mut buf = vec![0u8; CHUNK_MAX];
        let body = if len <= INLINE_MAX as u64 {
            let mut data = Vec::with_capacity(len as usize);
            if f.by_ref().take(len).read_to_end(&mut data).is_err() || data.len() as u64 != len {
                return changed();
            }
            hasher.update(&data);
            Body::Inline(Bytes(data))
        } else {
            let mut left = len;
            while left > 0 {
                let n = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
                match f.read(&mut buf[..n]) {
                    Ok(0) | Err(_) => return changed(),
                    Ok(k) => {
                        hasher.update(&buf[..k]);
                        left -= k as u64;
                    }
                }
            }
            if f.seek(SeekFrom::Start(0)).is_err() {
                return changed();
            }
            Body::Stream { len }
        };
        let hash = *hasher.finalize().as_bytes();
        let streamed = matches!(body, Body::Stream { .. });
        let op = Op::Commit {
            path: j.path.clone(),
            base: Expect::Absent,
            new: Version { hash, size: len },
            perm: Some(j.meta.perm),
            body,
            sync: false,
            mtime_ns: Some(j.meta.mtime_ns),
        };
        if !streamed {
            return (classify(self.call(op), Some(&hash)), len);
        }
        let _space = self.budget.acquire(len);
        let (tx, rx) = bounded(1);
        let id = match self.rpc.submit(
            op,
            Box::new(move |r| {
                let _ = tx.send(r);
            }),
        ) {
            Ok(id) => id,
            Err(e) => return (classify(Err(e), Some(&hash)), 0),
        };
        let mut off = 0u64;
        while off < len {
            match rx.try_recv() {
                Ok(r) => return (classify(r, Some(&hash)), off),
                Err(TryRecvError::Disconnected) => return (Outcome::Closed, 0),
                Err(TryRecvError::Empty) => {}
            }
            let n = buf
                .len()
                .min(usize::try_from(len - off).unwrap_or(usize::MAX));
            if f.read_exact(&mut buf[..n]).is_err() {
                self.rpc.cancel(id);
                return changed();
            }
            let chunk = Out::Chunk {
                id,
                off,
                last: off + n as u64 == len,
                data: buf[..n].to_vec(),
            };
            off += n as u64;
            if self.rpc.link().send_out(chunk).is_err() {
                self.rpc.cancel(id);
                return (Outcome::Closed, 0);
            }
        }
        match rx.recv_timeout(REPLY_WAIT + Duration::from_secs(len >> 20)) {
            Ok(r) => (classify(r, Some(&hash)), len),
            Err(_) => {
                self.rpc.cancel(id);
                (Outcome::Failed("timed out".into()), 0)
            }
        }
    }
}

impl Drop for Uploader {
    fn drop(&mut self) {
        self.rpc.link().close(crate::net::conn::CloseReason::Local);
    }
}

#[derive(Default)]
struct Stats {
    dirs: AtomicU64,
    files: AtomicU64,
    links: AtomicU64,
    bytes: AtomicU64,
    unchanged: AtomicU64,
    conflicts: AtomicU64,
    failed: AtomicU64,
    done: AtomicU64,
    abort: AtomicBool,
    notes: Mutex<Vec<String>>,
    refused: Mutex<Vec<String>>,
}

impl Stats {
    fn note(&self, s: String) {
        let mut n = self.notes.lock().unwrap_or_else(|e| e.into_inner());
        if n.len() < NOTES_MAX {
            n.push(s);
        }
    }

    fn record(&self, j: &Job, o: Outcome, kind: Kind, bytes: u64) {
        self.done.fetch_add(1, Ordering::Relaxed);
        match o {
            Outcome::Done => {
                let c = match kind {
                    Kind::Dir => &self.dirs,
                    Kind::File => &self.files,
                    Kind::Symlink => &self.links,
                };
                c.fetch_add(1, Ordering::Relaxed);
                self.bytes.fetch_add(bytes, Ordering::Relaxed);
            }
            Outcome::Unchanged => {
                self.unchanged.fetch_add(1, Ordering::Relaxed);
            }
            Outcome::Conflict => {
                self.conflicts.fetch_add(1, Ordering::Relaxed);
                self.note(format!(
                    "{}: exists in the project with different content",
                    j.path.as_str()
                ));
            }
            Outcome::Refused => {
                self.failed.fetch_add(1, Ordering::Relaxed);
                self.refused
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(j.path.as_str().to_owned());
            }
            Outcome::Failed(m) => {
                self.failed.fetch_add(1, Ordering::Relaxed);
                self.note(m);
            }
            Outcome::Busy => {
                self.failed.fetch_add(1, Ordering::Relaxed);
                self.note(format!("{}: the project stayed busy", j.path.as_str()));
            }
            Outcome::Closed => self.abort.store(true, Ordering::Relaxed),
        }
    }
}

fn snapshot(st: &Stats, total: u64, bytes_total: u64) -> Progress {
    Progress {
        done: st.done.load(Ordering::Relaxed),
        total,
        bytes: st.bytes.load(Ordering::Relaxed),
        bytes_total,
    }
}

fn run_jobs(
    jobs: &[Job],
    st: &Stats,
    totals: (u64, u64),
    progress: &mut dyn FnMut(&Progress),
    work: &(dyn Fn(&Job) -> (Outcome, u64) + Sync),
) {
    let (tx, rx) = unbounded();
    for j in jobs {
        let _ = tx.send(j);
    }
    drop(tx);
    let finished = AtomicUsize::new(0);
    thread::scope(|s| {
        for _ in 0..WORKERS.min(jobs.len().max(1)) {
            let rx = rx.clone();
            let finished = &finished;
            s.spawn(move || {
                for j in rx.iter() {
                    if st.abort.load(Ordering::Relaxed) {
                        break;
                    }
                    let (o, n) = work(j);
                    st.record(j, o, j.meta.kind, n);
                    finished.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
        while finished.load(Ordering::Relaxed) < jobs.len() && !st.abort.load(Ordering::Relaxed) {
            progress(&snapshot(st, totals.0, totals.1));
            thread::sleep(POLL);
        }
    });
}

pub fn upload(
    sess: Session,
    root: &Path,
    plan: Plan,
    progress: &mut dyn FnMut(&Progress),
) -> io::Result<Report> {
    upload_within(sess, root, plan, progress, BUSY)
}

fn upload_within(
    sess: Session,
    root: &Path,
    plan: Plan,
    progress: &mut dyn FnMut(&Progress),
    busy: Backoff,
) -> io::Result<Report> {
    let hook_samples = plan.hook_samples;
    let up = Uploader::start(sess)?;
    let root_fd = crate::sys::fs::open(
        root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let st = Stats::default();
    let total = (plan.dirs.len() + plan.links.len() + plan.files.len()) as u64;
    let totals = (total, plan.bytes);
    let split = |v: Vec<Job>| -> (Vec<Job>, Vec<Job>) { v.into_iter().partition(|j| !j.git) };
    let (dirs, git_dirs) = split(plan.dirs);
    let (links, git_links) = split(plan.links);
    let (files, git_files) = split(plan.files);
    let root_b = root_fd.as_fd();
    let stall = Stall::new(busy.total);
    let guarded = |j: &Job, work: &mut dyn FnMut() -> (Outcome, u64)| {
        let r = while_busy(busy, &j.path, &stall, work);
        if stall.tripped.load(Ordering::Relaxed) {
            st.abort.store(true, Ordering::Relaxed);
        }
        r
    };
    let dir_work = |j: &Job| guarded(j, &mut || (up.mkdir(j), 0));
    let link_work = |j: &Job| guarded(j, &mut || (up.symlink(j), 0));
    // the upload space is given back before each pause, so waiting holds none of the host's queue
    let file_work = |j: &Job| guarded(j, &mut || up.file(root_b, j));
    // parents before children: directories one at a time in walk order, then everything else in parallel
    let touched_git = !(git_dirs.is_empty() && git_links.is_empty() && git_files.is_empty());
    for (d, l, f) in [(dirs, links, files), (git_dirs, git_links, git_files)] {
        for j in &d {
            if st.abort.load(Ordering::Relaxed) {
                break;
            }
            let (o, _) = dir_work(j);
            st.record(j, o, Kind::Dir, 0);
            progress(&snapshot(&st, totals.0, totals.1));
        }
        run_jobs(&l, &st, totals, progress, &link_work);
        run_jobs(&f, &st, totals, progress, &file_work);
    }
    if touched_git {
        up.release_git();
    }
    if stall.tripped.load(Ordering::Relaxed) {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "the project stayed busy for {} s and the push was stopped; try again shortly",
                busy.total.as_secs()
            ),
        ));
    }
    if st.abort.load(Ordering::Relaxed) {
        return Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "the connection to the project closed during the upload",
        ));
    }
    let mut notes = plan.warnings;
    notes.extend_from_slice(&st.notes.lock().unwrap_or_else(|e| e.into_inner()));
    let mut refused = std::mem::take(&mut *st.refused.lock().unwrap_or_else(|e| e.into_inner()));
    refused.sort();
    Ok(Report {
        dirs: st.dirs.load(Ordering::Relaxed),
        files: st.files.load(Ordering::Relaxed),
        links: st.links.load(Ordering::Relaxed),
        bytes: st.bytes.load(Ordering::Relaxed),
        unchanged: st.unchanged.load(Ordering::Relaxed),
        conflicts: st.conflicts.load(Ordering::Relaxed),
        failed: st.failed.load(Ordering::Relaxed),
        refused,
        hook_samples,
        notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn meta(hash: Option<Hash32>) -> Meta {
        Meta {
            kind: Kind::File,
            perm: 0o644,
            size: 1,
            mtime_ns: 0,
            ctime_ns: 0,
            hash,
            link: None,
            git_ro: false,
        }
    }

    #[test]
    fn streams_leave_room_for_inline_commits_regardless_of_submission_order() {
        let part = 16 << 20;
        assert!(fits_upload(&[part; 3], part));
        assert!(!fits_upload(&[part; 4], part));
        assert!(!fits_upload(&[part; 4], INLINE_MAX as u64 + 1));
        assert!(fits_upload(&[], FILE_MAX));
        assert!(!fits_upload(&[FILE_MAX], part));
    }

    #[test]
    fn replies_map_to_outcomes() {
        let h = [7u8; 32];
        assert_eq!(
            classify(
                Ok(Reply::Done {
                    meta: meta(Some(h))
                }),
                Some(&h)
            ),
            Outcome::Done
        );
        let same = Reply::Conflict {
            current: Some(meta(Some(h))),
            inline: None,
        };
        assert_eq!(classify(Ok(same), Some(&h)), Outcome::Unchanged);
        let other = Reply::Conflict {
            current: Some(meta(Some([1; 32]))),
            inline: None,
        };
        assert_eq!(classify(Ok(other), Some(&h)), Outcome::Conflict);
        assert_eq!(
            classify(Err(RpcError::Wire(WireErr::Exists)), None),
            Outcome::Unchanged
        );
        assert_eq!(
            classify(Err(RpcError::Wire(WireErr::ReadOnly)), None),
            Outcome::Refused
        );
        assert_eq!(
            classify(Err(RpcError::Wire(WireErr::Busy)), None),
            Outcome::Busy
        );
        assert_eq!(classify(Err(RpcError::Busy), None), Outcome::Busy);
        assert_eq!(classify(Err(RpcError::Closed), None), Outcome::Closed);
        assert!(matches!(
            classify(Err(RpcError::Wire(WireErr::NotFound)), None),
            Outcome::Failed(_)
        ));
        assert!(matches!(
            classify(Err(RpcError::Timeout), None),
            Outcome::Failed(_)
        ));
    }

    fn tmp() -> std::path::PathBuf {
        let mut r = [0u8; 6];
        getrandom::fill(&mut r).unwrap();
        let p = std::env::temp_dir().join(format!("proj-push-{}", crate::crypto::trust::hex(&r)));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn the_plan_honours_gitignore_like_a_host_and_orders_parents_first() {
        let root = tmp();
        fs::write(root.join(".gitignore"), "*.log\ntarget/\n").unwrap();
        fs::create_dir_all(root.join("src/deep")).unwrap();
        fs::create_dir_all(root.join("target")).unwrap();
        fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
        fs::write(root.join("src/deep/x.txt"), "x").unwrap();
        fs::write(root.join("debug.log"), "noise").unwrap();
        fs::write(root.join("target/out.bin"), "bin").unwrap();
        let p = plan(&root).unwrap();
        let files: Vec<&str> = p.files.iter().map(|j| j.path.as_str()).collect();
        assert!(files.contains(&"src/main.rs") && files.contains(&".gitignore"));
        assert!(!files.contains(&"debug.log") && !files.contains(&"target/out.bin"));
        let dirs: Vec<&str> = p.dirs.iter().map(|j| j.path.as_str()).collect();
        assert!(!dirs.contains(&"target"));
        let src = dirs.iter().position(|d| *d == "src").unwrap();
        let deep = dirs.iter().position(|d| *d == "src/deep").unwrap();
        assert!(src < deep);
        assert_eq!(p.bytes, p.files.iter().map(|j| j.meta.size).sum::<u64>());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_credential_in_a_remote_url_is_warned_about_without_being_shown() {
        let root = tmp();
        fs::create_dir_all(root.join(".git/objects")).unwrap();
        fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        let config = root.join(".git/config");
        fs::write(
            &config,
            "[remote \"origin\"]\n\turl = https://user:hunter2@example.com/r.git\n",
        )
        .unwrap();
        let p = plan(&root).unwrap();
        assert_eq!(p.warnings.len(), 1, "{:?}", p.warnings);
        assert!(p.warnings[0].contains(".git/config: remote origin"));
        assert!(!p.warnings[0].contains("hunter2"));
        assert_eq!(secret_remote_warning(&root).as_ref(), p.warnings.first());
        assert!(p.files.iter().any(|j| j.path.as_str() == ".git/config"));
        fs::write(
            &config,
            "[remote \"origin\"]\n\turl = https://example.com/r.git\n",
        )
        .unwrap();
        assert!(plan(&root).unwrap().warnings.is_empty());
        assert_eq!(secret_remote_warning(&root), None);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn each_refusal_is_recorded_for_its_own_path() {
        let st = Stats::default();
        for p in [".git/config", ".git/hooks/pre-commit", "src/a.rs"] {
            let j = Job {
                path: RelPath::new(p).unwrap(),
                meta: meta(None),
                git: p.starts_with(".git"),
            };
            st.record(&j, Outcome::Refused, Kind::File, 0);
        }
        let j = Job {
            path: RelPath::new(".git/HEAD").unwrap(),
            meta: meta(None),
            git: true,
        };
        st.record(&j, Outcome::Done, Kind::File, 3);
        st.record(&j, Outcome::Failed("x".into()), Kind::File, 0);
        assert_eq!(st.files.load(Ordering::Relaxed), 1);
        assert_eq!(st.failed.load(Ordering::Relaxed), 4);
        let mut refused = st.refused.lock().unwrap().clone();
        refused.sort();
        assert_eq!(
            refused,
            [".git/config", ".git/hooks/pre-commit", "src/a.rs"]
        );
        assert_eq!(st.notes.lock().unwrap().as_slice(), ["x"]);
    }

    #[test]
    fn busy_replies_are_retried_with_growing_pauses_until_they_clear_or_time_runs_out() {
        let path = RelPath::new("a").unwrap();
        let b = Backoff {
            first: Duration::from_millis(1),
            max: Duration::from_millis(4),
            total: Duration::from_millis(200),
        };
        let mut tries = 0;
        let stall = Stall::new(Duration::from_secs(60));
        let r = while_busy(b, &path, &stall, || {
            tries += 1;
            if tries < 4 {
                (Outcome::Busy, 0)
            } else {
                (Outcome::Done, 7)
            }
        });
        assert_eq!((r, tries), ((Outcome::Done, 7), 4));
        let mut tries = 0;
        let r = while_busy(b, &path, &stall, || {
            tries += 1;
            (Outcome::Refused, 0)
        });
        assert_eq!((r, tries), ((Outcome::Refused, 0), 1));
        let began = Instant::now();
        let (o, _) = while_busy(b, &path, &stall, || (Outcome::Busy, 0));
        assert!(
            matches!(&o, Outcome::Failed(m) if m.contains("stayed busy")),
            "{o:?}"
        );
        assert!(
            began.elapsed() >= Duration::from_millis(150)
                && began.elapsed() < Duration::from_secs(2)
        );
        let st = Stats::default();
        st.record(
            &Job {
                path,
                meta: meta(None),
                git: false,
            },
            o,
            Kind::File,
            0,
        );
        assert_eq!(st.failed.load(Ordering::Relaxed), 1);
        assert!(st.refused.lock().unwrap().is_empty());
    }

    #[test]
    fn one_stalled_entry_stops_every_waiting_worker_at_the_shared_bound() {
        let b = Backoff {
            first: Duration::from_millis(1),
            max: Duration::from_millis(2),
            total: Duration::from_secs(30),
        };
        let stall = Stall::new(Duration::from_millis(100));
        let path = RelPath::new("a").unwrap();
        let began = Instant::now();
        let (o, _) = while_busy(b, &path, &stall, || (Outcome::Busy, 0));
        assert!(
            matches!(&o, Outcome::Failed(m) if m.contains("stayed busy")),
            "{o:?}"
        );
        assert!(began.elapsed() < Duration::from_secs(5));
        let t = Instant::now();
        let (o, _) = while_busy(b, &path, &stall, || (Outcome::Busy, 0));
        assert!(matches!(o, Outcome::Failed(_)));
        assert!(
            t.elapsed() < Duration::from_millis(100),
            "a later entry gives up at its first Busy"
        );
        // a bound well past a slow runner's sleeps, so only the busy answers decide it
        let fresh = Stall::new(Duration::from_secs(2));
        let mut n = 0;
        thread::sleep(Duration::from_millis(30));
        let (o, _) = while_busy(b, &path, &fresh, || {
            n += 1;
            if n < 8 {
                (Outcome::Busy, 0)
            } else {
                (Outcome::Done, 1)
            }
        });
        assert_eq!(o, Outcome::Done, "transient Busy still succeeds");
    }

    #[cfg(unix)]
    #[test]
    fn hook_samples_and_hook_directories_are_left_out_and_real_hooks_are_not() {
        let job = |p: &str, kind: Kind| Job {
            path: RelPath::new(p).unwrap(),
            meta: Meta { kind, ..meta(None) },
            git: true,
        };
        assert!(matches!(
            hook_skip(&job(".git/hooks/pre-commit.sample", Kind::File)),
            HookSkip::Sample
        ));
        assert!(matches!(
            hook_skip(&job("sub/.git/modules/m/hooks/update.SAMPLE", Kind::File)),
            HookSkip::Sample
        ));
        assert!(matches!(
            hook_skip(&job(".git/hooks", Kind::Dir)),
            HookSkip::Dir
        ));
        assert!(matches!(
            hook_skip(&job(".git/hooks/pre-commit", Kind::File)),
            HookSkip::No
        ));
        assert!(matches!(
            hook_skip(&job(".git/hooks/x.sample", Kind::Symlink)),
            HookSkip::No
        ));
        assert!(matches!(
            hook_skip(&job(".git/info/exclude.sample", Kind::File)),
            HookSkip::No
        ));
        let plain = Job {
            git: false,
            ..job("hooks/a.sample", Kind::File)
        };
        assert!(matches!(hook_skip(&plain), HookSkip::No));
    }

    mod engine {
        use super::super::*;
        use crate::crypto::noise::{Gate, Reject};
        use crate::crypto::trust::{Identity, PeerKey};
        use crate::host::engine::tests::{Tmp, cfg, tmp};
        use crate::host::engine::{Attach, Engine, EngineCfg};
        use crate::host::local::{LocalClient, LocalErr};
        use crate::net::conn::{CloseReason, Dial, In, accept_stream, dial_stream};
        use crate::proto::hs::{HsHello, HsMode, Role};
        use crate::sys::ipc::pair;
        use std::fs;
        #[cfg(unix)]
        use std::path::PathBuf;
        use std::process::Command;

        struct Only(PeerKey);

        impl Gate for Only {
            fn mode(&mut self, m: HsMode) -> Result<(), Reject> {
                match m {
                    HsMode::Resume => Ok(()),
                    HsMode::Pair => Err(Reject::PairingDisabled),
                }
            }

            fn peer(&mut self, _: HsMode, key: &PeerKey, hello: &HsHello) -> Result<(), Reject> {
                if hello.role == Role::Guest && *key == self.0 {
                    Ok(())
                } else {
                    Err(Reject::UnknownPeer)
                }
            }
        }

        // configured as the server runs a cloud project: .git is written under the claim and the tree is an upload
        fn cloud_engine() -> (Tmp, Engine) {
            let t = tmp();
            let e = Engine::start(EngineCfg {
                git_claim: true,
                untrusted_tree: true,
                ..cfg(&t, None)
            })
            .unwrap();
            (t, e)
        }

        fn guest(e: &Engine) -> Session {
            let (a, b) = pair().unwrap();
            let (host, me) = (Identity::generate().unwrap(), Identity::generate().unwrap());
            let (host_key, key) = (host.public.clone(), me.id());
            let name = Name::new("pusher").unwrap();
            let host_hello = HsHello {
                proto: PROTO,
                role: Role::Host,
                name: Name::new("t").unwrap(),
                verify: false,
            };
            let accepting =
                thread::spawn(move || accept_stream(b, &host, &host_hello, &mut Only(key)));
            let hello = HsHello {
                proto: PROTO,
                role: Role::Guest,
                name: name.clone(),
                verify: false,
            };
            let sess = dial_stream(a, &me, Dial::Resume(host_key), &hello).unwrap();
            let (host_side, _) = accepting.join().unwrap().unwrap();
            e.attach(
                host_side,
                Attach {
                    name,
                    read_only: false,
                },
            )
            .unwrap();
            sess
        }

        fn op_path(op: &Op) -> Option<&RelPath> {
            match op {
                Op::Commit { path, .. } | Op::Mk { path, .. } => Some(path),
                _ => None,
            }
        }

        // relay that answers the first `times` requests per path with Busy, as a host with full queues does
        fn busy_guest(
            e: &Engine,
            paths: &[&str],
            times: usize,
        ) -> (Session, std::sync::Arc<AtomicUsize>) {
            let back = guest(e);
            let (a, b) = pair().unwrap();
            let (relay, me) = (Identity::generate().unwrap(), Identity::generate().unwrap());
            let (relay_key, key) = (relay.public.clone(), me.id());
            let hello = HsHello {
                proto: PROTO,
                role: Role::Host,
                name: Name::new("t").unwrap(),
                verify: false,
            };
            let accepting = thread::spawn(move || accept_stream(b, &relay, &hello, &mut Only(key)));
            let mine = HsHello {
                proto: PROTO,
                role: Role::Guest,
                name: Name::new("pusher").unwrap(),
                verify: false,
            };
            let sess = dial_stream(a, &me, Dial::Resume(relay_key), &mine).unwrap();
            let (front, _) = accepting.join().unwrap().unwrap();
            let busied = std::sync::Arc::new(AtomicUsize::new(0));
            let mut left: Vec<(RelPath, usize)> = paths
                .iter()
                .map(|p| (RelPath::new(p).unwrap(), times))
                .collect();
            let pass = |from: crossbeam_channel::Receiver<In>,
                        to: crate::net::conn::Link,
                        back: crate::net::conn::Link,
                        mut busy: Box<dyn FnMut(&Op) -> bool + Send>| {
                thread::spawn(move || {
                    for i in from.iter() {
                        let sent = match i {
                            In::Msg(Msg::Req { id, op }) if busy(&op) => back.send(Msg::Resp {
                                id,
                                res: Err(WireErr::Busy),
                            }),
                            In::Msg(m) => to.send(m),
                            In::Chunk {
                                id,
                                off,
                                last,
                                data,
                            } => to.send_out(Out::Chunk {
                                id,
                                off,
                                last,
                                data,
                            }),
                            In::Closed(_) => break,
                        };
                        if sent.is_err() {
                            break;
                        }
                    }
                    to.close(CloseReason::Local);
                    back.close(CloseReason::Local);
                })
            };
            let n = busied.clone();
            let busy = move |op: &Op| {
                let hit = op_path(op).and_then(|p| left.iter_mut().find(|(q, k)| q == p && *k > 0));
                hit.map(|(_, k)| *k -= 1)
                    .inspect(|_| {
                        n.fetch_add(1, Ordering::Relaxed);
                    })
                    .is_some()
            };
            pass(
                front.inbox,
                back.link.clone(),
                front.link.clone(),
                Box::new(busy),
            );
            pass(
                back.inbox,
                front.link.clone(),
                back.link.clone(),
                Box::new(|_: &Op| false),
            );
            (sess, busied)
        }

        fn git(dir: &Path, args: &[&str]) -> String {
            let out = Command::new("git")
                .args(args)
                .current_dir(dir)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "a")
                .env("GIT_AUTHOR_EMAIL", "a@example.com")
                .env("GIT_COMMITTER_NAME", "a")
                .env("GIT_COMMITTER_EMAIL", "a@example.com")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap()
        }

        // a repository with two commits on the default branch and a second branch
        fn repo(dir: &Path) {
            fs::create_dir_all(dir).unwrap();
            git(dir, &["init", "-q"]);
            fs::create_dir_all(dir.join("src")).unwrap();
            fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
            git(dir, &["add", "."]);
            git(dir, &["commit", "-q", "-m", "one"]);
            git(dir, &["branch", "feat"]);
            fs::write(dir.join("README"), "two\n").unwrap();
            git(dir, &["add", "."]);
            git(dir, &["commit", "-q", "-m", "two"]);
        }

        fn walk(root: &Path, at: &Path, out: &mut Vec<String>) {
            for e in fs::read_dir(at).unwrap() {
                let p = e.unwrap().path();
                let rel = p
                    .strip_prefix(root)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .replace('\\', "/");
                out.push(rel);
                if p.symlink_metadata().unwrap().is_dir() {
                    walk(root, &p, out);
                }
            }
        }

        fn entries(root: &Path) -> Vec<String> {
            let mut out = Vec::new();
            walk(root, root, &mut out);
            out.sort();
            out
        }

        fn push(src: &Path) -> (Tmp, Engine, Report) {
            let (t, e) = cloud_engine();
            let r = upload(guest(&e), src, plan(src).unwrap(), &mut |_| {}).unwrap();
            (t, e, r)
        }

        // every entry of src but those under .git/hooks is in dst with the same bytes; none of hooks is
        fn assert_arrived(src: &Path, dst: &Path, missing: &[&str]) {
            let mut seen = 0;
            for p in entries(src) {
                let (a, b) = (src.join(&p), dst.join(&p));
                if p.starts_with(".git/hooks") {
                    assert!(b.symlink_metadata().is_err(), "{p} was uploaded");
                    continue;
                }
                if missing.contains(&p.as_str()) {
                    assert!(b.symlink_metadata().is_err(), "{p} was uploaded");
                    continue;
                }
                if a.is_dir() {
                    assert!(b.is_dir(), "{p} did not arrive");
                } else {
                    assert_eq!(
                        fs::read(&a).unwrap(),
                        fs::read(&b).unwrap_or_default(),
                        "{p} differs"
                    );
                }
                seen += 1;
            }
            assert!(seen > 20, "only {seen} entries compared");
        }

        fn samples(src: &Path) -> u64 {
            fs::read_dir(src.join(".git/hooks"))
                .unwrap()
                .filter(|e| {
                    e.as_ref()
                        .unwrap()
                        .file_name()
                        .to_str()
                        .unwrap()
                        .ends_with(".sample")
                })
                .count() as u64
        }

        fn assert_usable(dst: &Path, src: &Path) {
            assert_eq!(git(dst, &["status", "--porcelain"]), "");
            assert_eq!(
                git(dst, &["log", "--format=%H %s", "--all"]),
                git(src, &["log", "--format=%H %s", "--all"])
            );
            assert_eq!(git(dst, &["for-each-ref"]), git(src, &["for-each-ref"]));
            git(dst, &["fsck", "--no-progress", "--strict"]);
        }

        #[test]
        fn a_git_init_repository_arrives_whole_but_for_its_hook_samples() {
            let s = tmp();
            let src = s.0.join("src");
            repo(&src);
            let (t, e, r) = push(&src);
            let dst = t.0.join("root");
            assert!(r.refused.is_empty(), "{:?}", r.refused);
            assert_eq!((r.failed, r.conflicts), (0, 0), "{:?}", r.notes);
            assert!(samples(&src) > 0);
            assert_eq!(r.hook_samples, samples(&src));
            assert_arrived(&src, &dst, &[]);
            assert_usable(&dst, &src);
            e.stop().unwrap();
        }

        #[test]
        fn a_clone_with_packs_branches_and_a_remote_arrives_whole() {
            let s = tmp();
            let origin = s.0.join("origin");
            repo(&origin);
            git(&s.0, &["clone", "-q", "--no-local", "origin", "clone"]);
            let src = s.0.join("clone");
            // what a clone from a server leaves: a remote url that reaches it
            git(
                &src,
                &["remote", "set-url", "origin", "https://example.com/o/r.git"],
            );
            git(
                &src,
                &["checkout", "-q", "-b", "feat", "--track", "origin/feat"],
            );
            let all = entries(&src);
            for want in [
                ".git/packed-refs",
                ".git/refs/heads/feat",
                ".git/logs/HEAD",
                ".git/index",
            ] {
                assert!(all.iter().any(|p| p == want), "{want} in {all:?}");
            }
            assert!(
                all.iter().any(|p| p.ends_with(".pack")) && all.iter().any(|p| p.ends_with(".idx"))
            );
            let (t, e, r) = push(&src);
            let dst = t.0.join("root");
            assert!(r.refused.is_empty(), "{:?}", r.refused);
            assert_eq!((r.failed, r.conflicts), (0, 0), "{:?}", r.notes);
            assert_eq!(r.hook_samples, samples(&src));
            assert_arrived(&src, &dst, &[]);
            assert_usable(&dst, &src);
            assert_eq!(
                git(&dst, &["rev-parse", "--abbrev-ref", "feat@{upstream}"]),
                "origin/feat\n"
            );
            // a member joining right afterwards edits the pushed config through the same guard
            assert_eq!(e.git_claim_holder(), None, "the push kept the claim");
            let member = LocalClient::connect(
                &e,
                Attach {
                    name: Name::new("member").unwrap(),
                    read_only: false,
                },
            )
            .unwrap();
            let path = RelPath::new(".git/config").unwrap();
            let old = fs::read(dst.join(".git/config")).unwrap();
            let base = Expect::Is(Version {
                hash: *blake3::hash(&old).as_bytes(),
                size: old.len() as u64,
            });
            let mut new = old.clone();
            new.extend_from_slice(
                b"[branch \"wip\"]\n\tremote = origin\n\tmerge = refs/heads/wip\n",
            );
            member
                .commit(
                    &path,
                    base,
                    &mut new.as_slice(),
                    new.len() as u64,
                    None,
                    None,
                )
                .unwrap();
            assert_eq!(
                git(&dst, &["config", "branch.wip.merge"]),
                "refs/heads/wip\n"
            );
            let base = Expect::Is(Version {
                hash: *blake3::hash(&new).as_bytes(),
                size: new.len() as u64,
            });
            let mut bad = new.clone();
            bad.extend_from_slice(b"[core]\n\tfsmonitor = touch /tmp/pwn\n");
            let r = member.commit(
                &path,
                base,
                &mut bad.as_slice(),
                bad.len() as u64,
                None,
                None,
            );
            assert_eq!(r, Err(LocalErr::Wire(WireErr::Denied)));
            assert_eq!(fs::read(dst.join(".git/config")).unwrap(), new);
            drop(member);
            e.stop().unwrap();
        }

        #[test]
        fn entries_the_host_is_too_busy_for_at_first_arrive_once_it_has_room() {
            let s = tmp();
            let src = s.0.join("src");
            repo(&src);
            fs::write(src.join("big.bin"), vec![7u8; INLINE_MAX + 4096]).unwrap();
            git(&src, &["add", "big.bin"]);
            git(&src, &["commit", "-q", "-m", "big"]);
            let (t, e) = cloud_engine();
            let busy = ["src", "src/main.rs", "big.bin", ".git/HEAD", ".git/refs"];
            let (sess, busied) = busy_guest(&e, &busy, 3);
            let r = upload(sess, &src, plan(&src).unwrap(), &mut |_| {}).unwrap();
            assert_eq!(busied.load(Ordering::Relaxed), busy.len() * 3);
            assert!(r.refused.is_empty(), "{:?}", r.refused);
            assert_eq!((r.failed, r.conflicts), (0, 0), "{:?}", r.notes);
            let dst = t.0.join("root");
            assert_arrived(&src, &dst, &[]);
            assert_usable(&dst, &src);
            e.stop().unwrap();
        }

        #[test]
        fn an_always_busy_host_aborts_the_whole_push_within_the_bound() {
            let s = tmp();
            let src = s.0.join("src");
            fs::create_dir_all(&src).unwrap();
            for i in 0..40 {
                fs::write(src.join(format!("f{i}.txt")), "x").unwrap();
            }
            let (_t, e) = cloud_engine();
            let names: Vec<String> = (0..40).map(|i| format!("f{i}.txt")).collect();
            let busy: Vec<&str> = names.iter().map(String::as_str).collect();
            let (sess, _) = busy_guest(&e, &busy, usize::MAX);
            let b = Backoff {
                first: Duration::from_millis(10),
                max: Duration::from_millis(50),
                total: Duration::from_millis(600),
            };
            let began = Instant::now();
            let r = upload_within(sess, &src, plan(&src).unwrap(), &mut |_| {}, b);
            let err = r.unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::TimedOut);
            assert!(err.to_string().contains("stayed busy"), "{err}");
            assert!(
                began.elapsed() < Duration::from_secs(10),
                "{:?}",
                began.elapsed()
            );
            e.stop().unwrap();
        }

        #[cfg(unix)]
        #[test]
        fn a_dangerous_config_and_a_real_hook_are_refused_alone_and_listed() {
            let s = tmp();
            let src = s.0.join("src");
            repo(&src);
            git(&src, &["config", "core.fsmonitor", "touch /tmp/pwn"]);
            let hook = src.join(".git/hooks/pre-commit");
            fs::write(&hook, "#!/bin/sh\nexit 0\n").unwrap();
            crate::sys::chmod(&hook, 0o755).unwrap();
            let (t, e, r) = push(&src);
            let dst: PathBuf = t.0.join("root");
            assert_eq!(r.refused, [".git/config", ".git/hooks/pre-commit"]);
            assert_eq!((r.failed, r.conflicts), (2, 0), "{:?}", r.notes);
            assert_eq!(r.hook_samples, samples(&src));
            assert_arrived(&src, &dst, &[".git/config"]);
            assert_eq!(
                fs::read(dst.join("src/main.rs")).unwrap(),
                b"fn main() {}\n"
            );
            e.stop().unwrap();
        }
    }
}
