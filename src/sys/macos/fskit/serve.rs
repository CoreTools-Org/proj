// the native session: one reader decoding requests, a small worker pool answering them in any order, and the directory listing adapter

use super::wire::{self, Call, DirEntry, DirPage, Header, ProtoError, Reader, Stamp, valid};
use crate::sys::{
    lock,
    macos::fuse3::{
        BsdFileFlags, FileHandle, Filesystem, INodeNo, KernelConfig, LockOwner, OpenFlags, Owner,
        RenameFlags, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyDirectoryPlus,
        ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, Request, TimeOrNow, WriteFlags,
    },
};
use crossbeam_channel::bounded;
use std::{
    cell::Cell,
    collections::HashMap,
    ffi::OsStr,
    fmt,
    io::{self, Write},
    net::Shutdown,
    os::unix::{ffi::OsStrExt, net::UnixStream},
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
    sync::{
        Arc, Condvar, Mutex, RwLock, RwLockReadGuard,
        atomic::{AtomicU32, AtomicU64, Ordering::Relaxed},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const WORKERS: usize = 8;
const QUEUE: usize = 256;
const DIR_PAGE_BYTES: usize = 256 << 10;
// an unfinished listing may be consumed slowly from the module's page cache, so it outlives a quiet spell by a lot
const CURSOR_IDLE: Duration = Duration::from_secs(600);
// how long a finished listing still answers requests at its end
const FINISHED_KEEP: Duration = Duration::from_secs(30);
// the module's directory verifier for "no listing yet"; never handed out as a cursor id
const RESERVED_CURSOR: u64 = u64::MAX;
const SWEEP_EVERY: Duration = Duration::from_secs(5);
const MAX_WRITE: u32 = 1 << 20;
// a notification waits this long for the module to apply it, like libfuse waiting on the kernel
const NOTIFY_WAIT: Duration = Duration::from_secs(5);

thread_local! {
    static WORKER: Cell<bool> = const { Cell::new(false) };
}

// a worker answers the module, which may need that very answer before it can apply a notification
fn mark_worker() {
    WORKER.with(|w| w.set(true));
}

// serialises response and notification frames onto the socket; a failed write closes it so the reader ends too
pub struct Writer {
    stream: Mutex<Option<UnixStream>>,
    acks: Mutex<HashMap<u32, SyncSender<i32>>>,
    seq: AtomicU32,
}

impl Writer {
    pub(crate) fn new(stream: UnixStream) -> Arc<Writer> {
        Writer::with(Some(stream))
    }

    fn with(stream: Option<UnixStream>) -> Arc<Writer> {
        Arc::new(Writer {
            stream: Mutex::new(stream),
            acks: Mutex::new(HashMap::new()),
            seq: AtomicU32::new(1),
        })
    }

    pub fn send(&self, id: u32, errno: i32, body: &[u8]) {
        let frame = if body.len() + 8 > wire::MAX_FRAME as usize {
            wire::response_frame(id, libc::EIO, &[])
        } else {
            wire::response_frame(id, errno, body)
        };
        let mut g = lock(&self.stream);
        let Some(s) = g.as_mut() else {
            return;
        };
        if s.write_all(&frame).is_err() {
            let _ = s.shutdown(Shutdown::Both);
            *g = None;
        }
    }

    // a writer for a session that is already gone, so every notification is enotconn
    pub fn closed() -> Arc<Writer> {
        Writer::with(None)
    }

    // sends one notification built around its sequence number and waits until the module has applied it, except on a worker, which must not wait on the module; enotconn once the session has ended, like libfuse
    pub fn notify(&self, frame: impl FnOnce(u32) -> Vec<u8>) -> io::Result<()> {
        let seq = self.seq.fetch_add(1, Relaxed);
        let wait = !WORKER.with(Cell::get);
        let (tx, rx) = mpsc::sync_channel(1);
        if wait {
            lock(&self.acks).insert(seq, tx);
        }
        let sent = {
            let mut g = lock(&self.stream);
            match g.as_mut().map(|s| s.write_all(&frame(seq))) {
                Some(Ok(())) => true,
                Some(Err(_)) => {
                    if let Some(s) = g.take() {
                        let _ = s.shutdown(Shutdown::Both);
                    }
                    false
                }
                None => false,
            }
        };
        if !sent {
            lock(&self.acks).remove(&seq);
            return Err(io::Error::from_raw_os_error(libc::ENOTCONN));
        }
        if !wait {
            return Ok(());
        }
        let got = rx.recv_timeout(NOTIFY_WAIT);
        lock(&self.acks).remove(&seq);
        match got {
            Ok(0) => Ok(()),
            Ok(e) => Err(io::Error::from_raw_os_error(e)),
            Err(RecvTimeoutError::Timeout) => Err(io::Error::from_raw_os_error(libc::ETIMEDOUT)),
            Err(RecvTimeoutError::Disconnected) => {
                Err(io::Error::from_raw_os_error(libc::ENOTCONN))
            }
        }
    }

    pub fn acked(&self, seq: u32, errno: i32) {
        if let Some(tx) = lock(&self.acks).remove(&seq) {
            let _ = tx.try_send(errno);
        }
    }

    fn close(&self) {
        if let Some(s) = lock(&self.stream).take() {
            let _ = s.shutdown(Shutdown::Both);
        }
        lock(&self.acks).clear();
    }
}

#[derive(Debug)]
pub enum Outcome {
    Body(Vec<u8>),
    Dir(DirPage),
    Err(i32),
}

enum Sink {
    Stream(Arc<Writer>),
    Slot(SyncSender<Outcome>),
}

// where one request's answer goes: the socket, or a waiting adapter inside the session
pub struct Responder {
    id: u32,
    sink: Sink,
}

impl fmt::Debug for Responder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Responder({})", self.id)
    }
}

impl Responder {
    fn stream(id: u32, writer: Arc<Writer>) -> Responder {
        Responder {
            id,
            sink: Sink::Stream(writer),
        }
    }

    pub fn slot() -> (Responder, Receiver<Outcome>) {
        let (tx, rx) = mpsc::sync_channel(1);
        (
            Responder {
                id: 0,
                sink: Sink::Slot(tx),
            },
            rx,
        )
    }

    pub fn ok(self, body: Vec<u8>) {
        self.finish(Outcome::Body(body));
    }

    pub fn err(self, errno: i32) {
        self.finish(Outcome::Err(errno));
    }

    pub fn dir(self, page: DirPage) {
        self.finish(Outcome::Dir(page));
    }

    fn finish(self, out: Outcome) {
        match self.sink {
            Sink::Stream(w) => match out {
                Outcome::Body(b) => w.send(self.id, 0, &b),
                Outcome::Err(e) => w.send(self.id, e, &[]),
                Outcome::Dir(_) => w.send(self.id, libc::EIO, &[]),
            },
            Sink::Slot(tx) => {
                let _ = tx.send(out);
            }
        }
    }
}

