// one queue and sender thread keep ticket order; a busy answer is retried before anything newer is sent
use super::cache::{Done, Remote, RemoteSlot, lock, pread_full};
use super::tree::NodeId;
use crate::delta;
use crate::net::rpc::RpcError;
use crate::proto::{
    Body, CHUNK_MAX, DeltaOp, Expect, Kind, LinkTarget, Meta, Mk, Op, RelPath, Reply, ReqId,
    Version, WireErr,
};
use crate::sys::fd::{AsFd, OwnedFd};
use crossbeam_channel::Sender;
use rustc_hash::FxHashMap;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub type Ticket = u64;
// hears the answer and when it came in, which may be well before anyone gets to it
pub type Told = Box<dyn FnOnce(Result<Reply, RpcError>, Instant) + Send>;

// the host refuses an upload past its own cap without queueing the request, so the pipe stays below it
pub const STREAMS: usize = 32;
// ops in flight, and ops with a waiter queued; the rest of the per-guest request budget is left to fetches
pub const WINDOW: usize = 96;
const WAITING_MAX: usize = 2048;
// what a caller may wait on top of its own limit while the guest catches up or a backlog goes out before
// its op; well short of the kernel's patience with a mount
const STALL_MAX: Duration = Duration::from_secs(240);
#[cfg(unix)]
const OPEN_WANTED: u64 = 8192 + 128;
// stands for no deadline while the sender waits for a link with only durable ops queued
const IDLE: Duration = Duration::from_secs(3600);
const BUSY_MIN: Duration = Duration::from_millis(1);
const BUSY_MAX: Duration = Duration::from_millis(50);
const SUBMIT_RETRY: Duration = Duration::from_millis(5);
// how often a sender waiting for the link looks at close
const POLL: Duration = Duration::from_millis(50);
// an op sent on a link that is gone is back in the queue well within this
const BACK_WAIT: Duration = Duration::from_millis(500);
// an op is sent again once after the link drops under it, as a direct call was
const REPLAYS: u32 = 1;
// staging reads for a streamed body, split into wire chunks
const READ_BLOCK: usize = CHUNK_MAX * 16;
// a new file's commit that is last in the queue waits this long, so the chmod or utimes that follows a close folds into it
pub const LINGER: Duration = Duration::from_millis(1);

// no file has this content, so the host changes nothing and answers with what is there
pub const NOTHING: Expect = Expect::Is(Version {
    hash: [0; 32],
    size: 0,
});

// an op that takes whatever is at a name, as it goes on a link where nobody asked what that is
fn asking(mut op: Op) -> Op {
    let ask = |e: &mut Expect| {
        if *e == Expect::Any {
            *e = NOTHING;
        }
    };
    match &mut op {
        Op::Commit { base: e, .. }
        | Op::Remove { expect: e, .. }
        | Op::SetAttr { expect: e, .. } => {
            ask(e);
        }
        Op::Rename {
            from_expect,
            to_expect,
            ..
        } => {
            ask(from_expect);
            ask(to_expect);
        }
        _ => {}
    }
    op
}

// the answer to an op somebody waited for
pub struct Heard {
    pub res: Result<Reply, RpcError>,
    // whether a send of it that was not answered may have landed
    pub resent: bool,
    // the link the host answered on
    pub on: Option<u64>,
    pub at: Instant,
}

// what an op goes by besides what it expects
#[derive(Default)]
struct Behind<'a> {
    after: Option<Ticket>,
    made: &'a [Ticket],
    sure: Option<u64>,
    symlink: Option<LinkTarget>,
}

// who is told when the op completes; Sync means a caller blocks in wait()
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tag {
    Sync,
    Staged(u32),
    Node(NodeId),
}

#[derive(Debug)]
pub struct Landed {
    pub ticket: Ticket,
    pub tag: Tag,
    pub res: Result<Reply, RpcError>,
}

// the chunks that follow a request whose body is Stream or Delta; owned, so a replay can send them again
pub enum Payload {
    None,
    File {
        fd: OwnedFd,
        len: u64,
    },
    Literals {
        new: Vec<u8>,
        ops: Vec<DeltaOp>,
        data_len: u64,
    },
    Whole(Vec<u8>),
}

enum Sink {
    Wait,
    Land(Tag),
    Call(Done),
    Told(Told),
}

enum Fire {
    Land(Landed),
    Call(Done, Result<Reply, RpcError>),
    Told(Told, Result<Reply, RpcError>, Instant),
}

// how long a caller waits: its own limit, counted again from when what held the op up let go of it
#[derive(Clone, Copy)]
struct Patience {
    asked: Instant,
    limit: Duration,
    stalled: bool,
    fresh: Option<Instant>,
}

impl Patience {
    fn new(asked: Instant, deadline: Instant) -> Self {
        Self {
            asked,
            limit: deadline.saturating_duration_since(asked),
            stalled: false,
            fresh: None,
        }
    }

    fn end(&self, asked: Instant, limit: Duration, patient: Option<Instant>) -> Instant {
        let last = asked + limit + STALL_MAX;
        let from = match (self.stalled, patient) {
            (true, None) => return last,
            (true, Some(p)) => p.max(asked),
            (false, _) => self.fresh.map_or(asked, |f| f.max(asked)),
        };
        (from + limit).min(last)
    }

    fn moved(&self) -> bool {
        self.stalled || self.fresh.is_some()
    }

    fn go_on(&mut self, now: Instant) {
        if std::mem::take(&mut self.stalled) {
            self.fresh = Some(now);
        }
    }
}

struct Item {
    ticket: Ticket,
    op: Op,
    payload: Arc<Payload>,
    sink: Sink,
    // nobody waits on it and its program was told it worked: only an answer from the host ends it
    durable: bool,
    // the creation this changes the mode or times of
    after: Option<Ticket>,
    // the link on which the host said what is there, for an op that takes whatever that is
    sure: Option<u64>,
    // where the symlink it is for points: hearing of that one, it goes again at once, and for real
    symlink: Option<LinkTarget>,
    queued: Instant,
    time: Patience,
    streamed: bool,
    replays: u32,
    backoff: Duration,
    not_before: Option<Instant>,
}

struct Flight {
    item: Item,
    // names one send of the ticket: an answer to an earlier send is not this one's
    epoch: u64,
    slot_gen: u64,
    remote: Arc<dyn Remote>,
    id: Option<ReqId>,
}

struct Back {
    ticket: Ticket,
    epoch: u64,
    res: Result<Reply, RpcError>,
    at: Instant,
}

type Answer = Result<Reply, RpcError>;

struct State {
    next: Ticket,
    epoch: u64,
    // the guest is still catching up with the host on a new link, so nothing is sent on it yet
    paused: bool,
    // the last op queued when the guest had caught up: until it and those before it are answered, what
    // comes later waits for a backlog and not for a slow host
    backlog: Ticket,
    // when the host last answered something, or had the backlog put before it
    progress: Instant,
    stalls: bool,
    queue: VecDeque<Item>,
    flight: BTreeMap<Ticket, Flight>,
    replies: VecDeque<Back>,
    results: FxHashMap<Ticket, Heard>,
    streams: usize,
    waiters: BTreeSet<Ticket>,
    durables: usize,
    closed: bool,
}

impl Item {
    fn rebase(&mut self, from: &RelPath, to: &RelPath) {
        if below(&self.op, from) || on_dir(&self.op) {
            rebase(&mut self.op, from, to);
        }
    }

    fn unsent(&self) -> bool {
        self.durable && self.replays == 0 && self.not_before.is_none()
    }

    fn follows(&self, t: Ticket) -> bool {
        self.ticket == t || self.after == Some(t)
    }
}

impl State {
    // a replay sends what was in flight again in order, so what a rename moves or replaces is answered
    // for before it goes, or its replay would find that made anew. a file it moves by version may still
    // be on the wire: the writer tells that case by the content
    fn held_up(&self) -> bool {
        let Some(front) = self.queue.front() else {
            return false;
        };
        let mut sent = self.flight.values().map(|f| &f.item.op);
        if let Op::Rename {
            from,
            to,
            from_expect,
            ..
        } = &front.op
        {
            let by_version = matches!(from_expect, Expect::Is(_) | Expect::Absent);
            return sent.any(|op| touches(op, to) || !by_version && touches(op, from));
        }
        // it would take whatever is there, should the link it follows be refused. and a date of the link can go twice
        if let Op::Remove {
            path,
            expect: Expect::Any | NOTHING,
        } = &front.op
        {
            return sent.any(|op| match op {
                Op::Mk { path: p, what } => p == path && matches!(what, Mk::Symlink { .. }),
                Op::SetAttr {
                    path: p, expect, ..
                } => p == path && *expect == Expect::Any,
                _ => false,
            });
        }
        let content = matches!(front.op, Op::Commit { .. });
        sent.any(|op| match op {
            Op::Rename {
                from,
                from_expect: Expect::Dir,
                ..
            } => touches(&front.op, from),
            // sent again after newer content, a mode for the old would look refused
            Op::SetAttr { path, .. } => content && names(&front.op, path),
            _ => false,
        })
    }

    fn find(&self, t: Ticket) -> Option<usize> {
        self.queue.binary_search_by_key(&t, |i| i.ticket).ok()
    }

    fn item(&self, t: Ticket) -> Option<&Item> {
        let sent = self.flight.get(&t).map(|f| &f.item);
        sent.or_else(|| self.queue.get(self.find(t)?))
    }

    fn pending(&self, t: Ticket) -> bool {
        self.item(t).is_some()
    }

    fn draining(&self) -> bool {
        let queued = self.queue.front().map(|i| i.ticket);
        let sent = self.flight.keys().next().copied();
        queued.into_iter().chain(sent).any(|t| t <= self.backlog)
    }

    fn stall_queue(&mut self) {
        self.queue.iter_mut().for_each(|i| i.time.stalled = true);
        self.stalls = !self.queue.is_empty();
    }

    // with no link everyone waits for one as ever
    fn unstall_queue(&mut self, now: Instant) {
        if std::mem::take(&mut self.stalls) {
            self.queue.iter_mut().for_each(|i| i.time.go_on(now));
        }
    }

    // a backlog is worth waiting for while the host answers, or could still be taking what is on the
    // wire; how long it takes to catch up is not the host's to say
    fn patient(&self) -> Option<Instant> {
        let bytes = self
            .flight
            .values()
            .map(|f| weight(&f.item.op))
            .sum::<u64>();
        (!self.paused).then(|| self.progress + Duration::from_millis(bytes >> 12))
    }

    fn due(&self, time: &Patience) -> Instant {
        time.end(time.asked, time.limit, self.patient())
    }

    fn soonest(&self) -> Option<Instant> {
        let patient = self.patient();
        let waiting = self.waiters.iter().filter_map(|&t| self.item(t));
        let due = |i: &Item| i.time.end(i.time.asked, i.time.limit, patient);
        waiting.map(due).min()
    }

    // the name a creation that never went out has, as long as nothing that follows it did either
    fn own_path(&self, t: Ticket) -> Option<RelPath> {
        let out = |i: &Item| i.follows(t) && !i.unsent();
        if self.flight.values().any(|f| f.item.follows(t)) || self.queue.iter().any(out) {
            return None;
        }
        let it = self.queue.get(self.find(t)?)?;
        match &it.op {
            Op::Mk { path, .. }
            | Op::Commit {
                path,
                base: Expect::Absent,
                ..
            } => Some(path.clone()),
            _ => None,
        }
    }

    fn held(&self, durable: bool) -> usize {
        if durable {
            self.durables
        } else {
            self.waiters.len()
        }
    }

    fn next_event(&self, now: Instant) -> Option<Instant> {
        let look = (self.paused && !self.queue.is_empty()).then(|| now + POLL);
        let retry = self
            .queue
            .front()
            .and_then(|i| i.not_before)
            .filter(|t| *t > now);
        let linger = self.linger_end().filter(|t| *t > now);
        let due = self.soonest().into_iter();
        due.chain(look).chain(retry).chain(linger).min()
    }

    // only a first send of a new file's async commit with nothing queued behind it waits at all
    fn linger_end(&self) -> Option<Instant> {
        let front = self.queue.front()?;
        (self.queue.len() == 1
            && front.replays == 0
            && front.not_before.is_none()
            && lingers(&front.op))
        .then(|| front.queued + LINGER)
    }
}

fn names(op: &Op, path: &RelPath) -> bool {
    match op {
        Op::Commit { path: p, .. }
        | Op::Mk { path: p, .. }
        | Op::Remove { path: p, .. }
        | Op::SetAttr { path: p, .. } => p == path,
        Op::Rename { from, to, .. } => from == path || to == path,
        Op::Fetch { .. } | Op::FetchMany { .. } | Op::Resolve { .. } | Op::Hashes { .. } => false,
    }
}

// how many creations may wait for the host; each can hold a staging copy, its content and a stream's descriptor
#[cfg(unix)]
fn waiting_room() -> usize {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
    let lim = getrlimit(Resource::Nofile);
    let want = lim.maximum.map_or(OPEN_WANTED, |m| m.min(OPEN_WANTED));
    if lim.current.is_some_and(|c| c < want) {
        let raised = Rlimit {
            current: Some(want),
            maximum: lim.maximum,
        };
        // the smaller limit then stands, and the room below follows it
        let _ = setrlimit(Resource::Nofile, raised);
    }
    let have = getrlimit(Resource::Nofile).current.unwrap_or(OPEN_WANTED);
    (have.saturating_sub(128) / 4).clamp(WINDOW as u64, WAITING_MAX as u64) as usize
}

#[cfg(windows)]
fn waiting_room() -> usize {
    WAITING_MAX
}

fn lingers(op: &Op) -> bool {
    matches!(
        op,
        Op::Commit {
            base: Expect::Absent,
            sync: false,
            ..
        }
    )
}

// true when the op names a path strictly below dir
fn below(op: &Op, dir: &RelPath) -> bool {
    let under = |p: &RelPath| p != dir && p.starts_with(dir);
    match op {
        Op::Commit { path, .. }
        | Op::Mk { path, .. }
        | Op::Remove { path, .. }
        | Op::SetAttr { path, .. } => under(path),
        Op::Rename { from, to, .. } => under(from) || under(to),
        Op::Fetch { .. } | Op::FetchMany { .. } | Op::Resolve { .. } | Op::Hashes { .. } => false,
    }
}

fn touches(op: &Op, path: &RelPath) -> bool {
    names(op, path) || below(op, path)
}

fn on_dir(op: &Op) -> bool {
    matches!(
        op,
        Op::SetAttr {
            expect: Expect::Dir,
            ..
        } | Op::Remove {
            expect: Expect::Dir,
            ..
        }
    )
}

pub(super) fn moved(p: &RelPath, from: &RelPath, to: &RelPath) -> Option<RelPath> {
    if !p.starts_with(from) {
        return None;
    }
    let rest = p.as_str().get(from.as_str().len()..)?;
    RelPath::new(&format!("{}{rest}", to.as_str())).ok()
}

// the op as it reads once the host has what was at from at to
fn rebase(op: &mut Op, from: &RelPath, to: &RelPath) {
    let shift = |p: &mut RelPath| {
        if let Some(q) = moved(p, from, to) {
            *p = q;
        }
    };
    match op {
        Op::Commit { path, .. }
        | Op::Mk { path, .. }
        | Op::Remove { path, .. }
        | Op::SetAttr { path, .. } => shift(path),
        Op::Rename { from: a, to: b, .. } => {
            shift(a);
            shift(b);
        }
        Op::Fetch { .. } | Op::FetchMany { .. } | Op::Resolve { .. } | Op::Hashes { .. } => {}
    }
}

struct Shared {
    remote: Arc<RemoteSlot>,
    landed: Sender<Landed>,
    st: Mutex<State>,
    // the sender: new work, an answer, a close
    wake: Condvar,
    // callers: a result, room in the window
    done: Condvar,
    room: usize,
}

pub struct Pipe {
    sh: Arc<Shared>,
    join: Mutex<Option<JoinHandle<()>>>,
}

fn park<'a, T>(cv: &Condvar, g: MutexGuard<'a, T>, d: Duration) -> MutexGuard<'a, T> {
    match cv.wait_timeout(g, d) {
        Ok((g, _)) => g,
        Err(e) => e.into_inner().0,
    }
}

fn idle<'a, T>(cv: &Condvar, g: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
    match cv.wait(g) {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    }
}

fn weight(op: &Op) -> u64 {
    match op {
        Op::Commit { body, .. }
        | Op::Rename {
            body: Some((_, body)),
            ..
        } => match body {
            Body::Stream { len } => *len,
            Body::Delta { data_len, .. } => *data_len,
            Body::Empty | Body::Inline(_) => 0,
        },
        _ => 0,
    }
}

fn uploads(op: &Op) -> bool {
    weight(op) > 0
}

// turns a delta into the whole file it makes; false when the item sends none
fn send_whole(item: &mut Item) -> bool {
    let (Op::Commit { body, .. }
    | Op::Rename {
        body: Some((_, body)),
        ..
    }) = &mut item.op
    else {
        return false;
    };
    let (Body::Delta { .. }, Payload::Literals { new, .. }) = (&*body, &*item.payload) else {
        return false;
    };
    let new = new.clone();
    *body = Body::Stream {
        len: new.len() as u64,
    };
    item.payload = Arc::new(Payload::Whole(new));
    item.streamed = true;
    true
}

// what a remove that already landed would have answered, as far as the request knows
fn removed(expect: Expect) -> Meta {
    let v = match expect {
        Expect::Is(v) => Some(v),
        _ => None,
    };
    Meta {
        kind: if expect == Expect::Dir {
            Kind::Dir
        } else {
            Kind::File
        },
        perm: 0,
        size: v.map_or(0, |v| v.size),
        mtime_ns: 0,
        ctime_ns: 0,
        hash: v.map(|v| v.hash),
        link: None,
        git_ro: false,
    }
}

fn requeue(q: &mut VecDeque<Item>, item: Item) {
    let at = q.partition_point(|i| i.ticket < item.ticket);
    q.insert(at, item);
}

fn leave(g: &mut State, t: Ticket) -> Option<Flight> {
    let f = g.flight.remove(&t)?;
    if f.item.streamed {
        g.streams = g.streams.saturating_sub(1);
    }
    Some(f)
}

fn complete(g: &mut State, fires: &mut Vec<Fire>, ticket: Ticket, sink: Sink, res: Answer) {
    complete_sent(g, fires, ticket, sink, res, (false, Instant::now()), None);
}

fn complete_sent(
    g: &mut State,
    fires: &mut Vec<Fire>,
    ticket: Ticket,
    sink: Sink,
    res: Answer,
    (resent, at): (bool, Instant),
    on: Option<u64>,
) {
    match sink {
        Sink::Wait => drop(g.waiters.remove(&ticket)),
        _ => g.durables = g.durables.saturating_sub(1),
    }
    match sink {
        Sink::Wait => {
            let heard = Heard {
                res,
                resent,
                on,
                at,
            };
            g.results.insert(ticket, heard);
        }
        Sink::Land(tag) => fires.push(Fire::Land(Landed { ticket, tag, res })),
        Sink::Call(d) => fires.push(Fire::Call(d, res)),
        Sink::Told(d) => fires.push(Fire::Told(d, res, at)),
    }
}

// takes a creation, or one refused, out of the queue with what follows it; their callbacks hear done
fn drop_with(g: &mut State, fires: &mut Vec<Fire>, t: Ticket, whole: bool) {
    let mut i = 0;
    while i < g.queue.len() {
        let hit = g.queue[i].after == Some(t) || whole && g.queue[i].ticket == t;
        if hit && let Some(it) = g.queue.remove(i) {
            let res = Ok(Reply::Done {
                meta: removed(Expect::Any),
            });
            complete(g, fires, it.ticket, it.sink, res);
        } else {
            i += 1;
        }
    }
}

// what waits to move, replace or delete an entry the host would not make: without a version to go by it would
// take whatever someone else has there
fn fail_unmade(g: &mut State, fires: &mut Vec<Fire>, path: &RelPath) {
    let blind = |op: &Op| match op {
        Op::Rename {
            from,
            to,
            from_expect,
            to_expect,
            ..
        } => {
            from == path && !matches!(from_expect, Expect::Is(_))
                || to == path && *to_expect == Expect::Any
        }
        Op::Remove {
            path: p,
            expect: Expect::Any | NOTHING,
        } => p == path,
        _ => false,
    };
    while let Some(i) = g.queue.iter().position(|i| blind(&i.op))
        && let Some(it) = g.queue.remove(i)
    {
        let gone = Err(RpcError::Wire(WireErr::NotFound));
        complete(g, fires, it.ticket, it.sink, gone);
    }
}

// the generation of a link that dropped under the ticket, when this answer says so
fn on_reply(g: &mut State, b: Back, now: Instant, fires: &mut Vec<Fire>) -> Option<u64> {
    let f = g.flight.get(&b.ticket)?;
    if f.epoch != b.epoch {
        return None;
    }
    if matches!(b.res, Err(RpcError::Closed)) {
        return Some(f.slot_gen);
    }
    let mut f = leave(g, b.ticket)?;
    g.progress = g.progress.max(b.at);
    match b.res {
        // busy means the host changed nothing: the op goes again from its own place in the order
        Err(RpcError::Wire(WireErr::Busy))
            if f.item.durable || now + f.item.backoff < g.due(&f.item.time) =>
        {
            f.item.not_before = Some(now + f.item.backoff);
            f.item.backoff = (f.item.backoff * 2).min(BUSY_MAX);
            requeue(&mut g.queue, f.item);
        }
        // the host cannot build on what the delta copies from, as when that content was lost
        Err(RpcError::Wire(WireErr::Invalid)) if send_whole(&mut f.item) => {
            requeue(&mut g.queue, f.item);
        }
        // sent right behind a creation the host was too busy for: it goes again behind it
        ref res
            if !matches!(res, Ok(Reply::Done { .. }))
                && f.item.after.is_some_and(|t| g.pending(t)) =>
        {
            requeue(&mut g.queue, f.item);
        }
        // it only asked, and the symlink it is for is there
        Ok(Reply::Conflict {
            current: Some(Meta { link: Some(to), .. }),
            ..
        }) if f.item.sure != Some(f.slot_gen) && f.item.symlink.as_ref() == Some(&to) => {
            f.item.sure = Some(f.slot_gen);
            requeue(&mut g.queue, f.item);
        }
        res => {
            let done = matches!(res, Ok(Reply::Done { .. }));
            // what was queued below a directory meanwhile goes where the directory went
            if done
                && let Op::Rename {
                    from,
                    to,
                    from_expect: Expect::Dir,
                    ..
                } = &f.item.op
            {
                g.queue.iter_mut().for_each(|i| i.rebase(from, to));
            }
            // a creation the host refused takes its queued mode and times with it
            if !done && f.item.durable {
                drop_with(g, fires, b.ticket, false);
                if let Op::Mk { path, .. } = &f.item.op {
                    fail_unmade(g, fires, path);
                }
            }
            // it landed the first time, or what it changes went away behind it
            let replayed_gone =
                f.item.replays > 0 && matches!(res, Err(RpcError::Wire(WireErr::NotFound)));
            let res = match (&f.item.op, replayed_gone) {
                (Op::Remove { expect, .. }, true) => Ok(Reply::Done {
                    meta: removed(*expect),
                }),
                (Op::SetAttr { .. }, true) if f.item.durable => Ok(Reply::Done {
                    meta: removed(Expect::Any),
                }),
                _ => res,
            };
            let resent = f.item.replays > 0;
            let on = Some(f.slot_gen);
            complete_sent(g, fires, b.ticket, f.item.sink, res, (resent, b.at), on);
        }
    }
    None
}

// whoever hands out the answer to a move waits until it is made here, and the worker may be busy with an upload or a
// new link meanwhile. gives back any other answer
fn move_landed(g: &mut State, b: Back, fires: &mut Vec<Fire>) -> Option<Back> {
    let is_move = |i: &Item| matches!(i.op, Op::Rename { body: None, .. });
    if !matches!(b.res, Ok(Reply::Done { .. })) || !g.item(b.ticket).is_some_and(is_move) {
        return Some(b);
    }
    if g.flight.contains_key(&b.ticket) {
        on_reply(g, b, Instant::now(), fires);
        return None;
    }
    // its link has dropped since, and it was to go again on the next
    let Some(it) = g.find(b.ticket).and_then(|i| g.queue.remove(i)) else {
        return Some(b);
    };
    if let Op::Rename {
        from,
        to,
        from_expect: Expect::Dir,
        ..
    } = &it.op
    {
        g.queue.iter_mut().for_each(|i| i.rebase(from, to));
    }
    complete_sent(g, fires, b.ticket, it.sink, b.res, (true, b.at), None);
    None
}

// an op the host already answered busy surfaces busy when its deadline passes, not a timeout
fn expiry_error(it: &Item) -> RpcError {
    if it.not_before.is_some() {
        RpcError::Wire(WireErr::Busy)
    } else {
        RpcError::Timeout
    }
}