// one open directory listing: the filesystem's handle, kept between the appex's paged requests
struct Cursor {
    ino: u64,
    fh: u64,
    opened: bool,
    rq: Request,
    last: Mutex<Instant>,
    // set once the handle is released, so no later request can use it
    retired: Mutex<bool>,
}

// a listing that reached its end: where it ended and for whom, until the window closes
struct Finished {
    ino: u64,
    end: u64,
    at: Instant,
}

#[derive(Default)]
struct Cursors {
    table: Mutex<HashMap<u64, Arc<Cursor>>>,
    finished: Mutex<HashMap<u64, Finished>>,
    next: AtomicU64,
}

impl Cursors {
    fn insert(&self, c: Cursor) -> (u64, Arc<Cursor>) {
        let mut id = self.next.fetch_add(1, Relaxed) + 1;
        if id == RESERVED_CURSOR {
            id = self.next.fetch_add(1, Relaxed) + 1;
        }
        let c = Arc::new(c);
        lock(&self.table).insert(id, Arc::clone(&c));
        (id, c)
    }

    fn get(&self, id: u64) -> Option<Arc<Cursor>> {
        lock(&self.table).get(&id).cloned()
    }

    fn remove(&self, id: u64) -> Option<Arc<Cursor>> {
        lock(&self.table).remove(&id)
    }

    // moves a listing to the finished set before leaving the table, so no request sees it in neither
    fn finish(&self, id: u64, ino: u64, end: u64) {
        lock(&self.finished).insert(
            id,
            Finished {
                ino,
                end,
                at: Instant::now(),
            },
        );
        lock(&self.table).remove(&id);
    }

    fn finished_end(&self, id: u64, ino: u64) -> Option<u64> {
        lock(&self.finished)
            .get(&id)
            .filter(|f| f.ino == ino)
            .map(|f| f.end)
    }

    fn forget_finished(&self, id: u64) {
        lock(&self.finished).remove(&id);
    }

    fn expire_finished(&self, now: Instant) {
        lock(&self.finished).retain(|_, f| now.saturating_duration_since(f.at) <= FINISHED_KEEP);
    }

    fn drain(&self) -> Vec<Arc<Cursor>> {
        lock(&self.finished).clear();
        lock(&self.table).drain().map(|(_, c)| c).collect()
    }

    fn take_idle(&self, now: Instant) -> Vec<Arc<Cursor>> {
        let mut t = lock(&self.table);
        let idle: Vec<u64> = t
            .iter()
            .filter(|(_, c)| now.saturating_duration_since(*lock(&c.last)) > CURSOR_IDLE)
            .map(|(id, _)| *id)
            .collect();
        idle.iter().filter_map(|id| t.remove(id)).collect()
    }
}

// releases the listing's handle, once, whoever gets there first
fn retire<F: Filesystem>(fs: &F, cur: &Cursor, retired: &mut bool) {
    if std::mem::replace(retired, true) || !cur.opened {
        return;
    }
    let (res, rx) = Responder::slot();
    fs.releasedir(
        &cur.rq,
        INodeNo(cur.ino),
        FileHandle(cur.fh),
        OpenFlags(libc::O_RDONLY),
        ReplyEmpty::native(res),
    );
    let _ = rx.recv();
}

// a filesystem that does not implement opendir answers ENOSYS and then takes handle 0
fn open_dir<F: Filesystem>(fs: &F, rq: &Request, ino: u64) -> Result<(u64, bool), i32> {
    let (res, rx) = Responder::slot();
    fs.opendir(
        rq,
        INodeNo(ino),
        OpenFlags(libc::O_RDONLY),
        ReplyOpen::native(res),
    );
    match rx.recv() {
        Ok(Outcome::Body(b)) => Reader::new(&b)
            .u64()
            .map(|fh| (fh, true))
            .map_err(|_| libc::EIO),
        Ok(Outcome::Err(e)) if e == libc::ENOSYS => Ok((0, false)),
        Ok(Outcome::Err(e)) => Err(e),
        _ => Err(libc::EIO),
    }
}

fn fetch_page<F: Filesystem>(
    fs: &F,
    rq: &Request,
    ino: u64,
    fh: u64,
    offset: u64,
    plus: bool,
) -> Result<DirPage, i32> {
    let (res, rx) = Responder::slot();
    if plus {
        fs.readdirplus(
            rq,
            INodeNo(ino),
            FileHandle(fh),
            offset,
            ReplyDirectoryPlus::native(res, DIR_PAGE_BYTES),
        );
    } else {
        fs.readdir(
            rq,
            INodeNo(ino),
            FileHandle(fh),
            offset,
            ReplyDirectory::native(res, DIR_PAGE_BYTES),
        );
    }
    match rx.recv() {
        Ok(Outcome::Dir(p)) => Ok(p),
        Ok(Outcome::Err(e)) => Err(e),
        _ => Err(libc::EIO),
    }
}

// entries the appex can use, and whether the listing is complete; "." and ".." are never sent and each readdirplus entry's lookup is forgotten at once
fn read_listing<F: Filesystem>(
    fs: &F,
    rq: &Request,
    ino: u64,
    fh: u64,
    offset: u64,
    plus: bool,
) -> Result<(Vec<DirEntry>, bool), i32> {
    let mut entries = Vec::new();
    let mut at = offset;
    loop {
        let page = fetch_page(fs, rq, ino, fh, at, plus)?;
        let eof = !page.full;
        let last = page.entries.last().map(|e| e.next);
        for e in page.entries {
            let dots = e.is_dots();
            if plus && !dots {
                fs.forget(rq, INodeNo(e.ino), 1);
            }
            if !dots {
                entries.push(e);
            }
        }
        if eof || !entries.is_empty() {
            return Ok((entries, eof));
        }
        match last {
            Some(next) if next != at => at = next,
            _ => return Ok((entries, true)),
        }
    }
}

struct Job {
    head: Header,
    call: Call,
}

pub struct Core<F> {
    fs: RwLock<F>,
    writer: Arc<Writer>,
    cursors: Cursors,
    init: Mutex<Option<u32>>,
}

fn os(b: &[u8]) -> &OsStr {
    OsStr::from_bytes(b)
}

fn fh_opt(fh: u64) -> Option<FileHandle> {
    (fh != 0).then_some(FileHandle(fh))
}

fn time_of(s: Stamp) -> Option<TimeOrNow> {
    match s {
        Stamp::Unset => None,
        Stamp::At(t) => Some(TimeOrNow::SpecificTime(t)),
        Stamp::Now => Some(TimeOrNow::Now),
    }
}