fn expire(
    g: &mut State,
    now: Instant,
    fires: &mut Vec<Fire>,
    cancels: &mut Vec<(Arc<dyn Remote>, ReqId)>,
) -> bool {
    let mut any = false;
    if g.soonest().is_none_or(|t| t > now) {
        return false;
    }
    let past = |t: &Ticket| g.item(*t).is_some_and(|i| g.due(&i.time) <= now);
    let late: Vec<Ticket> = g.waiters.iter().copied().filter(past).collect();
    for t in late {
        if let Some(f) = leave(g, t) {
            if let Some(id) = f.id {
                cancels.push((f.remote, id));
            }
            let err = expiry_error(&f.item);
            complete_sent(g, fires, t, f.item.sink, Err(err), (true, now), None);
            any = true;
        } else if let Some(it) = g.find(t).and_then(|i| g.queue.remove(i)) {
            let err = expiry_error(&it);
            let sent = (it.replays > 0, now);
            complete_sent(g, fires, t, it.sink, Err(err), sent, None);
            any = true;
        }
    }
    any
}

// chunk offsets count from the start of the body stream; the last chunk carries last=true
fn send_chunks(remote: &dyn Remote, id: ReqId, payload: &Payload) -> Result<(), RpcError> {
    match payload {
        Payload::None => Ok(()),
        Payload::File { fd, len } => {
            let mut block = vec![0u8; (*len).min(READ_BLOCK as u64) as usize];
            let mut off = 0u64;
            while off < *len {
                let n = (*len - off).min(block.len() as u64) as usize;
                match pread_full(fd.as_fd(), &mut block[..n], off) {
                    Ok(k) if k == n => {}
                    _ => return Err(RpcError::Wire(WireErr::Io)),
                }
                for (i, c) in block[..n].chunks(CHUNK_MAX).enumerate() {
                    let at = off + (i * CHUNK_MAX) as u64;
                    let end = at + c.len() as u64;
                    remote.send_chunk(id, at, end == *len, c.to_vec())?;
                }
                off += n as u64;
            }
            Ok(())
        }
        Payload::Literals { new, ops, data_len } => {
            let mut buf = Vec::with_capacity(CHUNK_MAX);
            let mut off = 0u64;
            for mut s in delta::literals(new, ops) {
                while !s.is_empty() {
                    let take = (CHUNK_MAX - buf.len()).min(s.len());
                    let (a, rest) = s.split_at(take);
                    buf.extend_from_slice(a);
                    s = rest;
                    if buf.len() == CHUNK_MAX {
                        let n = buf.len() as u64;
                        let full = std::mem::replace(&mut buf, Vec::with_capacity(CHUNK_MAX));
                        remote.send_chunk(id, off, off + n == *data_len, full)?;
                        off += n;
                    }
                }
            }
            if !buf.is_empty() {
                remote.send_chunk(id, off, true, buf)?;
            }
            Ok(())
        }
        Payload::Whole(data) => {
            for (i, c) in data.chunks(CHUNK_MAX).enumerate() {
                let at = (i * CHUNK_MAX) as u64;
                let end = at + c.len() as u64;
                remote.send_chunk(id, at, end == data.len() as u64, c.to_vec())?;
            }
            Ok(())
        }
    }
}

impl Shared {
    fn linked(&self) -> bool {
        self.remote.current().is_some()
    }

    fn is_closed(&self) -> bool {
        lock(&self.st).closed
    }

    // a link newer than `after` (any live one when None); none once the slot says no other can come
    fn link(&self, after: Option<u64>, deadline: Instant) -> Option<(u64, Arc<dyn Remote>)> {
        loop {
            let now = Instant::now();
            if self.is_closed() || now >= deadline {
                return None;
            }
            let slice = (now + POLL).min(deadline);
            let got = match after {
                Some(g) => self.remote.newer(g, slice),
                None => self.remote.get(slice),
            };
            match got {
                Ok(c) => return Some(c),
                Err(_) if self.remote.is_closed() => return None,
                Err(_) => {}
            }
        }
    }

    fn fire(&self, fires: Vec<Fire>) {
        for f in fires {
            match f {
                Fire::Land(l) => {
                    let _ = self.landed.send(l);
                }
                Fire::Call(d, r) => d(r),
                Fire::Told(d, r, at) => d(r, at),
            }
        }
        self.done.notify_all();
    }

    fn push(
        &self,
        op: Op,
        payload: Payload,
        sink: Sink,
        deadline: Instant,
        by: Behind<'_>,
    ) -> Result<Ticket, i32> {
        let streamed = uploads(&op);
        let durable = !matches!(sink, Sink::Wait);
        let mut time = Patience::new(Instant::now(), deadline);
        let mut g = lock(&self.st);
        loop {
            if g.closed {
                return Err(libc::EIO);
            }
            let now = Instant::now();
            let up = self.linked();
            if up && g.paused && !g.stalls {
                g.stall_queue();
            }
            if up && (g.paused || g.draining()) {
                time.stalled = true;
            } else {
                time.go_on(now);
            }
            // only an absent host leaves more waiting than a slow one may
            let room = if durable && (!up || g.paused) {
                self.room
            } else {
                WINDOW
            };
            if g.held(durable) < room {
                break;
            }
            let left = g.due(&time).saturating_duration_since(now);
            if left.is_zero() {
                return Err(libc::EIO);
            }
            g = park(&self.done, g, left.min(POLL));
        }
        if by.made.iter().any(|&t| !g.pending(t)) {
            return Err(libc::EAGAIN);
        }
        let ticket = g.next;
        g.next += 1;
        g.stalls |= time.stalled;
        if durable {
            g.durables += 1;
        } else {
            g.waiters.insert(ticket);
        }
        g.queue.push_back(Item {
            ticket,
            op,
            payload: Arc::new(payload),
            sink,
            durable,
            after: by.after,
            sure: by.sure,
            symlink: by.symlink,
            queued: Instant::now(),
            time,
            streamed,
            replays: 0,
            backoff: BUSY_MIN,
            not_before: None,
        });
        drop(g);
        self.wake.notify_all();
        Ok(ticket)
    }

    // completes the ticket now with a timeout; a request already on the wire is cancelled
    fn cancel(&self, t: Ticket) {
        let mut fires = Vec::new();
        let mut wire = None;
        {
            let mut g = lock(&self.st);
            if let Some(it) = g.find(t).and_then(|i| g.queue.remove(i)) {
                let (late, sent) = (Err(RpcError::Timeout), (it.replays > 0, Instant::now()));
                complete_sent(&mut g, &mut fires, t, it.sink, late, sent, None);
            } else if let Some(f) = leave(&mut g, t) {
                wire = f.id.map(|id| (f.remote, id));
                let late = Err(RpcError::Timeout);
                let sent = (true, Instant::now());
                complete_sent(&mut g, &mut fires, t, f.item.sink, late, sent, None);
            }
        }
        if let Some((r, id)) = wire {
            r.cancel(id);
        }
        self.fire(fires);
        self.wake.notify_all();
    }
}

struct Worker {
    sh: Arc<Shared>,
    conn: Option<(u64, Arc<dyn Remote>)>,
}

enum Act {
    Again,
    Send,
    Lost(u64),
    Stop,
}

impl Worker {
    fn run(mut self) {
        loop {
            match self.plan() {
                Act::Stop => return,
                Act::Again => {}
                Act::Send => {
                    if let Some(slot_gen) = self.send() {
                        self.reconnect(slot_gen);
                    }
                }
                Act::Lost(slot_gen) => self.reconnect(slot_gen),
            }
        }
    }

    // takes in the answers, times out what is late, and sleeps until there is something to send
    fn plan(&self) -> Act {
        let mut fires = Vec::new();
        let mut cancels = Vec::new();
        let mut g = lock(&self.sh.st);
        let act = loop {
            if g.closed {
                break Act::Stop;
            }
            let now = Instant::now();
            if !self.sh.linked() {
                g.unstall_queue(now);
            } else if g.paused && !g.stalls {
                g.stall_queue();
            }
            let mut lost = None;
            let mut touched = false;
            while let Some(b) = g.replies.pop_front() {
                touched = true;
                lost = on_reply(&mut g, b, now, &mut fires).or(lost);
            }
            touched |= expire(&mut g, now, &mut fires, &mut cancels);
            if touched {
                self.sh.done.notify_all();
            }
            if let Some(slot_gen) = lost {
                break Act::Lost(slot_gen);
            }
            if !fires.is_empty() || !cancels.is_empty() {
                break Act::Again;
            }
            if let Some(front) = g.queue.front()
                && !g.paused
                && g.flight.len() < WINDOW
                && front.not_before.is_none_or(|t| t <= now)
                && (!front.streamed || g.streams < STREAMS)
                && g.linger_end().is_none_or(|t| t <= now)
                && !g.held_up()
            {
                break Act::Send;
            }
            g = match g.next_event(now) {
                Some(t) => park(&self.sh.wake, g, t.saturating_duration_since(now)),
                None => idle(&self.sh.wake, g),
            };
        };
        drop(g);
        for (r, id) in cancels {
            r.cancel(id);
        }
        self.sh.fire(fires);
        act
    }

    fn callback(&self, ticket: Ticket, epoch: u64) -> Done {
        let sh = Arc::downgrade(&self.sh);
        Box::new(move |res| {
            if let Some(sh) = Weak::upgrade(&sh) {
                let at = Instant::now();
                let back = Back {
                    ticket,
                    epoch,
                    res,
                    at,
                };
                let mut fires = Vec::new();
                let mut g = lock(&sh.st);
                let other = move_landed(&mut g, back, &mut fires);
                let landed = other.is_none();
                g.replies.extend(other);
                drop(g);
                if landed {
                    sh.fire(fires);
                }
                sh.wake.notify_all();
            }
        })
    }

    fn fail_queued(&self, ticket: Ticket, e: RpcError) {
        let mut fires = Vec::new();
        {
            let mut g = lock(&self.sh.st);
            if let Some(it) = g.find(ticket).and_then(|i| g.queue.remove(i)) {
                complete(&mut g, &mut fires, ticket, it.sink, Err(e));
            }
        }
        self.sh.fire(fires);
    }

    fn fail_sent(&self, ticket: Ticket, epoch: u64, e: RpcError) {
        let mut fires = Vec::new();
        {
            let mut g = lock(&self.sh.st);
            if g.flight.get(&ticket).is_some_and(|f| f.epoch == epoch)
                && let Some(f) = leave(&mut g, ticket)
            {
                complete(&mut g, &mut fires, ticket, f.item.sink, Err(e));
            }
        }
        self.sh.fire(fires);
    }

    // sends the front op and its chunks; the generation of the link when it turned out to be dead
    fn send(&mut self) -> Option<u64> {
        let (ticket, durable, deadline) = {
            let g = lock(&self.sh.st);
            let i = g.queue.front()?;
            let deadline = if i.durable {
                g.soonest().unwrap_or_else(|| Instant::now() + IDLE)
            } else {
                g.due(&i.time)
            };
            (i.ticket, i.durable, deadline)
        };
        let known = self.conn.clone();
        let (slot_gen, remote) = match known {
            Some(c) => c,
            None => match self.sh.link(None, deadline) {
                Some(c) => {
                    self.conn = Some(c.clone());
                    c
                }
                None => {
                    if !durable || self.sh.remote.is_closed() {
                        self.fail_queued(ticket, RpcError::Closed);
                    }
                    return None;
                }
            },
        };
        let (epoch, op, payload) = {
            let mut g = lock(&self.sh.st);
            // the link may have come with a pause while it was waited for
            if g.closed || g.paused || g.queue.front().is_none_or(|i| i.ticket != ticket) {
                return None;
            }
            let mut item = g.queue.pop_front()?;
            item.time.go_on(Instant::now());
            g.epoch += 1;
            let epoch = g.epoch;
            if item.streamed {
                g.streams += 1;
            }
            let op = match item.sure == Some(slot_gen) {
                true => item.op.clone(),
                false => asking(item.op.clone()),
            };
            let sent = (epoch, op, item.payload.clone());
            g.flight.insert(
                ticket,
                Flight {
                    item,
                    epoch,
                    slot_gen,
                    remote: remote.clone(),
                    id: None,
                },
            );
            sent
        };
        let id = loop {
            match remote.submit(op.clone(), self.callback(ticket, epoch)) {
                Ok(id) => break id,
                Err(RpcError::Closed) => return Some(slot_gen),
                Err(RpcError::Busy)
                    if (durable || Instant::now() < deadline) && !self.sh.is_closed() =>
                {
                    std::thread::sleep(SUBMIT_RETRY)
                }
                Err(e) => {
                    self.fail_sent(ticket, epoch, e);
                    return None;
                }
            }
        };
        let live = {
            let mut g = lock(&self.sh.st);
            match g.flight.get_mut(&ticket) {
                Some(f) if f.epoch == epoch => {
                    f.id = Some(id);
                    true
                }
                _ => false,
            }
        };
        if !live {
            remote.cancel(id);
            return None;
        }
        match send_chunks(&*remote, id, &payload) {
            Ok(()) => None,
            Err(RpcError::Closed) => Some(slot_gen),
            Err(e) => {
                self.fail_sent(ticket, epoch, e);
                remote.cancel(id);
                None
            }
        }
    }

    // every op the host has not answered goes again, in order, on the next link and before anything newer
    fn reconnect(&mut self, slot_gen: u64) {
        self.conn = None;
        let mut fires = Vec::new();
        {
            let mut g = lock(&self.sh.st);
            let now = Instant::now();
            while let Some(b) = g.replies.pop_front() {
                on_reply(&mut g, b, now, &mut fires);
            }
            let sent: Vec<Ticket> = g.flight.keys().copied().collect();
            for t in sent {
                let Some(mut f) = leave(&mut g, t) else {
                    continue;
                };
                // one the link would not take was never heard of
                f.item.replays += u32::from(f.id.is_some());
                if f.item.replays > REPLAYS && !f.item.durable {
                    let lost = Err(RpcError::Closed);
                    complete_sent(&mut g, &mut fires, t, f.item.sink, lost, (true, now), None);
                } else {
                    f.item.not_before = None;
                    requeue(&mut g.queue, f.item);
                }
            }
            if g.paused {
                g.stall_queue();
            }
        }
        self.sh.fire(fires);
        loop {
            let soonest = {
                let mut g = lock(&self.sh.st);
                if g.closed {
                    return;
                }
                if !self.sh.linked() {
                    g.unstall_queue(Instant::now());
                }
                (!g.queue.is_empty()).then(|| {
                    let due = g.soonest();
                    due.unwrap_or_else(|| Instant::now() + IDLE)
                })
            };
            let Some(soonest) = soonest else { return };
            if let Some(c) = self.sh.link(Some(slot_gen), soonest) {
                self.conn = Some(c);
                return;
            }
            let mut fires = Vec::new();
            let last = self.sh.remote.is_closed();
            {
                let mut g = lock(&self.sh.st);
                expire(&mut g, Instant::now(), &mut fires, &mut Vec::new());
                if last {
                    while let Some(it) = g.queue.pop_front() {
                        complete(
                            &mut g,
                            &mut fires,
                            it.ticket,
                            it.sink,
                            Err(RpcError::Closed),
                        );
                    }
                }
            }
            self.sh.fire(fires);
            if last {
                return;
            }
        }
    }
}

impl Pipe {
    pub fn new(remote: Arc<RemoteSlot>, landed: Sender<Landed>) -> io::Result<Arc<Self>> {
        let sh = Arc::new(Shared {
            remote,
            landed,
            st: Mutex::new(State {
                next: 1,
                epoch: 0,
                paused: false,
                backlog: 0,
                progress: Instant::now(),
                stalls: false,
                queue: VecDeque::new(),
                flight: BTreeMap::new(),
                replies: VecDeque::new(),
                results: FxHashMap::default(),
                streams: 0,
                waiters: BTreeSet::new(),
                durables: 0,
                closed: false,
            }),
            wake: Condvar::new(),
            done: Condvar::new(),
            room: waiting_room(),
        });
        let worker = Worker {
            sh: sh.clone(),
            conn: None,
        };
        let join = std::thread::Builder::new()
            .name("proj-pipe".into())
            .spawn(move || worker.run())?;
        Ok(Arc::new(Self {
            sh,
            join: Mutex::new(Some(join)),
        }))
    }

    // enqueues in ticket order; blocks only while the window is full, until the deadline
    pub fn push(
        &self,
        op: Op,
        payload: Payload,
        tag: Tag,
        deadline: Instant,
    ) -> Result<Ticket, i32> {
        let sink = match tag {
            Tag::Sync => Sink::Wait,
            other => Sink::Land(other),
        };
        self.sh.push(op, payload, sink, deadline, Behind::default())
    }

    // like push, but the answer is handed to `done` on the sender thread instead of a waiter or the channel
    pub fn push_with(
        &self,
        op: Op,
        payload: Payload,
        deadline: Instant,
        done: Done,
    ) -> Result<Ticket, i32> {
        self.sh
            .push(op, payload, Sink::Call(done), deadline, Behind::default())
    }

    // like push_with; a change to what `after` creates goes, moves and is dropped with it, and one to a
    // symlink needs to know where that points
    pub fn push_told(
        &self,
        op: Op,
        payload: Payload,
        deadline: Instant,
        done: Told,
        after: Option<Ticket>,
        symlink: Option<LinkTarget>,
    ) -> Result<Ticket, i32> {
        let by = Behind {
            after,
            symlink,
            ..Behind::default()
        };
        self.sh.push(op, payload, Sink::Told(done), deadline, by)
    }

    // like push with Tag::Sync, for an op that takes whatever these creations left at its names: should
    // one be refused it fails, and with an answer to one in already it is not taken and the error is EAGAIN. on any
    // link but `sure`, where the host said what is there, it takes nothing and hears that
    pub fn push_behind(
        &self,
        op: Op,
        payload: Payload,
        deadline: Instant,
        made: &[Ticket],
        sure: Option<u64>,
    ) -> Result<Ticket, i32> {
        let by = Behind {
            made,
            sure,
            ..Behind::default()
        };
        self.sh.push(op, payload, Sink::Wait, deadline, by)
    }

    pub fn is_pending(&self, t: Ticket) -> bool {
        lock(&self.sh.st).pending(t)
    }

    // the host turned out to have what was at from at to
    pub fn rebase(&self, from: &RelPath, to: &RelPath) {
        let mut g = lock(&self.sh.st);
        g.queue.iter_mut().for_each(|i| i.rebase(from, to));
    }

    // what the host sends first on a new link describes it before anything sent on that link, so
    // nothing goes out until the guest has taken that in
    pub fn pause(&self) {
        let mut g = lock(&self.sh.st);
        g.paused = true;
        g.stall_queue();
    }

    pub fn resume(&self) {
        {
            let mut g = lock(&self.sh.st);
            if std::mem::take(&mut g.paused) && !g.queue.is_empty() {
                g.backlog = g.next - 1;
                g.progress = Instant::now();
            }
        }
        self.sh.wake.notify_all();
        self.sh.done.notify_all();
    }

    // when a caller that began to wait for the ticket at `asked` gives up
    pub fn due(&self, t: Ticket, asked: Instant, limit: Duration) -> Instant {
        let g = lock(&self.sh.st);
        let time = g.item(t).map(|i| i.time);
        time.map_or(asked + limit, |t| t.end(asked, limit, g.patient()))
    }

    // for a Tag::Sync ticket; past the deadline the op is cancelled and its timeout is the answer
    pub fn wait(&self, t: Ticket, deadline: Instant) -> Result<Reply, RpcError> {
        self.wait_sent(t, deadline).res
    }

    pub fn wait_sent(&self, t: Ticket, deadline: Instant) -> Heard {
        let unheard = |e| Heard {
            res: Err(e),
            resent: false,
            on: None,
            at: Instant::now(),
        };
        let mut g = lock(&self.sh.st);
        loop {
            if let Some(r) = g.results.remove(&t) {
                return r;
            }
            let Some(time) = g.item(t).map(|i| i.time) else {
                return unheard(RpcError::Closed);
            };
            // what held the op up is not held against the host
            let deadline = if time.moved() {
                deadline.max(g.due(&time))
            } else {
                deadline
            };
            let now = Instant::now();
            if now >= deadline {
                drop(g);
                self.sh.cancel(t);
                return lock(&self.sh.st)
                    .results
                    .remove(&t)
                    .unwrap_or_else(|| unheard(RpcError::Timeout));
            }
            g = park(&self.sh.done, g, deadline - now);
        }
    }

    pub fn cancel(&self, t: Ticket) {
        self.sh.cancel(t);
    }

    // an op that went out once and came back may already have landed without the change, so it is never amended
    pub fn amend(
        &self,
        path: &RelPath,
        ver: Version,
        perm: Option<u16>,
        mtime_ns: Option<i64>,
    ) -> bool {
        let mut g = lock(&self.sh.st);
        for it in g.queue.iter_mut().rev() {
            if it.replays > 0 || it.not_before.is_some() {
                continue;
            }
            match &mut it.op {
                Op::Commit {
                    path: p,
                    new,
                    perm: cp,
                    mtime_ns: cm,
                    ..
                } if p == path && *new == ver => {
                    *cp = perm.or(*cp);
                    *cm = mtime_ns.or(*cm);
                    return true;
                }
                Op::SetAttr {
                    path: p,
                    expect: Expect::Is(v),
                    perm: sp,
                    mtime_ns: sm,
                } if p == path && *v == ver => {
                    *sp = perm.or(*sp);
                    *sm = mtime_ns.or(*sm);
                    return true;
                }
                _ => {}
            }
        }
        false
    }

    // waits for an op sent on a link that is gone to be back in the queue; false when it is not there
    pub fn regained(&self, t: Ticket) -> bool {
        let end = Instant::now() + BACK_WAIT;
        loop {
            {
                let g = lock(&self.sh.st);
                if g.find(t).is_some() {
                    return true;
                }
                if !g.pending(t) || Instant::now() >= end {
                    return false;
                }
            }
            std::thread::sleep(BUSY_MIN);
        }
    }

    // puts new content in the place of a queued creation, whose queued mode and times the new op
    // carries; None when it is on the wire or gone, else whether an earlier send may have landed
    pub fn replace(&self, t: Ticket, op: Op, payload: Payload) -> Option<bool> {
        let mut fires = Vec::new();
        let sent = {
            let mut g = lock(&self.sh.st);
            let it = g.queue.iter_mut().find(|i| i.ticket == t && i.durable)?;
            it.streamed = uploads(&op);
            it.op = op;
            it.payload = Arc::new(payload);
            let sent = !it.unsent();
            drop_with(&mut g, &mut fires, t, false);
            sent
        };
        self.sh.fire(fires);
        Some(sent)
    }

    // drops a creation that never went out with what follows it. false, and nothing dropped, when the
    // host may have heard of it or something else queued needs it
    pub fn withdraw(&self, t: Ticket) -> bool {
        let mut fires = Vec::new();
        {
            let mut g = lock(&self.sh.st);
            let Some(path) = g.own_path(t) else {
                return false;
            };
            let tied = |i: &Item| !i.follows(t) && i.ticket > t && touches(&i.op, &path);
            if g.queue.iter().any(tied) {
                return false;
            }
            drop_with(&mut g, &mut fires, t, true);
        }
        self.sh.fire(fires);
        self.sh.wake.notify_all();
        true
    }

    // gives a creation that never went out, and what follows it, another name. it goes behind all that
    // is queued, as the directory it moves to may be; its new ticket, or None with nothing changed
    pub fn retarget(&self, t: Ticket, to: &RelPath) -> Option<Ticket> {
        let ticket = {
            let mut g = lock(&self.sh.st);
            let path = g.own_path(t)?;
            let tied = |i: &Item| {
                let across = match &i.op {
                    Op::Rename { from, to: onto, .. } => [from, onto]
                        .iter()
                        .any(|p| path.starts_with(p) || to.starts_with(p)),
                    _ => false,
                };
                !i.follows(t)
                    && (across || touches(&i.op, &path) || !i.durable && touches(&i.op, to))
            };
            if g.queue.iter().any(tied) {
                return None;
            }
            let (own, rest): (VecDeque<Item>, _) = std::mem::take(&mut g.queue)
                .into_iter()
                .partition(|i| i.follows(t));
            g.queue = rest;
            let first = g.next;
            for mut it in own {
                rebase(&mut it.op, &path, to);
                it.ticket = g.next;
                it.after = it.after.map(|_| first);
                g.next += 1;
                g.queue.push_back(it);
            }
            first
        };
        self.sh.wake.notify_all();
        Some(ticket)
    }

    // ops already on the wire fail on their own
    pub fn drop_under(&self, dir: &RelPath) -> Vec<Ticket> {
        let mut fires = Vec::new();
        let mut gone = Vec::new();
        {
            let mut g = lock(&self.sh.st);
            let mut i = 0;
            while i < g.queue.len() {
                if below(&g.queue[i].op, dir)
                    && let Some(it) = g.queue.remove(i)
                {
                    gone.push(it.ticket);
                    let err = Err(RpcError::Wire(WireErr::NotFound));
                    complete(&mut g, &mut fires, it.ticket, it.sink, err);
                } else {
                    i += 1;
                }
            }
        }
        self.sh.fire(fires);
        if !gone.is_empty() {
            self.sh.wake.notify_all();
        }
        gone
    }

    pub fn is_closed(&self) -> bool {
        self.sh.is_closed()
    }