impl<F: Filesystem> Core<F> {
    pub fn new(fs: F, stream: UnixStream) -> Core<F> {
        Core {
            fs: RwLock::new(fs),
            writer: Writer::new(stream),
            cursors: Cursors::default(),
            init: Mutex::new(None),
        }
    }

    fn fs(&self) -> RwLockReadGuard<'_, F> {
        self.fs.read().unwrap_or_else(|e| e.into_inner())
    }

    fn init(&self, rq: &Request, res: Responder) {
        let mut slot = lock(&self.init);
        let reply = |max: u32| max.to_le_bytes().to_vec();
        if let Some(max) = *slot {
            return res.ok(reply(max));
        }
        let mut fs = self.fs.write().unwrap_or_else(|e| e.into_inner());
        let mut cfg = KernelConfig::native(MAX_WRITE);
        match fs.init(rq, &mut cfg) {
            Ok(()) => {
                *slot = Some(cfg.max_write());
                res.ok(reply(cfg.max_write()));
            }
            Err(e) => res.err(e.raw_os_error().filter(|c| *c > 0).unwrap_or(libc::EIO)),
        }
    }

    pub fn handle(&self, head: Header, call: Call) {
        let res = Responder::stream(head.id, Arc::clone(&self.writer));
        let umask = match &call {
            Call::Mkdir { umask, .. } | Call::Create { umask, .. } => *umask,
            _ => 0,
        };
        let rq = Request::new(head.uid, head.gid, 0, umask);
        let owner = Owner {
            uid: head.uid,
            gid: head.gid,
        };
        if let Call::Init = call {
            return self.init(&rq, res);
        }
        let fs = self.fs();
        match call {
            Call::Init | Call::Destroy => res.ok(Vec::new()),
            Call::Lookup { parent, name } => {
                fs.lookup(&rq, INodeNo(parent), os(&name), ReplyEntry::native(res));
            }
            Call::Forget { ino, nlookup } => fs.forget(&rq, INodeNo(ino), nlookup),
            Call::Notified { seq, errno } => self.writer.acked(seq, errno),
            Call::Getattr { ino, fh } => {
                fs.getattr(&rq, INodeNo(ino), fh_opt(fh), ReplyAttr::native(res));
            }
            Call::Setattr(s) => fs.setattr(
                &rq,
                INodeNo(s.ino),
                (s.valid & valid::MODE != 0).then_some(s.mode),
                (s.valid & valid::UID != 0).then_some(s.uid),
                (s.valid & valid::GID != 0).then_some(s.gid),
                (s.valid & valid::SIZE != 0).then_some(s.size),
                time_of(s.atime),
                time_of(s.mtime),
                None,
                fh_opt(s.fh),
                (s.valid & valid::CRTIME != 0).then_some(s.crtime),
                None,
                None,
                (s.valid & valid::FLAGS != 0).then(|| BsdFileFlags::from_bits_retain(s.flags)),
                false,
                ReplyAttr::native(res),
            ),
            Call::Readlink { ino } => fs.readlink(&rq, INodeNo(ino), ReplyData::native(res)),
            Call::Mkdir {
                parent,
                name,
                mode,
                umask,
            } => fs.mkdir(
                &rq,
                INodeNo(parent),
                os(&name),
                mode,
                umask,
                owner,
                ReplyEntry::native(res),
            ),
            Call::Unlink { parent, name } => {
                fs.unlink(&rq, INodeNo(parent), os(&name), ReplyEmpty::native(res));
            }
            Call::Rmdir { parent, name } => {
                fs.rmdir(&rq, INodeNo(parent), os(&name), ReplyEmpty::native(res));
            }
            Call::Symlink {
                parent,
                name,
                target,
            } => fs.symlink(
                &rq,
                INodeNo(parent),
                os(&name),
                Path::new(os(&target)),
                owner,
                ReplyEntry::native(res),
            ),
            Call::Rename {
                parent,
                name,
                newparent,
                newname,
                flags,
            } => fs.rename(
                &rq,
                INodeNo(parent),
                os(&name),
                INodeNo(newparent),
                os(&newname),
                RenameFlags::from_bits_retain(flags) & !RenameFlags::RENAME_WHITEOUT,
                None,
                ReplyEmpty::native(res),
            ),
            Call::Link {
                ino,
                newparent,
                newname,
            } => fs.link(
                &rq,
                INodeNo(ino),
                INodeNo(newparent),
                os(&newname),
                ReplyEntry::native(res),
            ),
            Call::Open { ino, flags } => fs.open(
                &rq,
                INodeNo(ino),
                OpenFlags(flags),
                false,
                ReplyOpen::native(res),
            ),
            Call::Read {
                ino,
                fh,
                offset,
                size,
            } => fs.read(
                &rq,
                INodeNo(ino),
                FileHandle(fh),
                offset,
                size,
                OpenFlags(libc::O_RDONLY),
                None,
                ReplyData::native(res),
            ),
            Call::Write {
                ino,
                fh,
                offset,
                data,
            } => fs.write(
                &rq,
                INodeNo(ino),
                FileHandle(fh),
                offset,
                &data,
                WriteFlags::empty(),
                OpenFlags(libc::O_WRONLY),
                None,
                ReplyWrite::native(res),
            ),
            Call::Flush { ino, fh } => fs.flush(
                &rq,
                INodeNo(ino),
                FileHandle(fh),
                LockOwner(0),
                ReplyEmpty::native(res),
            ),
            Call::Release { ino, fh, flags } => fs.release(
                &rq,
                INodeNo(ino),
                FileHandle(fh),
                OpenFlags(flags),
                None,
                false,
                ReplyEmpty::native(res),
            ),
            Call::Fsync { ino, fh, datasync } => fs.fsync(
                &rq,
                INodeNo(ino),
                FileHandle(fh),
                datasync,
                ReplyEmpty::native(res),
            ),
            Call::Dirlist {
                ino,
                cursor,
                offset,
                plus,
            } => self.dirlist(&fs, &rq, (ino, cursor, offset, plus), res),
            Call::Dirdone { ino, cursor } => {
                if let Some(cur) = self.cursors.get(cursor).filter(|c| c.ino == ino) {
                    self.cursors.remove(cursor);
                    retire(&*fs, &cur, &mut lock(&cur.retired));
                }
                self.cursors.forget_finished(cursor);
                res.ok(Vec::new());
            }
            Call::Statfs { ino } => fs.statfs(&rq, INodeNo(ino), ReplyStatfs::native(res)),
            Call::Create {
                parent,
                name,
                mode,
                umask,
                flags,
            } => fs.create(
                &rq,
                INodeNo(parent),
                os(&name),
                mode,
                umask,
                flags,
                false,
                owner,
                ReplyCreate::native(res),
            ),
            Call::Fallocate {
                ino,
                fh,
                offset,
                length,
                mode,
            } => fs.fallocate(
                &rq,
                INodeNo(ino),
                FileHandle(fh),
                offset,
                length,
                mode,
                ReplyEmpty::native(res),
            ),
        }
    }

    // (ino, cursor, offset, plus) of one DIRLIST
    fn dirlist(&self, fs: &F, rq: &Request, args: (u64, u64, u64, bool), res: Responder) {
        let (ino, cursor, offset, plus) = args;
        let (id, cur) = if cursor == 0 {
            match open_dir(fs, rq, ino) {
                Ok((fh, opened)) => self.cursors.insert(Cursor {
                    ino,
                    fh,
                    opened,
                    rq: *rq,
                    last: Mutex::new(Instant::now()),
                    retired: Mutex::new(false),
                }),
                Err(e) => return res.err(e),
            }
        } else {
            match self.cursors.get(cursor) {
                Some(c) if c.ino == ino => (cursor, c),
                _ => return self.past_end(cursor, ino, offset, res),
            }
        };
        let mut retired = lock(&cur.retired);
        if *retired {
            drop(retired);
            return self.past_end(cursor, ino, offset, res);
        }
        *lock(&cur.last) = Instant::now();
        match read_listing(fs, rq, ino, cur.fh, offset, plus) {
            Err(e) => {
                self.cursors.remove(id);
                retire(fs, &cur, &mut retired);
                res.err(e);
            }
            Ok((entries, eof)) => {
                let mut body = Vec::new();
                wire::put_dirlist(&mut body, id, eof, &entries);
                if eof {
                    let end = entries.last().map_or(offset, |e| e.next);
                    self.cursors.finish(id, ino, end);
                    retire(fs, &cur, &mut retired);
                }
                res.ok(body);
            }
        }
    }

    // a listing that already finished answers a request at or after its end with an empty last page; anything earlier needs a fresh listing
    fn past_end(&self, cursor: u64, ino: u64, offset: u64, res: Responder) {
        match self.cursors.finished_end(cursor, ino) {
            Some(end) if offset >= end => {
                let mut body = Vec::new();
                wire::put_dirlist(&mut body, cursor, true, &[]);
                res.ok(body);
            }
            _ => res.err(libc::ESTALE),
        }
    }

    // releases the listings nobody has asked for in a while
    pub fn sweep(&self, now: Instant) {
        self.cursors.expire_finished(now);
        let idle = self.cursors.take_idle(now);
        if idle.is_empty() {
            return;
        }
        let fs = self.fs();
        for cur in idle {
            retire(&*fs, &cur, &mut lock(&cur.retired));
        }
    }

    fn finish(&self, destroy_id: Option<u32>) {
        {
            let fs = self.fs();
            for cur in self.cursors.drain() {
                retire(&*fs, &cur, &mut lock(&cur.retired));
            }
        }
        self.fs.write().unwrap_or_else(|e| e.into_inner()).destroy();
        if let Some(id) = destroy_id {
            self.writer.send(id, 0, &[]);
        }
        self.writer.close();
    }
}

#[derive(Default)]
struct Done {
    flag: Mutex<bool>,
    cv: Condvar,
}

impl Done {
    fn set(&self) {
        *lock(&self.flag) = true;
        self.cv.notify_all();
    }
}

// the handle to a running session
pub struct Serving {
    done: Arc<Done>,
    sock: UnixStream,
    writer: Arc<Writer>,
    thread: Option<JoinHandle<()>>,
}

impl fmt::Debug for Serving {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Serving")
    }
}

impl Serving {
    // serves fs over the socket until the peer closes it or sends DESTROY
    pub fn start<F: Filesystem>(fs: F, stream: UnixStream) -> io::Result<Serving> {
        let reader = stream.try_clone()?;
        let sock = stream.try_clone()?;
        let core = Arc::new(Core::new(fs, stream));
        let writer = Arc::clone(&core.writer);
        let done = Arc::new(Done::default());
        let finished = Arc::clone(&done);
        let thread = thread::Builder::new()
            .name("proj-fskit".to_owned())
            .spawn(move || {
                run(&core, reader);
                finished.set();
            })?;
        Ok(Serving {
            done,
            sock,
            writer,
            thread: Some(thread),
        })
    }

    // the channel cache notifications travel on, shared with the responses
    pub fn writer(&self) -> Arc<Writer> {
        Arc::clone(&self.writer)
    }

    pub fn wait_done(&self, timeout: Duration) -> bool {
        let g = lock(&self.done.flag);
        let (g, _) = self
            .done
            .cv
            .wait_timeout_while(g, timeout, |d| !*d)
            .unwrap_or_else(|e| e.into_inner());
        *g
    }

    // ends the session by closing the socket under its reader
    pub fn stop(&self) {
        let _ = self.sock.shutdown(Shutdown::Both);
    }