    // fails everything not yet answered with Closed and joins the sender; requests already sent are left to land
    pub fn close(&self) {
        let mut fires = Vec::new();
        {
            let mut g = lock(&self.sh.st);
            g.closed = true;
            g.replies.clear();
            let sent: Vec<Ticket> = g.flight.keys().copied().collect();
            for t in sent {
                if let Some(f) = leave(&mut g, t) {
                    complete(&mut g, &mut fires, t, f.item.sink, Err(RpcError::Closed));
                }
            }
            while let Some(it) = g.queue.pop_front() {
                complete(
                    &mut g,
                    &mut fires,
                    it.ticket,
                    it.sink,
                    Err(RpcError::Closed),
                );
            }
        }
        self.sh.wake.notify_all();
        self.sh.fire(fires);
        if let Some(j) = lock(&self.join).take() {
            let _ = j.join();
        }
    }
}

impl Drop for Pipe {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::rpc::ChunkSink;
    use crate::proto::Mk;
    use crossbeam_channel::{Receiver, unbounded};
    use std::fs::File;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    #[derive(Default)]
    struct Fake {
        script: Mutex<VecDeque<Result<Reply, RpcError>>>,
        log: Mutex<Vec<Op>>,
        held: Mutex<VecDeque<Done>>,
        dead: AtomicBool,
        // an upload on a slow link: a chunk waits until this is unset
        slow: AtomicBool,
        chunks: AtomicBool,
    }

    impl Fake {
        fn scripted(rs: Vec<Result<Reply, RpcError>>) -> Arc<Self> {
            let f = Arc::new(Self::default());
            lock(&f.script).extend(rs);
            f
        }

        fn names(&self) -> Vec<String> {
            lock(&self.log)
                .iter()
                .map(|o| match o {
                    Op::Remove { path, .. }
                    | Op::Commit { path, .. }
                    | Op::Mk { path, .. }
                    | Op::Rename { to: path, .. }
                    | Op::SetAttr { path, .. } => path.as_str().to_string(),
                    o => panic!("unexpected {o:?}"),
                })
                .collect()
        }

        fn sent(&self) -> usize {
            lock(&self.log).len()
        }

        fn held(&self) -> usize {
            lock(&self.held).len()
        }

        fn answer(&self, r: Result<Reply, RpcError>) {
            let d = lock(&self.held).pop_front().expect("nothing held");
            d(r);
        }

        // like a closed Rpc: what was sent fails with Closed and nothing more is accepted
        fn drop_link(&self) {
            self.dead.store(true, Ordering::SeqCst);
            let all: Vec<Done> = lock(&self.held).drain(..).collect();
            for d in all {
                d(Err(RpcError::Closed));
            }
        }
    }