    pub fn join(mut self) {
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run<F: Filesystem>(core: &Arc<Core<F>>, mut reader: UnixStream) {
    let (tx, rx) = bounded::<Job>(QUEUE);
    let workers: Vec<JoinHandle<()>> = (0..WORKERS)
        .filter_map(|i| {
            let core = Arc::clone(core);
            let rx = rx.clone();
            thread::Builder::new()
                .name(format!("proj-fskit-w{i}"))
                .spawn(move || {
                    mark_worker();
                    for job in rx.iter() {
                        let _ = catch_unwind(AssertUnwindSafe(|| core.handle(job.head, job.call)));
                    }
                })
                .ok()
        })
        .collect();
    drop(rx);
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let janitor = {
        let core = Arc::clone(core);
        thread::Builder::new()
            .name("proj-fskit-gc".to_owned())
            .spawn(move || {
                while let Err(RecvTimeoutError::Timeout) = stop_rx.recv_timeout(SWEEP_EVERY) {
                    core.sweep(Instant::now());
                }
            })
            .ok()
    };
    let mut destroy_id = None;
    while let Ok(Some(raw)) = wire::read_request(&mut reader) {
        match Call::decode(raw.head.op, &raw.body) {
            Ok(Call::Destroy) => {
                destroy_id = Some(raw.head.id);
                break;
            }
            // acknowledged on the reader so a pool of workers waiting on notifications cannot starve it
            Ok(Call::Notified { seq, errno }) => core.writer.acked(seq, errno),
            Ok(call) => {
                if tx
                    .send(Job {
                        head: raw.head,
                        call,
                    })
                    .is_err()
                {
                    break;
                }
            }
            Err(ProtoError::Op(_)) => core.writer.send(raw.head.id, libc::ENOSYS, &[]),
            // these two are never answered, so a bad body is only dropped
            Err(_) if matches!(raw.head.op, wire::op::FORGET | wire::op::NOTIFIED) => {}
            // the frame is already consumed, so the stream is still in step and only this request fails
            Err(_) => core.writer.send(raw.head.id, libc::EINVAL, &[]),
        }
    }
    drop(tx);
    for w in workers {
        let _ = w.join();
    }
    drop(stop_tx);
    if let Some(j) = janitor {
        let _ = j.join();
    }
    core.finish(destroy_id);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::macos::{
        fskit::wire::testkit::*,
        fuse3::{Errno, FileAttr, FileType, FopenFlags, Generation},
    };
    use std::{
        io::Read,
        sync::atomic::{AtomicU32, Ordering::SeqCst},
        time::UNIX_EPOCH,
    };

    const DIR_LEN: u64 = 3000;
    const TTL: Duration = Duration::from_secs(1);

    type Caller = (Option<u32>, Option<u32>, u32);

    #[derive(Default)]
    struct State {
        inits: AtomicU32,
        destroyed: AtomicU32,
        open_dirs: AtomicU32,
        data: Mutex<Vec<u8>>,
        lookups: Mutex<HashMap<u64, i64>>,
        forgets: Mutex<Vec<(u64, u64)>>,
        callers: Mutex<Vec<Caller>>,
        fallocs: Mutex<Vec<i32>>,
    }

    struct Fake(Arc<State>);

    fn attr(ino: u64, kind: FileType, size: u64) -> FileAttr {
        FileAttr {
            ino: INodeNo(ino),
            size,
            blocks: 0,
            atime: UNIX_EPOCH,
            mtime: UNIX_EPOCH,
            ctime: UNIX_EPOCH,
            crtime: UNIX_EPOCH,
            kind,
            perm: 0o644,
            nlink: 1,
            uid: 501,
            gid: 20,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    impl State {
        fn count(&self, ino: u64) {
            *lock(&self.lookups).entry(ino).or_default() += 1;
        }

        fn forgot(&self, ino: u64, n: u64) {
            *lock(&self.lookups).entry(ino).or_default() -= n as i64;
        }

        fn live_lookups(&self) -> i64 {
            lock(&self.lookups).values().sum()
        }
    }

    impl Filesystem for Fake {
        fn init(&mut self, _req: &Request, cfg: &mut KernelConfig) -> io::Result<()> {
            self.0.inits.fetch_add(1, SeqCst);
            cfg.set_max_write(1 << 19)
                .map_err(|_| io::Error::other("max_write"))?;
            Ok(())
        }

        fn destroy(&mut self) {
            self.0.destroyed.fetch_add(1, SeqCst);
        }

        fn lookup(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
            lock(&self.0.callers).push((req.uid(), req.gid(), req.pid()));
            match (parent.0, name.to_str().unwrap_or("")) {
                (1, "a.txt") => {
                    self.0.count(2);
                    let n = lock(&self.0.data).len() as u64;
                    reply.entry(&TTL, &attr(2, FileType::RegularFile, n), Generation(3));
                }
                (1, "slow") => {
                    thread::sleep(Duration::from_millis(300));
                    self.0.count(8);
                    reply.entry(&TTL, &attr(8, FileType::RegularFile, 0), Generation(0));
                }
                (1, "drop") => drop(reply),
                _ => reply.error(Errno::ENOENT),
            }
        }

        fn forget(&self, _req: &Request, ino: INodeNo, nlookup: u64) {
            lock(&self.0.forgets).push((ino.0, nlookup));
            self.0.forgot(ino.0, nlookup);
        }

        fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
            match ino.0 {
                1 => reply.attr(&TTL, &attr(1, FileType::Directory, 0)),
                2 => {
                    let n = lock(&self.0.data).len() as u64;
                    reply.attr(&TTL, &attr(2, FileType::RegularFile, n));
                }
                _ => reply.error(Errno::ENOENT),
            }
        }

        fn open(
            &self,
            _req: &Request,
            _ino: INodeNo,
            _flags: crate::sys::macos::fuse3::OpenFlags,
            _kill: bool,
            reply: ReplyOpen,
        ) {
            reply.opened(FileHandle(7), FopenFlags::empty());
        }

        fn read(
            &self,
            _req: &Request,
            _ino: INodeNo,
            _fh: FileHandle,
            offset: u64,
            size: u32,
            _flags: crate::sys::macos::fuse3::OpenFlags,
            _lock: Option<LockOwner>,
            reply: ReplyData,
        ) {
            let d = lock(&self.0.data);
            let from = (offset as usize).min(d.len());
            let to = (from + size as usize).min(d.len());
            reply.data(&d[from..to]);
        }

        fn write(
            &self,
            _req: &Request,
            _ino: INodeNo,
            _fh: FileHandle,
            offset: u64,
            data: &[u8],
            _wf: WriteFlags,
            _flags: crate::sys::macos::fuse3::OpenFlags,
            _lock: Option<LockOwner>,
            reply: ReplyWrite,
        ) {
            let mut d = lock(&self.0.data);
            let end = offset as usize + data.len();
            if d.len() < end {
                d.resize(end, 0);
            }
            d[offset as usize..end].copy_from_slice(data);
            reply.written(data.len() as u32);
        }

        fn fallocate(
            &self,
            _req: &Request,
            _ino: INodeNo,
            _fh: FileHandle,
            _o: u64,
            _l: u64,
            mode: i32,
            reply: ReplyEmpty,
        ) {
            lock(&self.0.fallocs).push(mode);
            reply.ok();
        }

        fn opendir(
            &self,
            _req: &Request,
            _ino: INodeNo,
            _flags: crate::sys::macos::fuse3::OpenFlags,
            reply: ReplyOpen,
        ) {
            self.0.open_dirs.fetch_add(1, SeqCst);
            reply.opened(FileHandle(100), FopenFlags::empty());
        }

        fn releasedir(
            &self,
            _req: &Request,
            _ino: INodeNo,
            fh: FileHandle,
            _flags: crate::sys::macos::fuse3::OpenFlags,
            reply: ReplyEmpty,
        ) {
            assert_eq!(fh.0, 100);
            self.0.open_dirs.fetch_sub(1, SeqCst);
            reply.ok();
        }

        fn readdir(
            &self,
            _req: &Request,
            _ino: INodeNo,
            _fh: FileHandle,
            offset: u64,
            mut reply: ReplyDirectory,
        ) {
            for i in offset..DIR_LEN + 2 {
                let (ino, kind, name) = entry_of(i);
                if reply.add(INodeNo(ino), i + 1, kind, name) {
                    break;
                }
            }
            reply.ok();
        }

        fn readdirplus(
            &self,
            _req: &Request,
            _ino: INodeNo,
            _fh: FileHandle,
            offset: u64,
            mut reply: ReplyDirectoryPlus,
        ) {
            for i in offset..DIR_LEN + 2 {
                let (ino, kind, name) = entry_of(i);
                if reply.add(
                    INodeNo(ino),
                    i + 1,
                    &name,
                    &TTL,
                    &attr(ino, kind, 1),
                    Generation(0),
                ) {
                    break;
                }
                if i >= 2 {
                    self.0.count(ino);
                }
            }
            reply.ok();
        }
    }

    fn entry_of(i: u64) -> (u64, FileType, String) {
        match i {
            0 => (1, FileType::Directory, ".".to_owned()),
            1 => (1, FileType::Directory, "..".to_owned()),
            k => (1000 + k, FileType::RegularFile, format!("f{:04}", k - 2)),
        }
    }

    struct Client {
        sock: UnixStream,
        next: u32,
    }

    impl Client {
        fn send(&mut self, call: &Call) -> u32 {
            self.next += 1;
            self.sock
                .write_all(&call_frame(self.next, 501, 20, call))
                .unwrap();
            self.next
        }

        fn recv(&mut self) -> (u32, i32, Vec<u8>) {
            read_response(&mut self.sock).unwrap().unwrap()
        }

        fn call(&mut self, call: &Call) -> (i32, Vec<u8>) {
            let id = self.send(call);
            let (rid, errno, body) = self.recv();
            assert_eq!(rid, id);
            (errno, body)
        }
    }

    fn start() -> (Arc<State>, Client, Serving) {
        let state = Arc::new(State::default());
        let (a, b) = UnixStream::pair().unwrap();
        b.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let serving = Serving::start(Fake(Arc::clone(&state)), a).unwrap();
        (state, Client { sock: b, next: 0 }, serving)
    }

    fn lookup(name: &str) -> Call {
        Call::Lookup {
            parent: 1,
            name: name.as_bytes().to_vec(),
        }
    }

    fn dirlist(cursor: u64, offset: u64, plus: bool) -> Call {
        Call::Dirlist {
            ino: 1,
            cursor,
            offset,
            plus,
        }
    }

    #[test]
    fn init_lookup_and_getattr_carry_ids_and_caller_identity() {
        let (state, mut c, _s) = start();
        let (e, body) = c.call(&Call::Init);
        assert_eq!((e, body), (0, (1u32 << 19).to_le_bytes().to_vec()));
        assert_eq!(c.call(&Call::Init).0, 0);
        assert_eq!(state.inits.load(SeqCst), 1);

        let (e, body) = c.call(&lookup("a.txt"));
        assert_eq!(e, 0);
        let (a, attr_ttl, generation, entry_ttl) = read_entry(&mut Reader::new(&body)).unwrap();
        assert_eq!((a.ino, a.kind), (INodeNo(2), FileType::RegularFile));
        assert_eq!((attr_ttl, generation, entry_ttl), (1000, 3, 1000));
        assert_eq!(c.call(&lookup("missing")), (libc::ENOENT, Vec::new()));

        let (e, body) = c.call(&Call::Getattr { ino: 1, fh: 0 });
        assert_eq!(e, 0);
        assert_eq!(
            read_attr(&mut Reader::new(&body)).unwrap().0.kind,
            FileType::Directory
        );
        assert_eq!(c.call(&Call::Getattr { ino: 99, fh: 0 }).0, libc::ENOENT);
        assert!(
            lock(&state.callers)
                .iter()
                .all(|k| *k == (Some(501), Some(20), 0))
        );
    }

    #[test]
    fn open_read_write_and_release_move_bytes() {
        let (_state, mut c, _s) = start();
        let (e, body) = c.call(&Call::Open {
            ino: 2,
            flags: libc::O_RDWR,
        });
        assert_eq!(e, 0);
        let mut r = Reader::new(&body);
        assert_eq!((r.u64().unwrap(), r.u32().unwrap()), (7, 0));
        let write = |c: &mut Client, offset, data: &[u8]| {
            c.call(&Call::Write {
                ino: 2,
                fh: 7,
                offset,
                data: data.to_vec(),
            })
        };
        assert_eq!(
            write(&mut c, 0, b"hello world"),
            (0, 11u32.to_le_bytes().to_vec())
        );
        assert_eq!(write(&mut c, 6, b"WORLD").0, 0);
        let (e, body) = c.call(&Call::Read {
            ino: 2,
            fh: 7,
            offset: 0,
            size: 64,
        });
        assert_eq!(e, 0);
        assert_eq!(Reader::new(&body).bytes().unwrap(), b"hello WORLD");
        let (_, body) = c.call(&Call::Read {
            ino: 2,
            fh: 7,
            offset: 4,
            size: 3,
        });
        assert_eq!(Reader::new(&body).bytes().unwrap(), b"o W");
        let (_, body) = c.call(&Call::Read {
            ino: 2,
            fh: 7,
            offset: 500,
            size: 3,
        });
        assert_eq!(Reader::new(&body).bytes().unwrap(), b"");
        assert_eq!(c.call(&Call::Flush { ino: 2, fh: 7 }).0, libc::ENOSYS);
        assert_eq!(
            c.call(&Call::Release {
                ino: 2,
                fh: 7,
                flags: 0
            }),
            (0, Vec::new())
        );
    }

    #[test]
    fn fallocate_modes_reach_the_filesystem_unchanged() {
        let (state, mut c, _s) = start();
        for mode in [0, 1] {
            let call = Call::Fallocate {
                ino: 2,
                fh: 7,
                offset: 0,
                length: 8,
                mode,
            };
            assert_eq!(c.call(&call).0, 0);
        }
        assert_eq!(*lock(&state.fallocs), [0, 1]);
    }

    #[test]
    fn forget_has_no_response_and_reaches_the_filesystem() {
        let (state, mut c, _s) = start();
        c.send(&Call::Forget { ino: 2, nlookup: 3 });
        let id = c.send(&Call::Getattr { ino: 1, fh: 0 });
        let (rid, e, _) = c.recv();
        assert_eq!((rid, e), (id, 0));
        let end = Instant::now() + Duration::from_secs(5);
        while lock(&state.forgets).is_empty() && Instant::now() < end {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(*lock(&state.forgets), [(2, 3)]);
    }

    #[test]
    fn a_slow_request_does_not_hold_back_later_ones() {
        let (_state, mut c, _s) = start();
        let slow = c.send(&lookup("slow"));
        let fast: Vec<u32> = (0..6)
            .map(|_| c.send(&Call::Getattr { ino: 1, fh: 0 }))
            .collect();
        let got: Vec<u32> = (0..7).map(|_| c.recv().0).collect();
        assert_ne!(got[0], slow);
        assert_eq!(*got.last().unwrap(), slow);
        let mut sorted = got.clone();
        sorted.sort_unstable();
        let mut want = fast;
        want.push(slow);
        want.sort_unstable();
        assert_eq!(sorted, want);
    }

    #[test]
    fn an_unanswered_reply_sends_eio() {
        let (_state, mut c, _s) = start();
        assert_eq!(c.call(&lookup("drop")), (libc::EIO, Vec::new()));
    }

    #[test]
    fn a_plus_listing_pages_to_the_end_and_forgets_every_implied_lookup() {
        let (state, mut c, _s) = start();
        let mut names = Vec::new();
        let (mut cursor, mut offset, mut pages) = (0, 0, 0);
        loop {
            let (e, body) = c.call(&dirlist(cursor, offset, true));
            assert_eq!(e, 0);
            let (cur, eof, entries) = read_dirlist(&body).unwrap();
            assert_ne!(cur, 0);
            cursor = cur;
            pages += 1;
            assert!(entries.iter().all(|e| !e.is_dots() && e.attr.is_some()));
            if let Some(last) = entries.last() {
                offset = last.next;
            }
            names.extend(entries.into_iter().map(|e| e.name));
            if eof {
                break;
            }
            assert_eq!(state.open_dirs.load(SeqCst), 1);
        }
        assert!(pages >= 2, "a 3000 entry listing is more than one page");
        assert_eq!(names.len() as u64, DIR_LEN);
        assert_eq!(names[0], b"f0000");
        assert_eq!(names.last().unwrap(), b"f2999");
        assert_eq!(state.open_dirs.load(SeqCst), 0);
        assert_eq!(state.live_lookups(), 0);
        let (e, body) = c.call(&dirlist(cursor, offset, true));
        assert_eq!(e, 0);
        assert_eq!(read_dirlist(&body).unwrap(), (cursor, true, Vec::new()));
        assert_eq!(c.call(&dirlist(cursor, 0, true)).0, libc::ESTALE);
    }

    #[test]
    fn interleaved_listings_each_finish_and_a_finished_one_answers_at_its_end() {
        let (state, mut c, _s) = start();
        let mut open = Vec::new();
        for _ in 0..3 {
            let (e, body) = c.call(&dirlist(0, 0, true));
            assert_eq!(e, 0);
            let (cursor, eof, entries) = read_dirlist(&body).unwrap();
            assert!(!eof);
            open.push((cursor, entries.last().unwrap().next));
        }
        assert_eq!(state.open_dirs.load(SeqCst), 3);
        assert!(open.windows(2).all(|w| w[0].0 != w[1].0));
        for (cursor, offset) in open.iter().rev() {
            let (e, body) = c.call(&dirlist(*cursor, *offset, true));
            assert_eq!(e, 0);
            let (_, eof, entries) = read_dirlist(&body).unwrap();
            assert!(eof || !entries.is_empty());
        }
        assert_eq!(c.call(&dirlist(RESERVED_CURSOR, 0, true)).0, libc::ESTALE);
    }

    #[test]
    fn a_finished_listing_answers_at_its_end_until_the_window_closes() {
        let state = Arc::new(State::default());
        let (a, b) = UnixStream::pair().unwrap();
        b.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let core = Core::new(Fake(Arc::clone(&state)), a);
        let mut c = Client { sock: b, next: 0 };
        let head = |id| Header {
            id,
            op: 0,
            uid: 501,
            gid: 20,
        };
        let (_, _, body) = std::thread::scope(|s| {
            s.spawn(|| core.handle(head(1), dirlist(0, 0, false)));
            c.recv()
        });
        let (cursor, eof, entries) = read_dirlist(&body).unwrap();
        assert!(eof);
        let end = entries.last().unwrap().next;
        assert_eq!(state.open_dirs.load(SeqCst), 0);

        core.handle(head(2), dirlist(cursor, end, false));
        let (_, e, body) = c.recv();
        assert_eq!(e, 0);
        assert_eq!(read_dirlist(&body).unwrap(), (cursor, true, Vec::new()));
        core.handle(head(3), dirlist(cursor, end - 1, false));
        assert_eq!(c.recv().1, libc::ESTALE);

        core.sweep(Instant::now() + FINISHED_KEEP / 2);
        core.handle(head(4), dirlist(cursor, end, false));
        assert_eq!(c.recv().1, 0);
        core.sweep(Instant::now() + FINISHED_KEEP + Duration::from_secs(1));
        core.handle(head(5), dirlist(cursor, end, false));
        assert_eq!(c.recv().1, libc::ESTALE);
    }

    #[test]
    fn a_plain_listing_has_kinds_and_no_attrs_and_is_released_at_eof() {
        let (state, mut c, _s) = start();
        let (e, body) = c.call(&dirlist(0, 0, false));
        assert_eq!(e, 0);
        let (_, eof, entries) = read_dirlist(&body).unwrap();
        assert!(eof, "3000 plain entries fit one page");
        assert_eq!(entries.len() as u64, DIR_LEN);
        assert_eq!(entries[0].name, b"f0000");
        assert_eq!(entries[0].next, 3);
        assert_eq!(entries[0].kind, FileType::RegularFile);
        assert!(entries.iter().all(|e| e.attr.is_none()));
        assert_eq!(state.live_lookups(), 0);
        assert_eq!(state.open_dirs.load(SeqCst), 0);
    }

    #[test]
    fn stale_cursors_and_early_release() {
        let (state, mut c, _s) = start();
        assert_eq!(c.call(&dirlist(77, 0, false)).0, libc::ESTALE);
        let (_, body) = c.call(&dirlist(0, 0, true));
        let (cursor, eof, _) = read_dirlist(&body).unwrap();
        assert!(!eof);
        let other = Call::Dirlist {
            ino: 5,
            cursor,
            offset: 0,
            plus: true,
        };
        assert_eq!(c.call(&other).0, libc::ESTALE);
        assert_eq!(state.open_dirs.load(SeqCst), 1);
        assert_eq!(c.call(&Call::Dirdone { ino: 1, cursor }).0, 0);
        assert_eq!(state.open_dirs.load(SeqCst), 0);
        assert_eq!(c.call(&dirlist(cursor, 0, true)).0, libc::ESTALE);
        assert_eq!(c.call(&Call::Dirdone { ino: 1, cursor }).0, 0);
    }

    #[test]
    fn an_idle_listing_is_released_by_the_sweep() {
        let state = Arc::new(State::default());
        let (a, b) = UnixStream::pair().unwrap();
        b.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let core = Core::new(Fake(Arc::clone(&state)), a);
        let mut c = Client { sock: b, next: 0 };
        let head = |id| Header {
            id,
            op: 0,
            uid: 501,
            gid: 20,
        };
        // a full page outgrows the socket buffer, so it is read while it is written
        let (_, _, body) = std::thread::scope(|s| {
            s.spawn(|| core.handle(head(1), dirlist(0, 0, true)));
            c.recv()
        });
        let (cursor, _, _) = read_dirlist(&body).unwrap();
        assert_eq!(state.open_dirs.load(SeqCst), 1);
        core.sweep(Instant::now() + FINISHED_KEEP * 4);
        assert_eq!(state.open_dirs.load(SeqCst), 1);
        core.sweep(Instant::now() + CURSOR_IDLE / 2);
        assert_eq!(state.open_dirs.load(SeqCst), 1);
        core.sweep(Instant::now() + CURSOR_IDLE + Duration::from_secs(1));
        assert_eq!(state.open_dirs.load(SeqCst), 0);
        core.handle(head(2), dirlist(cursor, 0, false));
        assert_eq!(c.recv().1, libc::ESTALE);
    }

    #[test]
    fn destroy_runs_once_acknowledges_and_ends_the_session() {
        let (state, mut c, s) = start();
        let (_, body) = c.call(&dirlist(0, 0, true));
        assert_eq!(state.open_dirs.load(SeqCst), 1);
        assert!(!read_dirlist(&body).unwrap().1);
        assert_eq!(c.call(&Call::Destroy), (0, Vec::new()));
        assert!(s.wait_done(Duration::from_secs(5)));
        s.join();
        assert_eq!(state.destroyed.load(SeqCst), 1);
        assert_eq!(state.open_dirs.load(SeqCst), 0);
        assert!(read_response(&mut c.sock).unwrap().is_none());
    }

    #[test]
    fn a_notification_waits_for_its_acknowledgement_and_is_enotconn_after_the_session() {
        let (_state, mut c, s) = start();
        let w = s.writer();
        let sender = {
            let w = Arc::clone(&w);
            thread::spawn(move || w.notify(|seq| wire::inval_entry_frame(seq, 1, b"a.txt")))
        };
        let (id, kind, body) = c.recv();
        assert_eq!((id, kind), (wire::notify::ID, wire::notify::INVAL_ENTRY));
        let mut r = Reader::new(&body);
        let seq = r.u32().unwrap();
        assert_eq!((r.u64().unwrap(), r.bytes().unwrap()), (1, &b"a.txt"[..]));
        assert!(!sender.is_finished());
        c.send(&Call::Notified { seq, errno: 0 });
        assert!(sender.join().unwrap().is_ok());

        let failing = {
            let w = Arc::clone(&w);
            thread::spawn(move || w.notify(|seq| wire::inval_inode_frame(seq, 2, 0, 0)))
        };
        let (_, _, body) = c.recv();
        let seq = Reader::new(&body).u32().unwrap();
        c.send(&Call::Notified {
            seq,
            errno: libc::EIO,
        });
        assert_eq!(
            failing.join().unwrap().unwrap_err().raw_os_error(),
            Some(libc::EIO)
        );

        let pending = {
            let w = Arc::clone(&w);
            thread::spawn(move || w.notify(|seq| wire::delete_frame(seq, 1, 2, b"x")))
        };
        let _ = c.recv();
        assert_eq!(c.call(&Call::Destroy), (0, Vec::new()));
        assert!(s.wait_done(Duration::from_secs(5)));
        s.join();
        assert_eq!(
            pending.join().unwrap().unwrap_err().raw_os_error(),
            Some(libc::ENOTCONN)
        );
        let gone = w
            .notify(|seq| wire::inval_inode_frame(seq, 2, 0, 0))
            .unwrap_err();
        assert_eq!(gone.raw_os_error(), Some(libc::ENOTCONN));
        let closed = Writer::closed().notify(|seq| wire::delete_frame(seq, 1, 2, b"x"));
        assert_eq!(closed.unwrap_err().raw_os_error(), Some(libc::ENOTCONN));
    }

    #[test]
    fn a_worker_sends_a_notification_without_waiting_for_the_module() {
        let (a, mut b) = UnixStream::pair().unwrap();
        let w = Writer::new(a);
        let sent = thread::spawn(move || {
            mark_worker();
            let r = w.notify(|seq| wire::inval_inode_frame(seq, 2, -1, 0));
            (r.is_ok(), lock(&w.acks).is_empty())
        });
        assert_eq!(sent.join().unwrap(), (true, true));
        let (id, kind, _) = read_response(&mut b).unwrap().unwrap();
        assert_eq!((id, kind), (wire::notify::ID, wire::notify::INVAL_INODE));
    }

    #[test]
    fn end_of_stream_destroys_once_and_stop_ends_a_quiet_session() {
        let (state, c, s) = start();
        drop(c);
        assert!(s.wait_done(Duration::from_secs(5)));
        s.join();
        assert_eq!(state.destroyed.load(SeqCst), 1);

        let (state, _c, s) = start();
        assert!(!s.wait_done(Duration::from_millis(50)));
        s.stop();
        assert!(s.wait_done(Duration::from_secs(5)));
        s.join();
        assert_eq!(state.destroyed.load(SeqCst), 1);
    }

    #[test]
    fn a_malformed_frame_closes_the_connection() {
        let (state, mut c, s) = start();
        c.sock.write_all(&[3, 0, 0, 0, 1, 2, 3]).unwrap();
        let mut rest = Vec::new();
        let _ = c.sock.read_to_end(&mut rest);
        assert!(rest.is_empty());
        assert!(s.wait_done(Duration::from_secs(5)));
        assert_eq!(state.destroyed.load(SeqCst), 1);

        let (state, mut c, s) = start();
        c.sock.write_all(&u32::MAX.to_le_bytes()).unwrap();
        let mut rest = Vec::new();
        let _ = c.sock.read_to_end(&mut rest);
        assert!(rest.is_empty());
        assert!(s.wait_done(Duration::from_secs(5)));
        assert_eq!(state.destroyed.load(SeqCst), 1);
    }

    #[test]
    fn a_malformed_body_is_einval_and_the_session_carries_on() {
        let (_state, mut c, _s) = start();
        let bad = |id, op| request_frame(id, 0, 0, op, &[1, 2, 3]);
        c.sock.write_all(&bad(50, wire::op::LOOKUP)).unwrap();
        let (id, e, _) = c.recv();
        assert_eq!((id, e), (50, libc::EINVAL));
        c.sock.write_all(&bad(51, wire::op::FORGET)).unwrap();
        c.sock.write_all(&bad(52, wire::op::NOTIFIED)).unwrap();
        let ok = c.send(&Call::Getattr { ino: 1, fh: 0 });
        let (id, e, _) = c.recv();
        assert_eq!((id, e), (ok, 0));
    }

    #[test]
    fn an_unknown_op_is_enosys_and_the_session_carries_on() {
        let (_state, mut c, _s) = start();
        c.sock.write_all(&request_frame(40, 0, 0, 99, &[])).unwrap();
        let (id, e, _) = c.recv();
        assert_eq!((id, e), (40, libc::ENOSYS));
        assert_eq!(c.call(&Call::Getattr { ino: 1, fh: 0 }).0, 0);
    }
}