    impl Remote for Fake {
        fn call(&self, _op: Op, _d: Instant) -> Result<Reply, RpcError> {
            Err(RpcError::Closed)
        }
        fn call_stream(
            &self,
            _op: Op,
            _s: Box<dyn ChunkSink>,
            _d: Instant,
        ) -> Result<Reply, RpcError> {
            Err(RpcError::Closed)
        }
        fn submit(&self, op: Op, done: Done) -> Result<ReqId, RpcError> {
            if self.dead.load(Ordering::SeqCst) {
                return Err(RpcError::Closed);
            }
            let next = lock(&self.script).pop_front();
            match next {
                Some(r) => done(r),
                None => lock(&self.held).push_back(done),
            }
            // logged last, so a counted send is already held
            let mut l = lock(&self.log);
            l.push(op);
            Ok(l.len() as ReqId)
        }
        fn submit_stream(
            &self,
            _op: Op,
            _s: Box<dyn ChunkSink>,
            _done: Done,
        ) -> Result<ReqId, RpcError> {
            Err(RpcError::Closed)
        }
        fn send_chunk(
            &self,
            _id: ReqId,
            _off: u64,
            _last: bool,
            _data: Vec<u8>,
        ) -> Result<(), RpcError> {
            self.chunks.store(true, Ordering::SeqCst);
            while self.slow.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(1));
            }
            Ok(())
        }
        fn cancel(&self, _id: ReqId) {}
    }

    fn meta() -> Meta {
        Meta {
            kind: Kind::File,
            perm: 0o644,
            size: 0,
            mtime_ns: 1,
            ctime_ns: 1,
            hash: None,
            link: None,
            git_ro: false,
        }
    }

    fn done() -> Result<Reply, RpcError> {
        Ok(Reply::Done { meta: meta() })
    }

    fn busy() -> Result<Reply, RpcError> {
        Err(RpcError::Wire(WireErr::Busy))
    }

    fn rm(name: &str) -> Op {
        Op::Remove {
            path: crate::proto::RelPath::new(name).unwrap(),
            expect: Expect::Any,
        }
    }

    fn upload(name: &str) -> (Op, Payload) {
        let op = Op::Commit {
            path: crate::proto::RelPath::new(name).unwrap(),
            base: Expect::Absent,
            new: Version {
                hash: [0; 32],
                size: 1,
            },
            perm: None,
            body: Body::Stream { len: 1 },
            sync: false,
            mtime_ns: None,
        };
        (
            op,
            Payload::File {
                fd: one_byte(),
                len: 1,
            },
        )
    }

    #[cfg(unix)]
    fn one_byte() -> OwnedFd {
        OwnedFd::from(File::open("/dev/zero").unwrap())
    }

    // windows has no /dev/zero: an unlinked one-byte file serves the same read
    #[cfg(windows)]
    fn one_byte() -> OwnedFd {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("proj-pipe-{}-{n}", std::process::id()));
        std::fs::write(&p, [0u8]).unwrap();
        let f = File::open(&p).unwrap();
        std::fs::remove_file(&p).unwrap();
        OwnedFd::from(f)
    }

    fn later() -> Instant {
        Instant::now() + Duration::from_secs(20)
    }

    fn until(what: &str, f: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(5);
        while !f() {
            assert!(Instant::now() < end, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn rig(first: &Arc<Fake>) -> (Arc<RemoteSlot>, Arc<Pipe>, Receiver<Landed>) {
        let slot = RemoteSlot::new();
        slot.set(Some(first.clone() as Arc<dyn Remote>));
        let (tx, rx) = unbounded();
        let pipe = Pipe::new(slot.clone(), tx).unwrap();
        (slot, pipe, rx)
    }

    fn push(p: &Pipe, name: &str) -> Ticket {
        p.push(rm(name), Payload::None, Tag::Sync, later()).unwrap()
    }

    fn is_done(r: Result<Reply, RpcError>) -> bool {
        matches!(r, Ok(Reply::Done { .. }))
    }

    #[test]
    fn the_answer_to_a_move_is_heard_while_an_upload_holds_the_link() {
        let fake = Arc::new(Fake::default());
        fake.slow.store(true, Ordering::SeqCst);
        let (_slot, pipe, _rx) = rig(&fake);
        let m = pipe
            .push(mv("a", "b", Expect::Any), Payload::None, Tag::Sync, later())
            .unwrap();
        until("the move to be sent", || fake.sent() == 1);
        let (op, body) = upload("big");
        let up = pipe.push(op, body, Tag::Sync, later()).unwrap();
        until("the upload", || fake.chunks.load(Ordering::SeqCst));
        fake.answer(done());
        let soon = Instant::now() + Duration::from_secs(2);
        assert!(is_done(pipe.wait(m, soon)));
        fake.slow.store(false, Ordering::SeqCst);
        fake.answer(done());
        assert!(is_done(pipe.wait(up, later())));
    }

    #[test]
    fn what_takes_whatever_is_there_takes_it_only_on_the_link_that_told_what_that_is() {
        let first = Fake::scripted(vec![done()]);
        let (slot, pipe, _rx) = rig(&first);
        let on = pipe.wait_sent(push(&pipe, "f"), later()).on;
        assert!(on.is_some());
        let wants = |f: &Fake| match lock(&f.log).last() {
            Some(
                Op::Rename { to_expect, .. }
                | Op::Remove {
                    expect: to_expect, ..
                },
            ) => *to_expect,
            o => panic!("unexpected {o:?}"),
        };
        for sure in [None, on] {
            let op = Op::Rename {
                from: RelPath::new("a").unwrap(),
                to: RelPath::new("b").unwrap(),
                from_expect: Expect::Absent,
                to_expect: Expect::Any,
                body: None,
            };
            let sent = first.sent();
            pipe.push_behind(op, Payload::None, later(), &[], sure)
                .unwrap();
            until("it to be sent", || first.sent() == sent + 1);
            let want = if sure.is_some() { Expect::Any } else { NOTHING };
            assert_eq!(wants(&first), want);
            if sure.is_none() {
                first.answer(done());
            }
        }
        slot.set(None);
        first.drop_link();
        let next = Arc::new(Fake::default());
        slot.set(Some(next.clone() as Arc<dyn Remote>));
        until("the replay", || next.sent() == 1);
        assert_eq!(wants(&next), NOTHING);
        next.answer(done());
    }

    #[test]
    fn a_move_whose_answer_was_read_after_its_link_dropped_does_not_go_again() {
        let fake = Arc::new(Fake::default());
        let (slot, pipe, _rx) = rig(&fake);
        let m = pipe
            .push(mv("a", "b", Expect::Any), Payload::None, Tag::Sync, later())
            .unwrap();
        let other = push(&pipe, "f");
        until("both to be sent", || fake.sent() == 2);
        // its answer is in the inbox, so only the other one fails with the link
        let answer = lock(&fake.held).pop_front().unwrap();
        slot.set(None);
        fake.drop_link();
        until("both to wait for a link", || {
            lock(&pipe.sh.st).flight.is_empty()
        });
        answer(done());
        let soon = Instant::now() + Duration::from_secs(2);
        assert!(is_done(pipe.wait(m, soon)));
        let next = Fake::scripted(vec![done()]);
        slot.set(Some(next.clone() as Arc<dyn Remote>));
        assert!(is_done(pipe.wait(other, later())));
        assert_eq!(next.names(), ["f"]);
    }

    #[test]
    fn ops_are_sent_in_ticket_order() {
        let fake = Fake::scripted((0..20).map(|_| done()).collect());
        let (_slot, pipe, _rx) = rig(&fake);
        let names: Vec<String> = (0..20).map(|i| format!("f{i}")).collect();
        let tickets: Vec<Ticket> = names.iter().map(|n| push(&pipe, n)).collect();
        assert!(tickets.windows(2).all(|w| w[0] < w[1]));
        for t in tickets {
            assert!(is_done(pipe.wait(t, later())));
        }
        assert_eq!(fake.names(), names);
    }

    #[test]
    fn busy_is_retried_in_place_without_reordering() {
        let fake = Fake::scripted(vec![busy(), done(), done(), done()]);
        let (_slot, pipe, _rx) = rig(&fake);
        let tickets: Vec<Ticket> = ["a", "b", "c"].iter().map(|n| push(&pipe, n)).collect();
        for t in tickets {
            assert!(is_done(pipe.wait(t, later())));
        }
        assert_eq!(fake.names(), ["a", "a", "b", "c"]);
    }

    #[test]
    fn busy_past_the_deadline_is_surfaced() {
        let fake = Fake::scripted((0..64).map(|_| busy()).collect());
        let (_slot, pipe, _rx) = rig(&fake);
        let dl = Instant::now() + Duration::from_millis(100);
        let t = pipe.push(rm("a"), Payload::None, Tag::Sync, dl).unwrap();
        assert!(matches!(
            pipe.wait(t, dl + Duration::from_secs(5)),
            Err(RpcError::Wire(WireErr::Busy))
        ));
    }

    #[test]
    fn unanswered_ops_replay_in_order_after_a_reconnect() {
        let first = Fake::scripted(Vec::new());
        let (slot, pipe, _rx) = rig(&first);
        let (a, b, c) = (push(&pipe, "a"), push(&pipe, "b"), push(&pipe, "c"));
        until("three sends", || first.held() == 3);
        first.answer(done());
        assert!(is_done(pipe.wait(a, later())));

        first.drop_link();
        let d = push(&pipe, "d");
        let second = Fake::scripted(vec![done(), done(), done()]);
        slot.set(Some(second.clone() as Arc<dyn Remote>));
        for t in [b, c, d] {
            assert!(is_done(pipe.wait(t, later())));
        }
        assert_eq!(first.names(), ["a", "b", "c"]);
        assert_eq!(second.names(), ["b", "c", "d"]);
    }

    fn told(p: &Pipe, op: Op) -> (Ticket, Receiver<Result<Reply, RpcError>>) {
        let (tx, rx) = crossbeam_channel::bounded(1);
        let done = Box::new(move |r| {
            let _ = tx.send(r);
        });
        let soon = Instant::now() + Duration::from_millis(50);
        (p.push_with(op, Payload::None, soon, done).unwrap(), rx)
    }

    #[test]
    fn an_op_nobody_waits_on_outlasts_its_deadline_and_any_number_of_links() {
        let first = Fake::scripted(Vec::new());
        let (slot, pipe, _rx) = rig(&first);
        let (_, answer) = told(&pipe, rm("a"));
        until("the send", || first.held() == 1);
        slot.set(None);
        first.drop_link();
        thread::sleep(Duration::from_millis(150));
        assert!(answer.try_recv().is_err(), "given up for its deadline");
        let second = Fake::scripted(Vec::new());
        slot.set(Some(second.clone() as Arc<dyn Remote>));
        until("the replay", || second.held() == 1);
        slot.set(None);
        second.drop_link();
        let third = Fake::scripted(vec![busy(), done()]);
        slot.set(Some(third.clone() as Arc<dyn Remote>));
        assert!(is_done(
            answer.recv_timeout(Duration::from_secs(5)).unwrap()
        ));
        assert_eq!(third.names(), ["a", "a"]);
    }

    fn mkdir(name: &str) -> Op {
        Op::Mk {
            path: RelPath::new(name).unwrap(),
            what: Mk::Dir { perm: 0o755 },
        }
    }

    // a chmod of what `made` creates
    fn chmod(p: &Pipe, name: &str, made: Ticket) -> Receiver<Result<Reply, RpcError>> {
        let (tx, rx) = crossbeam_channel::bounded(1);
        let op = Op::SetAttr {
            path: RelPath::new(name).unwrap(),
            expect: Expect::Dir,
            perm: Some(0o700),
            mtime_ns: None,
        };
        let done = Box::new(move |r, _| {
            let _ = tx.send(r);
        });
        p.push_told(op, Payload::None, later(), done, Some(made), None)
            .unwrap();
        rx
    }

    fn mv(from: &str, to: &str, from_expect: Expect) -> Op {
        Op::Rename {
            from: RelPath::new(from).unwrap(),
            to: RelPath::new(to).unwrap(),
            from_expect,
            to_expect: Expect::Absent,
            body: None,
        }
    }

    fn paths(fake: &Fake) -> Vec<String> {
        let log = lock(&fake.log);
        log.iter()
            .map(|o| match o {
                Op::Rename { from, to, .. } => format!("{}>{}", from.as_str(), to.as_str()),
                Op::Mk { path, .. } | Op::Commit { path, .. } | Op::Remove { path, .. } => {
                    path.as_str().to_string()
                }
                Op::SetAttr { path, .. } => format!("attr {}", path.as_str()),
                o => panic!("unexpected {o:?}"),
            })
            .collect()
    }

    #[test]
    fn a_creation_that_never_went_out_is_withdrawn_with_what_followed_it() {
        let fake = Fake::scripted(Vec::new());
        let (slot, pipe, _rx) = rig(&fake);
        slot.set(None);
        let (other, _kept) = told(&pipe, mkdir("e"));
        let (d, made) = told(&pipe, mkdir("d"));
        let set = chmod(&pipe, "d", d);
        assert!(!pipe.withdraw(d + 100));
        assert!(pipe.withdraw(d));
        for r in [made, set] {
            assert!(is_done(r.recv_timeout(Duration::from_secs(5)).unwrap()));
        }
        assert_eq!(fake.sent(), 0);
        slot.set(Some(fake.clone() as Arc<dyn Remote>));
        until("the one that was kept", || fake.sent() == 1);
        assert_eq!(paths(&fake), ["e"]);
        assert!(!pipe.withdraw(other), "on the wire");
    }

    #[test]
    fn withdrawing_goes_by_the_creation_not_by_its_name() {
        let fake = Fake::scripted(Vec::new());
        let (slot, pipe, _rx) = rig(&fake);
        slot.set(None);
        let (first, _a) = told(&pipe, mkdir("x"));
        let (second, _b) = told(&pipe, mkdir("x"));
        assert!(!pipe.withdraw(first), "a later op at the name needs it");
        assert!(pipe.withdraw(second));
        assert!(pipe.withdraw(first));
    }

    #[test]
    fn a_creation_renamed_before_it_went_out_goes_behind_the_directory_it_moved_to() {
        let fake = Fake::scripted(Vec::new());
        let (slot, pipe, _rx) = rig(&fake);
        slot.set(None);
        let (l, _l) = told(&pipe, mkdir("l"));
        let _set = chmod(&pipe, "l", l);
        let (_, _d) = told(&pipe, mkdir("d"));
        let to = RelPath::new("d/m").unwrap();
        let moved = pipe.retarget(l, &to).unwrap();
        assert!(pipe.retarget(l, &to).is_none(), "it has another ticket now");
        slot.set(Some(fake.clone() as Arc<dyn Remote>));
        until("three sends", || fake.sent() == 3);
        assert_eq!(paths(&fake), ["d", "d/m", "attr d/m"]);
        assert!(pipe.retarget(moved, &to).is_none(), "on the wire");
    }

    #[test]
    fn a_creation_that_may_have_landed_is_neither_withdrawn_nor_renamed() {
        let first = Fake::scripted(Vec::new());
        let (slot, pipe, _rx) = rig(&first);
        let (t, _made) = told(&pipe, mkdir("d"));
        until("the send", || first.held() == 1);
        slot.set(None);
        first.drop_link();
        assert!(pipe.regained(t));
        assert!(!pipe.withdraw(t));
        assert!(pipe.retarget(t, &RelPath::new("e").unwrap()).is_none());
    }

    #[test]
    fn nothing_is_sent_while_the_guest_catches_up() {
        let fake = Fake::scripted(vec![done()]);
        let (_slot, pipe, _rx) = rig(&fake);
        pipe.pause();
        let t = push(&pipe, "a");
        thread::sleep(Duration::from_millis(100));
        assert_eq!(fake.sent(), 0);
        pipe.resume();
        assert!(is_done(pipe.wait(t, later())));
    }

    fn pending(p: &Pipe) -> (usize, usize) {
        let g = lock(&p.sh.st);
        (g.held(true), g.held(false))
    }

    #[test]
    fn creations_queue_no_deeper_than_the_window_while_the_host_is_there() {
        let fake = Fake::scripted(Vec::new());
        let (slot, pipe, _rx) = rig(&fake);
        let new = |i: usize, limit| {
            let by = Instant::now() + Duration::from_millis(limit);
            let done = Box::new(|_, _| {});
            pipe.push_told(mkdir(&format!("d{i}")), Payload::None, by, done, None, None)
        };
        for i in 0..WINDOW {
            new(i, 5000).unwrap();
        }
        assert_eq!(new(WINDOW, 60), Err(libc::EIO));
        assert_eq!(pending(&pipe), (WINDOW, 0));
        push(&pipe, "waited for");
        assert_eq!(pending(&pipe), (WINDOW, 1));
        slot.set(None);
        for i in WINDOW..WINDOW * 3 {
            new(i, 5000).unwrap();
        }
        assert_eq!(pending(&pipe), (WINDOW * 3, 1));
    }

    // more creations than fit on the wire at once, made with no link, and a link that has them all unanswered
    fn backlog(limit: Duration) -> (Arc<Fake>, Arc<Pipe>, Ticket, Instant) {
        let slot = RemoteSlot::new();
        let (tx, _rx) = unbounded();
        let pipe = Pipe::new(slot.clone(), tx).unwrap();
        for i in 0..WINDOW {
            told(&pipe, mkdir(&format!("d{i}")));
        }
        pipe.pause();
        let fake = Fake::scripted(Vec::new());
        slot.set(Some(fake.clone() as Arc<dyn Remote>));
        pipe.resume();
        until("a full wire", || fake.held() == WINDOW);
        let by = Instant::now() + limit;
        let t = pipe.push(rm("f"), Payload::None, Tag::Sync, by).unwrap();
        (fake, pipe, t, by)
    }

    #[test]
    fn a_waiter_behind_a_backlog_gets_its_whole_time_once_it_is_sent() {
        let limit = Duration::from_secs(1);
        let (fake, pipe, t, by) = backlog(limit);
        thread::scope(|s| {
            let h = s.spawn(|| pipe.wait(t, by));
            // a backlog that goes out one by one, for longer than the waiter has
            for _ in 0..6 {
                thread::sleep(limit / 4);
                fake.answer(busy());
            }
            assert!(!h.is_finished(), "gave up behind the backlog");
            // nor would an fsync that waits for one of the queued creations
            assert!(pipe.due(t, by - limit, limit) > by);
            until("all of it on the wire", || fake.held() == WINDOW);
            for _ in 0..WINDOW {
                fake.answer(done());
            }
            until("the waiter's op", || fake.held() == 1);
            fake.answer(done());
            assert!(is_done(h.join().unwrap()));
        });
        until("all answered", || pending(&pipe) == (0, 0));
    }

    #[test]
    fn a_waiter_the_host_leaves_unanswered_gives_up_after_its_time_on_the_wire() {
        let limit = Duration::from_millis(150);
        let (fake, pipe, t, by) = backlog(limit);
        for _ in 0..WINDOW {
            fake.answer(done());
        }
        until("the waiter's op", || fake.held() == 1);
        let began = Instant::now();
        assert!(matches!(pipe.wait(t, by), Err(RpcError::Timeout)));
        assert!(began.elapsed() < limit * 10);
    }

    #[test]
    fn a_waiter_behind_a_backlog_the_host_is_silent_on_gives_up_as_ever() {
        let limit = Duration::from_millis(150);
        let (fake, pipe, t, by) = backlog(limit);
        let began = Instant::now();
        assert!(matches!(pipe.wait(t, by), Err(RpcError::Timeout)));
        assert!(began.elapsed() < limit * 10);
        assert_eq!(fake.held(), WINDOW);
    }

    #[test]
    fn no_wait_is_put_off_for_ever() {
        let (t0, limit) = (Instant::now(), Duration::from_secs(10));
        let last = t0 + limit + STALL_MAX;
        let mut p = Patience::new(t0, t0 + limit);
        let due = |p: &Patience, patient| p.end(t0, limit, patient);
        assert_eq!(due(&p, None), t0 + limit);
        p.stalled = true;
        assert_eq!(due(&p, None), last);
        assert_eq!(due(&p, Some(t0 + limit)), t0 + limit * 2);
        assert_eq!(due(&p, Some(t0 + STALL_MAX * 2)), last);
        p.go_on(t0 + limit);
        assert_eq!(due(&p, None), t0 + limit * 2);
        p.stalled = true;
        p.go_on(t0 + STALL_MAX * 2);
        assert_eq!(due(&p, None), last);
    }

    #[test]
    fn waiters_do_not_give_up_while_the_guest_catches_up() {
        let (slot, limit) = (RemoteSlot::new(), Duration::from_millis(100));
        let (tx, _rx) = unbounded();
        let pipe = Pipe::new(slot.clone(), tx).unwrap();
        let ask = |name| {
            let by = Instant::now() + limit;
            let t = pipe.push(rm(name), Payload::None, Tag::Sync, by).unwrap();
            pipe.wait(t, by)
        };
        assert!(ask("no link").is_err());
        thread::scope(|s| {
            let early = s.spawn(|| ask("early"));
            until("the push", || pending(&pipe).1 == 1);
            pipe.pause();
            let fake = Fake::scripted(vec![done(), done()]);
            slot.set(Some(fake.clone() as Arc<dyn Remote>));
            let late = s.spawn(|| ask("late"));
            thread::sleep(limit * 4);
            assert_eq!(fake.sent(), 0);
            pipe.resume();
            assert!(is_done(early.join().unwrap()));
            assert!(is_done(late.join().unwrap()));
        });
        // a link lost before that is over holds nobody longer than having none
        pipe.pause();
        slot.set(None);
        let began = Instant::now();
        assert!(ask("lost").is_err());
        assert!(began.elapsed() < limit * 20);
    }

    #[test]
    fn an_op_that_waited_for_the_link_stays_until_the_guest_has_caught_up() {
        let slot = RemoteSlot::new();
        let (tx, _rx) = unbounded();
        let pipe = Pipe::new(slot.clone(), tx).unwrap();
        let (_, _hears) = told(&pipe, mkdir("a"));
        thread::sleep(POLL * 2);
        pipe.pause();
        let fake = Fake::scripted(vec![done()]);
        slot.set(Some(fake.clone() as Arc<dyn Remote>));
        thread::sleep(POLL * 3);
        assert_eq!(fake.sent(), 0);
        pipe.resume();
        until("the op", || fake.sent() == 1);
    }

    #[test]
    fn an_op_a_dead_link_would_not_take_was_never_sent() {
        let first = Fake::scripted(Vec::new());
        first.drop_link();
        let (_slot, pipe, _rx) = rig(&first);
        let (t, _hears) = told(&pipe, mkdir("a"));
        until("the creation to be free again", || pipe.withdraw(t));

        let by = Instant::now() + Duration::from_millis(100);
        let op = mv("d", "e", Expect::Dir);
        let t = pipe.push(op, Payload::None, Tag::Sync, by).unwrap();
        let heard = pipe.wait_sent(t, by);
        let (r, may_have_landed) = (heard.res, heard.resent);
        assert!(r.is_err() && !may_have_landed);
    }

    #[test]
    fn a_directory_rename_goes_once_what_was_made_in_it_is_answered_and_takes_the_rest_along() {
        let fake = Fake::scripted(Vec::new());
        let (_slot, pipe, _rx) = rig(&fake);
        let (_, _d) = told(&pipe, mkdir("d"));
        let (_, _e) = told(&pipe, mkdir("d/e"));
        let op = mv("d", "z", Expect::Dir);
        let t = pipe.push(op, Payload::None, Tag::Sync, later()).unwrap();
        let (_, _late) = told(&pipe, mkdir("d/late"));
        until("two sends", || fake.held() == 2);
        thread::sleep(Duration::from_millis(50));
        assert_eq!(paths(&fake), ["d", "d/e"]);
        fake.answer(done());
        fake.answer(done());
        until("the rename", || fake.held() == 1);
        thread::sleep(Duration::from_millis(50));
        assert_eq!(paths(&fake), ["d", "d/e", "d>z"]);
        fake.answer(done());
        assert!(is_done(pipe.wait(t, later())));
        until("the late one", || fake.held() == 1);
        assert_eq!(paths(&fake), ["d", "d/e", "d>z", "z/late"]);
    }

    #[test]
    fn a_file_renamed_by_its_version_follows_its_commit_without_waiting() {
        let fake = Fake::scripted(Vec::new());
        let (_slot, pipe, _rx) = rig(&fake);
        let (op, payload) = upload("tmp");
        let made = pipe.push(op, payload, Tag::Sync, later()).unwrap();
        let op = mv("tmp", "f", Expect::Is(the_version()));
        let t = pipe.push(op, Payload::None, Tag::Sync, later()).unwrap();
        until("both on the wire", || fake.held() == 2);
        answer_all(&fake, &pipe, vec![made, t]);
    }

    #[test]
    fn a_mode_sent_behind_a_creation_the_host_was_busy_for_goes_again_behind_it() {
        let fake = Fake::scripted(Vec::new());
        let (_slot, pipe, _rx) = rig(&fake);
        let (d, made) = told(&pipe, mkdir("d"));
        let set = chmod(&pipe, "d", d);
        until("both", || fake.held() == 2);
        fake.answer(busy());
        fake.answer(Err(RpcError::Wire(WireErr::NotFound)));
        until("both again", || fake.sent() == 4);
        assert_eq!(paths(&fake)[2..], ["d", "attr d"]);
        fake.answer(done());
        fake.answer(done());
        for r in [made, set] {
            assert!(is_done(r.recv_timeout(Duration::from_secs(5)).unwrap()));
        }
    }

    #[test]
    fn a_symlinks_date_goes_for_real_once_the_host_has_that_one_and_before_anything_newer() {
        let to = |t: &str| Some(LinkTarget::new(t).unwrap());
        let has = |t: &str| {
            let link = Meta {
                kind: Kind::Symlink,
                link: to(t),
                ..removed(Expect::Any)
            };
            Ok(Reply::Conflict {
                current: Some(link),
                inline: None,
            })
        };
        let by = |f: &Fake| {
            let log = lock(&f.log);
            let by = |op: &Op| match op {
                Op::SetAttr { expect, .. } => Some(*expect),
                _ => None,
            };
            log.iter().map(by).collect::<Vec<_>>()
        };
        let set = |pipe: &Pipe| {
            let (tx, rx) = crossbeam_channel::bounded(1);
            let op = Op::SetAttr {
                path: RelPath::new("l").unwrap(),
                expect: Expect::Any,
                perm: None,
                mtime_ns: Some(5),
            };
            let heard = Box::new(move |r, _| {
                let _ = tx.send(r);
            });
            let link = to("one");
            pipe.push_told(op, Payload::None, later(), heard, None, link)
                .unwrap();
            rx
        };
        let first = Fake::scripted(Vec::new());
        let (slot, pipe, _rx) = rig(&first);
        let date = set(&pipe);
        let gone = push(&pipe, "l");
        until("the question", || first.sent() == 1);
        first.answer(has("one"));
        until("the date", || first.sent() == 2);
        assert_eq!(by(&first), [Some(NOTHING), Some(Expect::Any)]);
        // what the host said there counts for nothing on the next link
        slot.set(None);
        first.drop_link();
        let second = Fake::scripted(vec![has("one"), done(), done()]);
        slot.set(Some(second.clone() as Arc<dyn Remote>));
        let soon = Duration::from_secs(5);
        assert!(is_done(date.recv_timeout(soon).unwrap()));
        assert!(is_done(pipe.wait(gone, later())));
        assert_eq!(by(&second), [Some(NOTHING), Some(Expect::Any), None]);

        let other = Fake::scripted(vec![has("two")]);
        let (_slot, pipe, _rx) = rig(&other);
        let r = set(&pipe).recv_timeout(soon).unwrap();
        assert!(matches!(r, Ok(Reply::Conflict { .. })), "{r:?}");
        assert_eq!(by(&other), [Some(NOTHING)]);
    }

    #[test]
    fn a_replayed_delete_stays_ahead_of_the_create_of_its_path() {
        let first = Fake::scripted(Vec::new());
        let (slot, pipe, _rx) = rig(&first);
        let gone = push(&pipe, "p");
        let (op, payload) = upload("p");
        let made = pipe.push(op, payload, Tag::Sync, later()).unwrap();
        until("both sends", || first.held() == 2);
        first.drop_link();
        let second = Fake::scripted(vec![Err(RpcError::Wire(WireErr::NotFound)), done()]);
        slot.set(Some(second.clone() as Arc<dyn Remote>));
        assert!(is_done(pipe.wait(gone, later())));
        assert!(is_done(pipe.wait(made, later())));
        let kinds: Vec<bool> = lock(&second.log)
            .iter()
            .map(|op| matches!(op, Op::Remove { .. }))
            .collect();
        assert_eq!(kinds, [true, false]);
    }

    #[test]
    fn an_op_is_replayed_once() {
        let first = Fake::scripted(Vec::new());
        let (slot, pipe, _rx) = rig(&first);
        let t = push(&pipe, "a");
        until("the send", || first.held() == 1);
        first.drop_link();
        let second = Fake::scripted(Vec::new());
        slot.set(Some(second.clone() as Arc<dyn Remote>));
        until("the replay", || second.held() == 1);
        second.drop_link();
        let third = Fake::scripted(vec![done()]);
        slot.set(Some(third.clone() as Arc<dyn Remote>));
        assert!(matches!(pipe.wait(t, later()), Err(RpcError::Closed)));
        assert_eq!(third.sent(), 0);
    }

    #[test]
    fn a_replayed_remove_answered_not_found_counts_as_done() {
        let first = Fake::scripted(Vec::new());
        let (slot, pipe, _rx) = rig(&first);
        let t = push(&pipe, "gone");
        until("the send", || first.held() == 1);
        first.drop_link();
        let second = Fake::scripted(vec![Err(RpcError::Wire(WireErr::NotFound))]);
        slot.set(Some(second.clone() as Arc<dyn Remote>));
        assert!(is_done(pipe.wait(t, later())));
        assert_eq!(second.names(), ["gone"]);
    }

    #[test]
    fn a_remove_answered_not_found_the_first_time_is_an_error() {
        let fake = Fake::scripted(vec![Err(RpcError::Wire(WireErr::NotFound))]);
        let (_slot, pipe, _rx) = rig(&fake);
        let t = push(&pipe, "gone");
        assert!(matches!(
            pipe.wait(t, later()),
            Err(RpcError::Wire(WireErr::NotFound))
        ));
    }

    #[test]
    fn streamed_uploads_in_flight_stay_at_the_cap() {
        let fake = Fake::scripted(Vec::new());
        let (_slot, pipe, _rx) = rig(&fake);
        let tickets: Vec<Ticket> = (0..=STREAMS)
            .map(|i| {
                let (op, payload) = upload(&format!("u{i}"));
                pipe.push(op, payload, Tag::Sync, later()).unwrap()
            })
            .collect();
        until("the cap", || fake.sent() == STREAMS);
        thread::sleep(Duration::from_millis(150));
        assert_eq!(
            fake.sent(),
            STREAMS,
            "the next upload waits for one to finish"
        );
        fake.answer(done());
        until("the last upload", || fake.sent() == STREAMS + 1);
        for _ in 0..STREAMS {
            fake.answer(done());
        }
        for t in tickets {
            assert!(is_done(pipe.wait(t, later())));
        }
    }

    #[test]
    fn an_op_behind_a_capped_upload_keeps_its_place() {
        let fake = Fake::scripted(Vec::new());
        let (_slot, pipe, _rx) = rig(&fake);
        for i in 0..=STREAMS {
            let (op, payload) = upload(&format!("u{i}"));
            pipe.push(op, payload, Tag::Sync, later()).unwrap();
        }
        push(&pipe, "after");
        until("the cap", || fake.sent() == STREAMS);
        thread::sleep(Duration::from_millis(100));
        assert_eq!(fake.sent(), STREAMS);
        fake.answer(done());
        until("the rest", || fake.sent() == STREAMS + 2);
        let names = fake.names();
        assert_eq!(names[STREAMS], format!("u{STREAMS}"));
        assert_eq!(names[STREAMS + 1], "after");
    }

    #[test]
    fn push_blocks_at_the_window_and_resumes() {
        let fake = Fake::scripted(Vec::new());
        let (_slot, pipe, _rx) = rig(&fake);
        for i in 0..WINDOW {
            push(&pipe, &format!("w{i}"));
        }
        let (tx, rx) = crossbeam_channel::bounded(1);
        let blocked = Arc::new(AtomicBool::new(true));
        let h = {
            let (pipe, blocked) = (pipe.clone(), blocked.clone());
            thread::spawn(move || {
                let r = pipe.push(rm("over"), Payload::None, Tag::Sync, later());
                blocked.store(false, Ordering::SeqCst);
                let _ = tx.send(r);
            })
        };
        thread::sleep(Duration::from_millis(150));
        assert!(
            blocked.load(Ordering::SeqCst),
            "push returned with a full window"
        );
        until("a send", || fake.held() >= 1);
        fake.answer(done());
        let r = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(r.is_ok());
        h.join().unwrap();
    }

    #[test]
    fn a_full_window_gives_up_at_the_deadline() {
        let fake = Fake::scripted(Vec::new());
        let (_slot, pipe, _rx) = rig(&fake);
        for i in 0..WINDOW {
            push(&pipe, &format!("w{i}"));
        }
        let dl = Instant::now() + Duration::from_millis(50);
        assert_eq!(
            pipe.push(rm("over"), Payload::None, Tag::Sync, dl),
            Err(libc::EIO)
        );
    }

    #[test]
    fn close_fails_pending_waiters_and_later_pushes() {
        let fake = Fake::scripted(Vec::new());
        let (_slot, pipe, _rx) = rig(&fake);
        let sent = push(&pipe, "sent");
        until("the send", || fake.held() == 1);
        let queued = pipe
            .push(rm("q"), Payload::None, Tag::Sync, later())
            .unwrap();
        let waiters: Vec<_> = [sent, queued]
            .into_iter()
            .map(|t| {
                let p = pipe.clone();
                thread::spawn(move || p.wait(t, later()))
            })
            .collect();
        thread::sleep(Duration::from_millis(50));
        pipe.close();
        for w in waiters {
            assert!(matches!(w.join().unwrap(), Err(RpcError::Closed)));
        }
        assert_eq!(
            pipe.push(rm("late"), Payload::None, Tag::Sync, later()),
            Err(libc::EIO)
        );
    }

    #[test]
    fn other_tags_complete_on_the_landed_channel() {
        let fake = Fake::scripted(vec![done(), Err(RpcError::Wire(WireErr::Denied))]);
        let (_slot, pipe, rx) = rig(&fake);
        let a = pipe
            .push(rm("a"), Payload::None, Tag::Staged(7), later())
            .unwrap();
        let b = pipe
            .push(rm("b"), Payload::None, Tag::Node(9), later())
            .unwrap();
        let first = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let second = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!((first.ticket, first.tag), (a, Tag::Staged(7)));
        assert!(is_done(first.res));
        assert_eq!((second.ticket, second.tag), (b, Tag::Node(9)));
        assert!(matches!(second.res, Err(RpcError::Wire(WireErr::Denied))));
    }

    #[test]
    fn push_with_hands_the_answer_to_its_callback() {
        let fake = Fake::scripted(vec![done()]);
        let (_slot, pipe, _rx) = rig(&fake);
        let (tx, rx) = crossbeam_channel::bounded(1);
        pipe.push_with(
            rm("a"),
            Payload::None,
            later(),
            Box::new(move |r| {
                let _ = tx.send(r);
            }),
        )
        .unwrap();
        assert!(is_done(rx.recv_timeout(Duration::from_secs(5)).unwrap()));
    }

    #[test]
    fn cancel_completes_a_sent_op_with_a_timeout() {
        let fake = Fake::scripted(Vec::new());
        let (_slot, pipe, _rx) = rig(&fake);
        let t = push(&pipe, "a");
        until("the send", || fake.held() == 1);
        pipe.cancel(t);
        assert!(matches!(pipe.wait(t, later()), Err(RpcError::Timeout)));
    }

    #[test]
    fn a_late_answer_to_a_timed_out_op_is_dropped() {
        let fake = Fake::scripted(Vec::new());
        let (_slot, pipe, _rx) = rig(&fake);
        let t = pipe
            .push(
                rm("a"),
                Payload::None,
                Tag::Sync,
                Instant::now() + Duration::from_millis(60),
            )
            .unwrap();
        assert!(matches!(pipe.wait(t, later()), Err(RpcError::Timeout)));
        fake.answer(done());
        let next = push(&pipe, "b");
        until("the next send", || fake.held() == 1);
        fake.answer(done());
        assert!(is_done(pipe.wait(next, later())));
    }

    // the shutdown hang: an unmount waits on a release whose op waits for a link the stopped dialer never brings
    #[test]
    fn ops_stop_waiting_for_a_link_once_none_can_come() {
        let fake = Fake::scripted(Vec::new());
        let (slot, pipe, _rx) = rig(&fake);
        slot.set(None);
        let queued = push(&pipe, "q");
        let p = pipe.clone();
        let waiter = thread::spawn(move || {
            let t0 = Instant::now();
            (p.wait(queued, later()), t0.elapsed())
        });
        thread::sleep(Duration::from_millis(100));
        slot.close();
        let (r, took) = waiter.join().unwrap();
        assert!(matches!(r, Err(RpcError::Closed)), "{r:?}");
        assert!(took < Duration::from_secs(2), "waited {took:?}");
        let t0 = Instant::now();
        let late = push(&pipe, "late");
        assert!(matches!(pipe.wait(late, later()), Err(RpcError::Closed)));
        assert!(t0.elapsed() < Duration::from_secs(2));
        assert_eq!(fake.sent(), 0);
    }

    #[test]
    fn a_link_lost_after_the_last_one_fails_its_ops_at_once() {
        let fake = Fake::scripted(Vec::new());
        let (slot, pipe, _rx) = rig(&fake);
        slot.close();
        let (a, b) = (push(&pipe, "a"), push(&pipe, "b"));
        until("two sends", || fake.held() == 2);
        let t0 = Instant::now();
        slot.set(None);
        fake.drop_link();
        assert!(matches!(pipe.wait(a, later()), Err(RpcError::Closed)));
        assert!(matches!(pipe.wait(b, later()), Err(RpcError::Closed)));
        assert!(t0.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn the_last_link_still_carries_ops() {
        let fake = Fake::scripted(vec![done()]);
        let (slot, pipe, _rx) = rig(&fake);
        slot.close();
        let t = push(&pipe, "a");
        assert!(is_done(pipe.wait(t, later())));
        assert_eq!(fake.names(), ["a"]);
    }

    fn the_version() -> Version {
        Version {
            hash: [0; 32],
            size: 1,
        }
    }

    // the first STREAMS uploads fill the cap, so whatever is pushed after them stays queued
    fn fill(pipe: &Pipe, first: &str) -> Vec<Ticket> {
        (0..STREAMS)
            .map(|i| {
                let name = if i == 0 {
                    first.to_string()
                } else {
                    format!("u{i}")
                };
                let (op, payload) = upload(&name);
                pipe.push(op, payload, Tag::Sync, later()).unwrap()
            })
            .collect()
    }

    fn answer_all(fake: &Fake, pipe: &Pipe, tickets: Vec<Ticket>) {
        while fake.held() > 0 {
            fake.answer(done());
        }
        for t in tickets {
            assert!(is_done(pipe.wait(t, later())));
        }
    }

    #[test]
    fn a_delta_the_host_cannot_build_on_is_sent_again_whole() {
        let refused = || Err(RpcError::Wire(WireErr::Invalid));
        let fake = Fake::scripted(vec![refused(), done(), refused(), refused()]);
        let (_slot, pipe, _rx) = rig(&fake);
        let edit = |name: &str| {
            let (mut op, _) = upload(name);
            let ops = vec![DeltaOp::Copy { off: 0, len: 5 }];
            if let Op::Commit { body, .. } = &mut op {
                *body = Body::Delta {
                    ops: ops.clone(),
                    data_len: 0,
                };
            }
            let payload = Payload::Literals {
                new: b"whole".to_vec(),
                ops,
                data_len: 0,
            };
            pipe.push(op, payload, Tag::Sync, later()).unwrap()
        };
        assert!(is_done(pipe.wait(edit("a"), later())));
        // refused whole as well, it is refused for good
        assert!(matches!(
            pipe.wait(edit("b"), later()),
            Err(RpcError::Wire(WireErr::Invalid))
        ));
        let bodies: Vec<bool> = lock(&fake.log)
            .iter()
            .map(|op| {
                matches!(
                    op,
                    Op::Commit {
                        body: Body::Stream { len: 5 },
                        ..
                    }
                )
            })
            .collect();
        assert_eq!(bodies, [false, true, false, true]);
    }

    #[test]
    fn amend_folds_a_mode_and_mtime_into_an_unsent_commit() {
        let fake = Fake::scripted(Vec::new());
        let (_slot, pipe, _rx) = rig(&fake);
        let mut tickets = fill(&pipe, "first");
        until("the cap", || fake.sent() == STREAMS);
        let (op, payload) = upload("late");
        tickets.push(pipe.push(op, payload, Tag::Sync, later()).unwrap());
        let late = RelPath::new("late").unwrap();
        let ver = the_version();

        assert!(pipe.amend(&late, ver, Some(0o600), None));
        assert!(pipe.amend(&late, ver, None, Some(77)));
        assert!(!pipe.amend(&RelPath::new("other").unwrap(), ver, Some(1), None));
        let other = Version {
            hash: [1; 32],
            size: 1,
        };
        assert!(!pipe.amend(&late, other, Some(1), None));

        fake.answer(done());
        until("the last upload", || fake.sent() == STREAMS + 1);
        match lock(&fake.log).last() {
            Some(Op::Commit { perm, mtime_ns, .. }) => {
                assert_eq!((*perm, *mtime_ns), (Some(0o600), Some(77)))
            }
            o => panic!("unexpected {o:?}"),
        }
        assert!(
            !pipe.amend(&late, ver, Some(0o644), None),
            "a sent commit is not amended"
        );
        answer_all(&fake, &pipe, tickets);
    }

    #[test]
    fn amend_folds_into_an_unsent_setattr_that_expects_the_version() {
        let fake = Fake::scripted(Vec::new());
        let (_slot, pipe, _rx) = rig(&fake);
        let mut tickets = fill(&pipe, "first");
        until("the cap", || fake.sent() == STREAMS);
        let (op, payload) = upload("late");
        tickets.push(pipe.push(op, payload, Tag::Sync, later()).unwrap());
        let p = RelPath::new("p").unwrap();
        let ver = the_version();
        let attr = Op::SetAttr {
            path: p.clone(),
            expect: Expect::Is(ver),
            perm: Some(0o600),
            mtime_ns: None,
        };
        tickets.push(pipe.push(attr, Payload::None, Tag::Sync, later()).unwrap());

        assert!(pipe.amend(&p, ver, None, Some(9)));
        let other = Version {
            hash: [2; 32],
            size: 1,
        };
        assert!(!pipe.amend(&p, other, None, Some(1)));
        fake.answer(done());
        until("the setattr", || fake.sent() == STREAMS + 2);
        match lock(&fake.log).last() {
            Some(Op::SetAttr { perm, mtime_ns, .. }) => {
                assert_eq!((*perm, *mtime_ns), (Some(0o600), Some(9)))
            }
            o => panic!("unexpected {o:?}"),
        }
        assert!(!pipe.amend(&p, ver, Some(1), None));
        answer_all(&fake, &pipe, tickets);
    }

    #[test]
    fn drop_under_removes_unsent_descendants_and_leaves_sent_ones() {
        let fake = Fake::scripted(Vec::new());
        let (_slot, pipe, _rx) = rig(&fake);
        let mut tickets = fill(&pipe, "d/sent");
        until("the cap", || fake.sent() == STREAMS);
        let (op, payload) = upload("d/a");
        let a = pipe.push(op, payload, Tag::Sync, later()).unwrap();
        let b = push(&pipe, "d/b");
        let (tx, rx) = crossbeam_channel::bounded(1);
        let mk = Op::Mk {
            path: RelPath::new("d/m").unwrap(),
            what: Mk::Dir { perm: 0o755 },
        };
        let cb = Box::new(move |r| {
            let _ = tx.send(r);
        });
        pipe.push_with(mk, Payload::None, later(), cb).unwrap();
        tickets.push(push(&pipe, "d"));
        tickets.push(push(&pipe, "e/x"));

        let mut gone = pipe.drop_under(&RelPath::new("d").unwrap());
        gone.sort();
        assert_eq!(gone.len(), 3);
        assert!(gone.contains(&a) && gone.contains(&b));
        for t in [a, b] {
            assert!(matches!(
                pipe.wait(t, later()),
                Err(RpcError::Wire(WireErr::NotFound))
            ));
        }
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            Err(RpcError::Wire(WireErr::NotFound))
        ));
        until("the rest", || fake.sent() == STREAMS + 2);
        let names = fake.names();
        assert_eq!(names[0], "d/sent");
        assert_eq!(names[STREAMS..], ["d", "e/x"]);
        answer_all(&fake, &pipe, tickets);
    }

    fn lone(op: Op, at: Instant) -> State {
        let item = Item {
            ticket: 1,
            op,
            payload: Arc::new(Payload::None),
            sink: Sink::Wait,
            durable: false,
            after: None,
            sure: None,
            symlink: None,
            queued: at,
            time: Patience::new(at, at),
            streamed: false,
            replays: 0,
            backoff: BUSY_MIN,
            not_before: None,
        };
        State {
            next: 2,
            epoch: 0,
            paused: false,
            backlog: 0,
            progress: at,
            stalls: false,
            queue: VecDeque::from([item]),
            flight: BTreeMap::new(),
            replies: VecDeque::new(),
            results: FxHashMap::default(),
            streams: 0,
            waiters: BTreeSet::from([1]),
            durables: 0,
            closed: false,
        }
    }

    fn commit_op(base: Expect, sync: bool) -> Op {
        Op::Commit {
            path: RelPath::new("f").unwrap(),
            base,
            new: the_version(),
            perm: Some(0o644),
            body: Body::Empty,
            sync,
            mtime_ns: None,
        }
    }

    #[test]
    fn only_a_lone_unsynced_new_file_commit_lingers() {
        let t0 = Instant::now();
        let new = commit_op(Expect::Absent, false);
        assert_eq!(lone(new.clone(), t0).linger_end(), Some(t0 + LINGER));

        let mut behind = lone(new.clone(), t0);
        let second = lone(rm("g"), t0).queue.pop_front().unwrap();
        behind.queue.push_back(second);
        assert_eq!(behind.linger_end(), None, "an op behind ends the wait");

        assert_eq!(lone(commit_op(Expect::Absent, true), t0).linger_end(), None);
        let edit = commit_op(Expect::Is(the_version()), false);
        assert_eq!(lone(edit, t0).linger_end(), None);
        assert_eq!(lone(rm("g"), t0).linger_end(), None);

        let mut again = lone(new, t0);
        again.queue[0].replays = 1;
        assert_eq!(again.linger_end(), None, "a replay goes out at once");
    }

    #[test]
    fn a_lone_new_file_commit_is_sent_after_the_linger_not_before() {
        let fake = Fake::scripted(vec![done()]);
        let (_slot, pipe, _rx) = rig(&fake);
        let t0 = Instant::now();
        let t = pipe
            .push(
                commit_op(Expect::Absent, false),
                Payload::None,
                Tag::Sync,
                later(),
            )
            .unwrap();
        assert!(is_done(pipe.wait(t, later())));
        assert!(t0.elapsed() >= LINGER);
        assert_eq!(fake.names(), ["f"]);
    }
}
