pub mod hub;
pub mod padded;
pub mod tree;

#[cfg(any(windows, test))]
pub mod base;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod cache;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod coherence;
#[cfg(target_os = "macos")]
mod dates;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod fs;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod fsops;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod fuse;
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", windows)),
    allow(dead_code)
)]
pub mod gitindex;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod inject;
#[cfg(target_os = "macos")]
mod mount_mac;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod moves;
#[cfg(target_os = "macos")]
mod names;
#[cfg(any(target_os = "macos", test))]
mod opens;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod peek;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod pipe;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod prefetch;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod ramcache;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod retain;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod wipe;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod write;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub use live::{run, run_with};

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod live {
    use super::cache::{BlobCache, CacheConfig, Done, Remote, RemoteSlot, lock};
    #[cfg(target_os = "macos")]
    use super::coherence::{self, BackendKind, Env};
    use super::fs::{self, Core, Counters, Mounted};
    #[cfg(target_os = "macos")]
    use super::inject::Boot;
    #[cfg(unix)]
    use super::inject::{Injector, InjectorThread};
    use super::padded;
    use super::peek::{self, GuestPeek};
    use super::pipe::Pipe;
    use super::prefetch::{Hint, Prefetch, TreeView};
    use super::ramcache::Watch;
    use super::tree::{self, Effect, GDomain, GNode, GTree, NodeId, ROOT, Vis};
    use super::wipe::{self, HostPaths};
    use super::write::{FeedFn, NoticeFn, REFUSED, Writer};
    use crate::config::{GuestCfg, ensure_private_dir};
    use crate::crypto::noise::Reject;
    use crate::crypto::trust::{Identity, PeerKey, PublicKeys, TrustEntry, now_unix};
    use crate::host::peek::rows_dropped;
    use crate::ignore::rules::{Class, Rules};
    use crate::net::conn::{CloseReason, Dial, Dialer, In, Link, NetError, Session};
    use crate::net::rpc::{ChunkSink, Rpc, RpcError};
    use crate::peer::{
        SignalCfg, Transport,
        lan::LanSig,
        live::{NodeSpec, lan_project_in},
        seat::NodeSeat,
    };
    use crate::proto::{
        BATCH_MAX, Bye, Change, ExcludeSrc, Hash32, Hello, IndexId, Kind, Msg, Name, Notice,
        NoticeKind, Op, PROTO, Push, RelPath, Reply, ReqId, TEXT_MAX, VerKey, Want, Welcome,
        WireErr,
        hs::{HsHello, PAIR_TIMEOUT_S, PairStep, Role},
    };
    use crate::settle::{Outbox, Sent};
    #[cfg(target_os = "macos")]
    use crate::sys::fd::AsFd;
    use crate::sys::fs::{Mode, OFlags};
    use crate::tui::feed::Entry;
    use crate::tui::{ConnState, GitUi, PeerView, UiBus, UiCmd, now_ms};
    use crossbeam_channel::{
        Receiver, RecvTimeoutError, Sender, after, bounded, never, select, unbounded,
    };
    use rustc_hash::{FxHashMap, FxHashSet};
    use std::{
        collections::VecDeque,
        io,
        sync::{
            Arc, Condvar, Mutex, OnceLock, RwLock, Weak,
            atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
        },
        thread::{self, JoinHandle},
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    const HOST_PEER: u64 = 1;
    const HELLO_WAIT: Duration = Duration::from_secs(10);
    const BACKOFF_MIN: Duration = Duration::from_millis(100);
    const BACKOFF_MAX: Duration = Duration::from_secs(5);
    const UNVERIFIED_BACKOFF_MAX: Duration = Duration::from_secs(60);
    const UNVERIFIED_HINT: &str =
        "reconnect refused by an unverified response from host; still retrying";
    const BUSY_HINT: &str = "the host is approving another machine; retrying";
    const REAPPROVE: &str =
        "the host must approve this machine again by its code; run `proj join` again to compare it";
    const HOST_CHANGED: &str = "the host answering is not the one this machine verified, so the session was refused; run `proj join` again to compare the code";
    const STOP_POLL: Duration = Duration::from_millis(100);
    const UI_EVERY: Duration = Duration::from_millis(250);
    const PING_EVERY: Duration = Duration::from_secs(30);
    // a live host answers every ping, so this long without anything from it means the link is dead
    const SILENT_AFTER: Duration = PING_EVERY.saturating_mul(3);
    // a session must stay up this long after its first synced batch before it counts as healthy
    const HEALTHY_AFTER: Duration = Duration::from_secs(30);
    // the cap on the wait before redialing after sessions that keep dying young
    const SHORT_SESSION_BACKOFF_MAX: Duration = Duration::from_secs(30);
    const RULE_JOBS: usize = 1_024;
    const RULE_WAIT: Duration = Duration::from_secs(30);
    const HASH_WAIT: Duration = Duration::from_secs(5);
    // pending entries asked per round, in parts the cache keeps in flight together
    const PULL_ROUND: usize = 4 * BATCH_MAX;
    // how long shutdown lets closed new files finish their commits before the write pipe stops
    const SETTLE_WAIT: Duration = Duration::from_secs(10);
    // a FetchMany reply is one frame, so rule-file batches stay under FRAME_MAX
    const RULE_BATCH_BYTES: u64 = 3 << 20;
    #[cfg(target_os = "linux")]
    const OVERLAY_DIR: &str = "overlay";
    // spotlight skips directories named *.noindex
    #[cfg(target_os = "macos")]
    const OVERLAY_DIR: &str = "overlay.noindex";
    #[cfg(windows)]
    const OVERLAY_DIR: &str = "overlay";
    // how long shutdown waits for the last thread holding the session core to let go of it
    const CORE_WAIT: Duration = Duration::from_secs(3);
    const CRASH_HINT: &str =
        "an earlier session ended without cleaning up; its local state was wiped before this one";
    const WIPE_MOUNTED_HINT: &str = "the mount could not be released, so the local guest state was kept; the next join of this host wipes it";
    const WIPE_BUSY_HINT: &str = "the local guest state is still in use, so it was kept; the next join of this host wipes it";
    const WIPE_PARTIAL_HINT: &str = "some local guest state could not be wiped; the next join of this host retries and will not start until it is gone";

    enum Fail {
        Retry,
        // an unauthenticated refusal: retried slowly, never trusted to end the daemon
        Unverified,
        Fatal(io::Error),
        Quit,
    }

    fn denied(msg: &str) -> io::Error {
        io::Error::new(io::ErrorKind::PermissionDenied, msg.to_owned())
    }

    fn now_ns() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0)
    }

    fn me(cfg: &GuestCfg) -> HsHello {
        HsHello {
            proto: PROTO,
            role: Role::Guest,
            name: cfg.name.clone(),
            verify: false,
        }
    }

    fn unverified(r: Reject) -> &'static str {
        match r {
            Reject::KeyMismatch => {
                "unverified response from host: it reports the trusted host key does not match"
            }
            Reject::UnknownPeer => {
                "unverified response from host: it reports it does not recognise this guest"
            }
            Reject::PairingDisabled => "unverified response from host: pairing is disabled",
            Reject::Outdated => {
                "unverified response from host: it reports this proj is too old; run `proj update`"
            }
            Reject::Denied => "unverified response from host: it reports this machine was denied",
            Reject::RateLimited | Reject::Refused => {
                "unverified response from host: the handshake was refused"
            }
        }
    }

    // only failures inside the authenticated handshake are fatal; a plaintext reject can be forged
    fn classify(e: NetError, first: bool) -> Fail {
        match e {
            NetError::Io(_) | NetError::RateLimited | NetError::Rejected(Reject::RateLimited) => {
                Fail::Retry
            }
            NetError::KeyMismatch => {
                Fail::Fatal(denied("the host's key does not match the trusted key"))
            }
            NetError::Ended(m) => Fail::Fatal(denied(m)),
            NetError::Full(m) if first => Fail::Fatal(io::Error::other(m)),
            NetError::Full(_) => Fail::Retry,
            NetError::Rejected(r) if first => Fail::Fatal(denied(unverified(r))),
            NetError::Handshake(m) if first => Fail::Fatal(denied(m)),
            NetError::Rejected(_)
            | NetError::Handshake(_)
            | NetError::UnknownPeer
            | NetError::PairingLimited => Fail::Unverified,
        }
    }

    fn dial(
        dialer: &dyn Dialer,
        id: &Identity,
        how: Dial,
        me: &HsHello,
        first: bool,
    ) -> Result<Session, Fail> {
        dialer.dial(id, how, me).map_err(|e| classify(e, first))
    }

    fn peer_view(name: &Name, key: &PeerKey, state: ConnState, rtt_us: u32) -> PeerView {
        PeerView {
            id: HOST_PEER,
            name: name.clone(),
            fpr: key.fpr(),
            state,
            rtt_us,
        }
    }

    fn put_peer(bus: &UiBus, v: PeerView) {
        bus.update(|s| match s.peers.iter_mut().find(|p| p.id == HOST_PEER) {
            Some(p) => *p = v,
            None => s.peers.push(v),
        });
    }

    // xx pairing: both the host's accept and this user's confirm of the sas are required
    fn pair(
        sess: &Session,
        cfg: &GuestCfg,
        bus: &UiBus,
        cmds: &Receiver<UiCmd>,
    ) -> Result<(), Fail> {
        let sas = sess
            .sas
            .ok_or_else(|| Fail::Fatal(denied("pairing produced no verification code")))?;
        let key = sess.link.peer();
        let name = sess.hello.name.clone();
        put_peer(bus, peer_view(&name, &key, ConnState::Pairing { sas }, 0));
        let refuse = |why: &str| {
            let _ = sess.link.send(Msg::Pair(PairStep::Rejected));
            Fail::Fatal(denied(why))
        };
        let deadline = Instant::now() + Duration::from_secs(PAIR_TIMEOUT_S);
        let (mut host_ok, mut me_ok) = (false, false);
        while !(host_ok && me_ok) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(refuse("pairing timed out"));
            }
            select! {
                recv(sess.inbox) -> m => match m {
                    Ok(In::Msg(Msg::Pair(PairStep::HostAccepted))) => host_ok = true,
                    Ok(In::Msg(Msg::Pair(_) | Msg::Bye(_)) | In::Closed(_)) | Err(_) => return Err(Fail::Fatal(denied("the host rejected pairing"))),
                    Ok(_) => {}
                },
                recv(cmds) -> c => match c {
                    Ok(UiCmd::Confirm(true)) if !me_ok => {
                        me_ok = true;
                        if sess.link.send(Msg::Pair(PairStep::GuestConfirmed)).is_err() {
                            return Err(Fail::Retry);
                        }
                    }
                    Ok(UiCmd::Confirm(false)) => return Err(refuse("pairing was declined")),
                    Ok(UiCmd::Quit) | Err(_) => {
                        let _ = refuse("quit");
                        return Err(Fail::Quit);
                    }
                    Ok(_) => {}
                },
                recv(after(left)) -> _ => {}
            }
        }
        cfg.trust
            .add(TrustEntry {
                key,
                public: sess.link.peer_keys().clone(),
                role: Role::Host,
                name,
                added_unix: now_unix(),
            })
            .map_err(Fail::Fatal)?;
        Ok(())
    }

    // a relay host met this machine for the first time, or this guest has no pinned key for it:
    // the host's user approves by the code, and this user confirms the same code
    fn confirm_host(
        sess: &Session,
        dialer: &dyn Dialer,
        bus: &UiBus,
        cmds: &Receiver<UiCmd>,
        mut prompted: bool,
    ) -> Result<(), Fail> {
        let sas = sess
            .sas
            .ok_or_else(|| Fail::Fatal(denied("the handshake produced no verification code")))?;
        let key = sess.link.peer();
        let name = sess.hello.name.clone();
        let show = |prompted: bool| {
            let st = if prompted {
                ConnState::Pairing { sas }
            } else {
                ConnState::Handshaking
            };
            put_peer(bus, peer_view(&name, &key, st, 0));
        };
        show(prompted);
        let refuse = |why: &str| {
            let _ = sess.link.send(Msg::Pair(PairStep::Rejected));
            Fail::Fatal(denied(why))
        };
        let deadline = Instant::now() + Duration::from_secs(PAIR_TIMEOUT_S);
        let (mut host_ok, mut me_ok) = (false, false);
        while !(host_ok && me_ok) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(refuse("the approval timed out"));
            }
            select! {
                recv(sess.inbox) -> m => match m {
                    Ok(In::Msg(Msg::Pair(PairStep::Verify))) if !prompted => {
                        prompted = true;
                        show(true);
                    }
                    Ok(In::Msg(Msg::Pair(PairStep::HostAccepted))) if prompted => host_ok = true,
                    // refused before the host ever showed a code: it is busy approving someone else
                    Ok(In::Msg(Msg::Pair(PairStep::Rejected))) if !prompted => {
                        bus.update(|s| s.hint(BUSY_HINT));
                        return Err(Fail::Retry);
                    }
                    Ok(In::Msg(Msg::Pair(_) | Msg::Bye(_)) | In::Closed(_)) | Err(_) => {
                        return Err(Fail::Fatal(denied("the host did not approve this machine")));
                    }
                    Ok(_) => {}
                },
                recv(cmds) -> c => match c {
                    Ok(UiCmd::Confirm(true)) if prompted && !me_ok => {
                        me_ok = true;
                        if sess.link.send(Msg::Pair(PairStep::GuestConfirmed)).is_err() {
                            return Err(Fail::Retry);
                        }
                    }
                    Ok(UiCmd::Confirm(false)) if prompted => {
                        return Err(refuse("the codes did not match; nothing was pinned"));
                    }
                    Ok(UiCmd::Quit) | Err(_) => {
                        let _ = refuse("quit");
                        return Err(Fail::Quit);
                    }
                    Ok(_) => {}
                },
                recv(after(left)) -> _ => {}
            }
        }
        dialer
            .verified(sess.link.peer_keys())
            .map_err(|e| classify(e, true))?;
        bus.update(|s| s.hints.retain(|h| *h != BUSY_HINT));
        show(false);
        Ok(())
    }

    // `on_verify` runs when the host stops to have its user approve this machine
    fn hello(
        sess: &Session,
        tree: &RwLock<GTree>,
        on_verify: &mut dyn FnMut(&Session) -> Result<(), Fail>,
    ) -> Result<Welcome, Fail> {
        let have = {
            let t = tree.read().unwrap_or_else(|e| e.into_inner());
            (t.index_id() != 0).then(|| (t.index_id(), t.seq()))
        };
        let build = Name::new(env!("CARGO_PKG_VERSION"))
            .map_err(|_| Fail::Fatal(io::Error::other("invalid build name")))?;
        if sess
            .link
            .send(Msg::Hello(Hello {
                proto: PROTO,
                build,
                have,
            }))
            .is_err()
        {
            return Err(Fail::Retry);
        }
        let mut deadline = Instant::now() + HELLO_WAIT;
        loop {
            match sess
                .inbox
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(In::Msg(Msg::Pair(PairStep::Verify))) => {
                    on_verify(sess)?;
                    deadline = Instant::now() + HELLO_WAIT;
                }
                Ok(In::Msg(Msg::Pair(PairStep::Rejected))) => return Err(Fail::Retry),
                Ok(In::Msg(Msg::Welcome(w))) => {
                    if w.proto != PROTO {
                        return Err(Fail::Fatal(io::Error::new(
                            io::ErrorKind::Unsupported,
                            "the host speaks a different protocol version",
                        )));
                    }
                    return Ok(w);
                }
                Ok(In::Msg(Msg::Bye(Bye::Revoked)) | In::Closed(CloseReason::Revoked)) => {
                    return Err(Fail::Fatal(denied("the host revoked this guest")));
                }
                Ok(In::Msg(Msg::Bye(Bye::ProtoMismatch))) => {
                    return Err(Fail::Fatal(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "the host speaks a different protocol version",
                    )));
                }
                Ok(In::Closed(_))
                | Err(RecvTimeoutError::Disconnected | RecvTimeoutError::Timeout) => {
                    return Err(Fail::Retry);
                }
                Ok(_) => {}
            }
        }
    }

    // a session counts only when its host proved the keys this guest verified
    fn same_host(sess: &Session, keys: &PublicKeys) -> io::Result<()> {
        if sess.link.peer_keys() == keys {
            return Ok(());
        }
        sess.link.close(CloseReason::Local);
        Err(denied(HOST_CHANGED))
    }

    // no one is at a prompt on a redial, so a host that needs its code compared ends the guest; a fresh join compares it
    fn redial_once(
        dialer: &dyn Dialer,
        id: &Identity,
        hs: &HsHello,
        keys: &PublicKeys,
        tree: &RwLock<GTree>,
    ) -> Result<(Session, Welcome), Fail> {
        let s = dial(dialer, id, Dial::Resume(keys.clone()), hs, false)?;
        if dialer.verifying() {
            s.link.close(CloseReason::Local);
            return Err(Fail::Fatal(denied(REAPPROVE)));
        }
        same_host(&s, keys).map_err(Fail::Fatal)?;
        let w = hello(&s, tree, &mut |_| Err(Fail::Fatal(denied(REAPPROVE))))?;
        Ok((s, w))
    }

    // only a healthy session clears the backoff, so one dying right after its snapshot cannot loop at full speed
    fn redial_policy(carried: Duration, healthy: bool) -> (Duration, Duration) {
        if healthy {
            return (Duration::ZERO, Duration::ZERO);
        }
        let next = if carried.is_zero() {
            BACKOFF_MIN
        } else {
            (carried * 2).min(SHORT_SESSION_BACKOFF_MAX)
        };
        (carried, next)
    }

    fn link_silent(heard: Instant, now: Instant) -> bool {
        now.saturating_duration_since(heard) >= SILENT_AFTER
    }

    // one short line for the ui saying what ended the link
    fn close_text(why: &CloseReason) -> String {
        match why {
            CloseReason::Eof => "host closed the connection".to_owned(),
            CloseReason::Io(io::ErrorKind::TimedOut) => "connection timed out".to_owned(),
            CloseReason::Io(io::ErrorKind::ConnectionReset) => {
                "connection reset by the host".to_owned()
            }
            CloseReason::Io(io::ErrorKind::ConnectionAborted | io::ErrorKind::BrokenPipe) => {
                "connection lost".to_owned()
            }
            CloseReason::Io(k) => format!("network error: {k}"),
            CloseReason::Protocol(m) => format!("protocol error: {m}"),
            CloseReason::Revoked => "the host revoked this guest".to_owned(),
            CloseReason::Local => "connection closed locally".to_owned(),
        }
    }

    // true when the wait was cut short because the host came up on this device
    fn wait_or_stop(stop: &AtomicBool, until: Instant, dialer: &dyn Dialer) -> bool {
        while !stop.load(Relaxed) && Instant::now() < until {
            if dialer.host_came() {
                return true;
            }
            thread::sleep(STOP_POLL.min(until.saturating_duration_since(Instant::now())));
        }
        false
    }

    // false when the user asked to quit while waiting
    fn backoff_wait(cmds: &Receiver<UiCmd>, backoff: &mut Duration) -> bool {
        let wait = *backoff;
        *backoff = (*backoff * 2).min(BACKOFF_MAX);
        let until = Instant::now() + wait;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return true;
            }
            select! {
                recv(cmds) -> c => if matches!(c, Ok(UiCmd::Quit) | Err(_)) { return false },
                recv(after(left)) -> _ => return true,
            }
        }
    }

    // whatever an earlier session left for this host is removed before anything is loaded, so a join always starts clean
    fn clear_previous(paths: &HostPaths, bus: &UiBus) -> io::Result<()> {
        let crashed = paths.crashed();
        let sum = paths.wipe()?;
        if let Some(p) = sum.problem() {
            return Err(io::Error::other(format!(
                "cannot clear the guest state an earlier session left behind: {p}"
            )));
        }
        if crashed {
            bus.update(|s| s.hint(CRASH_HINT));
        }
        Ok(())
    }

    fn finish_wipe(paths: &HostPaths, bus: &UiBus, blocker: Option<&'static str>) {
        let hint = match blocker {
            Some(h) => h,
            None => match paths.wipe() {
                Ok(sum) if sum.is_clean() => return,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => WIPE_BUSY_HINT,
                Ok(_) | Err(_) => WIPE_PARTIAL_HINT,
            },
        };
        bus.update(|s| s.hint(hint));
    }

    // true once this was the last holder of the core, which frees the blob cache and its directory lock
    fn release(mut core: Arc<Core>) -> bool {
        let end = Instant::now() + CORE_WAIT;
        loop {
            match Arc::try_unwrap(core) {
                Ok(c) => {
                    drop(c);
                    return true;
                }
                Err(c) if Instant::now() < end => {
                    core = c;
                    thread::sleep(STOP_POLL / 5);
                }
                Err(_) => return false,
            }
        }
    }

    // what `proj sync` waits on; weak so that it never holds up the unmount
    pub(super) struct Undelivered(pub(super) Weak<Core>);

    impl Outbox for Undelivered {
        fn open(&self) -> Vec<u64> {
            let Some(core) = self.0.upgrade() else {
                return Vec::new();
            };
            let mut held = Vec::new();
            {
                let t = core.t();
                let (mut dirs, mut kids) = (vec![ROOT], Vec::new());
                while let Some(dir) = dirs.pop() {
                    kids.clear();
                    t.list_now(dir, &mut kids);
                    for &(id, _) in &kids {
                        let Some(n) = t.get(id) else { continue };
                        if let Some(sid) = n.staging {
                            held.push((id, sid));
                        } else if n.is_dir() {
                            dirs.push(id);
                        }
                    }
                }
            }
            {
                // new files whose name something else on the host took are out of the walk's sight
                let copies = core.writer.copies();
                let t = core.t();
                let new = |id| t.get(id).is_some_and(|n| n.unacked.is_some());
                held.extend(copies.into_iter().filter(|&(id, _)| new(id)));
            }
            // hard links name one node more than once
            held.sort_unstable();
            held.dedup();
            // outside the tree lock: telling a clean copy apart may read it
            held.into_iter()
                .filter(|&(_, sid)| core.writer.is_dirty(sid))
                .map(|(id, _)| id)
                .collect()
        }

        // the same steps as an fsync of the file
        fn deliver(&self, node: u64) -> Sent {
            let Some(core) = self.0.upgrade() else {
                return Sent::Waiting;
            };
            let _turn = core.stage_turn(node);
            let Some(sid) = core.t().get(node).and_then(|n| n.staging) else {
                return Sent::Done;
            };
            // a close left to the settler is counted with what is queued
            if core.writer.parked_node(sid).is_some() || core.writer.staging_fd(sid).is_none() {
                return Sent::Done;
            }
            core.place(node, sid);
            let r = core.writer.flush(sid, true);
            // a file refused earlier answers with the errno alone
            let refused = r.as_ref().is_err_and(|e| e.refused || e.errno == REFUSED);
            match core.finish(node, r) {
                Ok(()) => Sent::Done,
                Err(_) if refused => Sent::Refused,
                Err(_) => Sent::Waiting,
            }
        }

        // a session that is gone cannot say, so it is not settled
        fn queued(&self) -> u64 {
            self.0.upgrade().map_or(1, |core| core.queued())
        }

        fn lost(&self) -> u64 {
            self.0.upgrade().map_or(0, |core| core.writer.lost())
        }
    }

    fn notice_fn(bus: Arc<UiBus>, link: Arc<Mutex<Option<Link>>>, ctr: Arc<Counters>) -> NoticeFn {
        Arc::new(move |n: Notice| {
            match n.kind {
                NoticeKind::Merged => {
                    ctr.merged.fetch_add(1, Relaxed);
                }
                NoticeKind::Refused => {
                    ctr.refused.fetch_add(1, Relaxed);
                }
                _ => {}
            }
            if let Some(l) = lock(&link).as_ref() {
                let _ = l.send(Msg::Push(Push::Notice(n.clone())));
            }
            bus.notice(now_ms(), n);
        })
    }

    fn feed_fn(bus: Arc<UiBus>) -> FeedFn {
        Arc::new(move |e: Entry| bus.feed().push_batch([e]))
    }

    fn mutates(op: &Op) -> bool {
        matches!(
            op,
            Op::Commit { .. }
                | Op::Mk { .. }
                | Op::Remove { .. }
                | Op::Rename { .. }
                | Op::SetAttr { .. }
        )
    }

    // a viewer's mutations never leave this machine; the host refuses them with the same error
    struct ViewerRemote(Arc<dyn Remote>);

    impl Remote for ViewerRemote {
        fn call(&self, op: Op, deadline: Instant) -> Result<Reply, RpcError> {
            if mutates(&op) {
                return Err(RpcError::Wire(WireErr::ReadOnly));
            }
            self.0.call(op, deadline)
        }
        fn call_stream(
            &self,
            op: Op,
            sink: Box<dyn ChunkSink>,
            deadline: Instant,
        ) -> Result<Reply, RpcError> {
            if mutates(&op) {
                return Err(RpcError::Wire(WireErr::ReadOnly));
            }
            self.0.call_stream(op, sink, deadline)
        }
        fn submit(&self, op: Op, done: Done) -> Result<ReqId, RpcError> {
            if mutates(&op) {
                return Err(RpcError::Wire(WireErr::ReadOnly));
            }
            self.0.submit(op, done)
        }
        fn submit_stream(
            &self,
            op: Op,
            sink: Box<dyn ChunkSink>,
            done: Done,
        ) -> Result<ReqId, RpcError> {
            if mutates(&op) {
                return Err(RpcError::Wire(WireErr::ReadOnly));
            }
            self.0.submit_stream(op, sink, done)
        }
        fn send_chunk(
            &self,
            id: ReqId,
            off: u64,
            last: bool,
            data: Vec<u8>,
        ) -> Result<(), RpcError> {
            self.0.send_chunk(id, off, last, data)
        }
        fn cancel(&self, id: ReqId) {
            self.0.cancel(id)
        }
    }

    pub fn run(cfg: GuestCfg, bus: Arc<UiBus>, cmds: Receiver<UiCmd>) -> io::Result<()> {
        run_with(cfg, bus, cmds, None)
    }

    // `peer` is the node this guest runs once its session is up, and stops before the mount is torn down
    pub fn run_with(
        cfg: GuestCfg,
        bus: Arc<UiBus>,
        cmds: Receiver<UiCmd>,
        peer: Option<NodeSpec>,
    ) -> io::Result<()> {
        bus.update(|s| {
            s.mount = Some(cfg.mount.clone());
            s.host_addr = Some(cfg.dialer.label());
            s.mounted = false;
        });
        let hs = me(&cfg);
        let pairing = cfg.repair || cfg.host_key.is_none();
        let mut backoff = BACKOFF_MIN;
        let sess = loop {
            let how = match (pairing, &cfg.host_key) {
                (false, Some(k)) => Dial::Resume(k.clone()),
                _ => Dial::Pair,
            };
            let r = dial(cfg.dialer.as_ref(), &cfg.identity, how, &hs, true).and_then(|s| {
                if s.own {
                    return Ok(s);
                }
                if pairing {
                    pair(&s, &cfg, &bus, &cmds)?;
                } else if cfg.dialer.verifying() {
                    confirm_host(&s, cfg.dialer.as_ref(), &bus, &cmds, false)?;
                }
                Ok(s)
            });
            match r {
                Ok(s) => break s,
                Err(Fail::Retry | Fail::Unverified) => {
                    let wait = backoff.as_millis() as u64;
                    bus.update(|s| s.retry_at_ms = Some(now_ms() + wait));
                    let go_on = backoff_wait(&cmds, &mut backoff);
                    bus.update(|s| s.retry_at_ms = None);
                    if !go_on {
                        return Ok(());
                    }
                }
                Err(Fail::Fatal(e)) => return Err(e),
                Err(Fail::Quit) => return Ok(()),
            }
        };
        let key = sess.link.peer();
        let paths = HostPaths::claim(&cfg.dirs, &key)?;
        clear_previous(&paths, &bus)?;
        let (res, blocker) = session(cfg, bus.clone(), cmds, sess, key, &paths, peer);
        finish_wipe(&paths, &bus, blocker);
        res
    }

    // the second value is why the local state must stay, or None when the session left nothing in use and it can be wiped
    fn session(
        cfg: GuestCfg,
        bus: Arc<UiBus>,
        cmds: Receiver<UiCmd>,
        sess: Session,
        key: PeerKey,
        paths: &HostPaths,
        peer: Option<NodeSpec>,
    ) -> (io::Result<()>, Option<&'static str>) {
        let host_keys = sess.link.peer_keys().clone();
        let mut g = match open(
            cfg,
            bus,
            cmds,
            key,
            host_keys,
            sess.hello.name.clone(),
            paths,
        ) {
            Ok(g) => g,
            Err(e) => return (Err(e), None),
        };
        let dialer = g.cfg.dialer.clone();
        let (bus, cmds) = (g.bus.clone(), g.cmds.clone());
        let mut on_verify = |s: &Session| confirm_host(s, dialer.as_ref(), &bus, &cmds, true);
        let res = match hello(&sess, &g.core.tree, &mut on_verify) {
            Ok(w) => g.install(sess, w).and_then(|()| {
                g.start_node(peer);
                g.event_loop()
            }),
            Err(Fail::Fatal(e)) => Err(e),
            Err(Fail::Quit) => Ok(()),
            Err(Fail::Retry | Fail::Unverified) => {
                drop(sess);
                g.offline("could not complete the handshake with the host".to_owned())
                    .and_then(|()| {
                        g.start_node(peer);
                        g.event_loop()
                    })
            }
        };
        g.stop_node();
        (res, g.shutdown())
    }

    fn open(
        cfg: GuestCfg,
        bus: Arc<UiBus>,
        cmds: Receiver<UiCmd>,
        key: PeerKey,
        host_keys: PublicKeys,
        host_name: Name,
        paths: &HostPaths,
    ) -> io::Result<Guest> {
        let state = paths.state();
        ensure_private_dir(state)?;
        wipe::mark_live(state)?;
        let overlay_path = state.join(OVERLAY_DIR);
        ensure_private_dir(&overlay_path)?;
        bus.update(|s| s.local_store = Some(overlay_path.clone()));
        let tree = Arc::new(RwLock::new(GTree::new()));
        let remote = RemoteSlot::new();
        let cache = Arc::new(paths.open_cache(
            &CacheConfig {
                dir: paths.cache().to_path_buf(),
                cap: Some(cfg.cache_cap),
            },
            remote.clone(),
        )?);
        let full = bus.clone();
        cache.on_full(Box::new(move |dir| {
            let text = format!(
                "the cache volume holding {} is full; free space there",
                dir.display()
            );
            full.update(|s| s.alert(text));
        }));
        let ram_watch = match cfg.ram {
            Some(cap) => Some(Watch::system(cache.enable_ram(cap))?),
            None => None,
        };
        let link_slot: Arc<Mutex<Option<Link>>> = Arc::new(Mutex::new(None));
        let ctr = Arc::new(Counters::default());
        let notice = notice_fn(bus.clone(), link_slot.clone(), ctr.clone());
        let (landed, _) = unbounded();
        let pipe = Pipe::new(remote.clone(), landed)?;
        let writer = Writer::new(cache.clone(), pipe.clone(), notice.clone())
            .with_feed(feed_fn(bus.clone()))
            .with_read_only(cfg.read_only);
        bus.feed()
            .set_source(Arc::new(GuestPeek::new(&cache, &tree)));
        let view: Arc<dyn TreeView> = tree.clone();
        let prefetch = Prefetch::start(cache.clone(), view)?;
        let overlay = crate::sys::fs::open(
            overlay_path.as_path(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let (kick_tx, kick_rx) = bounded(1);
        let core = Arc::new(Core {
            tree,
            cache,
            writer,
            prefetch,
            rules: RwLock::new(Rules::new(&[])),
            initial_rules: OnceLock::new(),
            #[cfg(unix)]
            inj: OnceLock::new(),
            inval: OnceLock::new(),
            overlay,
            uid: crate::sys::capacity::user_ids().0,
            gid: crate::sys::capacity::user_ids().1,
            ctr,
            kicked: Mutex::new(Vec::new()),
            kick: kick_tx,
            case_fold: AtomicBool::new(false),
            norm_fold: AtomicBool::new(false),
            passthrough: AtomicBool::new(false),
            notice,
            werrs: AtomicU32::new(0),
            staging_busy: Mutex::new(FxHashSet::default()),
            staging_done: Condvar::new(),
            promote_later: Mutex::new(FxHashSet::default()),
            own_scopes: Mutex::new(FxHashSet::default()),
            strays: Mutex::default(),
            names: RwLock::default(),
            git: fs::GitView::default(),
            #[cfg(target_os = "macos")]
            redrives: Mutex::default(),
            served: Mutex::default(),
        });
        bus.set_outbox(Arc::new(Undelivered(Arc::downgrade(&core))));
        let rules = Arc::new(RuleState::default());
        let (rules_tx, rules_rx) = bounded(RULE_JOBS);
        let rules_join = {
            let (c, st) = (core.clone(), rules.clone());
            thread::Builder::new()
                .name("proj-rules".into())
                .spawn(move || rules_worker(&c, &st, &rules_rx))?
        };
        // last: a failed spawn here drops rules_tx, which ends the rules worker
        let settle_join = {
            let (c, jobs) = (core.clone(), core.writer.jobs());
            thread::Builder::new()
                .name("proj-settle".into())
                .spawn(move || fs::settle_loop(&c, &jobs))?
        };
        let (dial_tx, dial_rx) = bounded(1);
        Ok(Guest {
            hash_run: Arc::new(AtomicBool::new(false)),
            hash_stop: Arc::new(AtomicBool::new(false)),
            hash_join: None,
            ram_watch,
            bus,
            cmds,
            core,
            remote,
            pipe,
            key,
            host_keys,
            host_name,
            link_slot,
            link: None,
            rpc: None,
            inbox: never(),
            #[cfg(any(target_os = "macos", windows))]
            project: None,
            mounted: None,
            mount_dev: None,
            #[cfg(unix)]
            inj: None,
            back: never(),
            kick_rx,
            rules,
            rules_tx: Some(rules_tx),
            rules_join: Some(rules_join),
            settle_join: Some(settle_join),
            dial_tx,
            dial_rx,
            dial_stop: Arc::new(AtomicBool::new(false)),
            dialing: false,
            synced: false,
            snap_next: None,
            synced_entries: 0,
            last_ui: Instant::now(),
            ui_due: None,
            last_ping: Instant::now(),
            heard: Instant::now(),
            synced_at: None,
            behind: None,
            redial: Duration::ZERO,
            redial_wait: Duration::ZERO,
            rtt_us: 0,
            skew_ms: 0,
            notify: None,
            rule_paths: Vec::new(),
            bye: CloseReason::Local,
            lan: None,
            node: None,
            deferred_node: None,
            cfg,
        })
    }

    struct Guest {
        cfg: GuestCfg,
        bus: Arc<UiBus>,
        cmds: Receiver<UiCmd>,
        core: Arc<Core>,
        remote: Arc<RemoteSlot>,
        pipe: Arc<Pipe>,
        key: PeerKey,
        // what a redial pins
        host_keys: PublicKeys,
        host_name: Name,
        link_slot: Arc<Mutex<Option<Link>>>,
        link: Option<Link>,
        rpc: Option<Arc<Rpc>>,
        inbox: Receiver<In>,
        // names the volume the mount shows in finder, or the folder on a padded base
        #[cfg(any(target_os = "macos", windows))]
        project: Option<Name>,
        mounted: Option<Mounted>,
        // the device under the mount point before this session mounted over it
        mount_dev: Option<u64>,
        #[cfg(unix)]
        inj: Option<InjectorThread>,
        back: Receiver<Vec<Effect>>,
        kick_rx: Receiver<()>,
        rules: Arc<RuleState>,
        rules_tx: Option<Sender<RuleJob>>,
        rules_join: Option<JoinHandle<()>>,
        // finishes the closes that did not wait for the host, as its answers arrive
        settle_join: Option<JoinHandle<()>>,
        // the short-lived thread pulling the hashes of pending files once the host has hashed them all
        hash_run: Arc<AtomicBool>,
        hash_stop: Arc<AtomicBool>,
        hash_join: Option<JoinHandle<()>>,
        // samples memory pressure for the ram tier while it holds data being read; absent when the tier is off
        ram_watch: Option<Watch>,
        dial_tx: Sender<Result<(Session, Welcome), Fail>>,
        dial_rx: Receiver<Result<(Session, Welcome), Fail>>,
        dial_stop: Arc<AtomicBool>,
        dialing: bool,
        synced: bool,
        snap_next: Option<u32>,
        synced_entries: u64,
        last_ui: Instant,
        ui_due: Option<Instant>,
        last_ping: Instant,
        // when anything last came off the inbox
        heard: Instant,
        // when the current session applied its first batch
        synced_at: Option<Instant>,
        // how far the host was when this link came up, until all of that has been told
        behind: Option<u64>,
        // the backoff carried across sessions that died young, and the wait the next dialer starts with
        redial: Duration,
        redial_wait: Duration,
        rtt_us: u32,
        skew_ms: i64,
        notify: Option<Notify>,
        rule_paths: Vec<RelPath>,
        // what the host is told when the link closes at shutdown
        bye: CloseReason,
        // a lan guest's peer signalling over this session
        lan: Option<LanSig>,
        node: Option<NodeSeat>,
        // a padded project's node, started once its folder of the base is mounted
        deferred_node: Option<NodeSpec>,
    }

    // small sets are cheaper to scan than to probe once per ancestor
    const SCOPE_SCAN_MAX: usize = 32;

    // true when path is a scope or lies under one
    fn under_scope(own: &FxHashSet<RelPath>, path: &RelPath) -> bool {
        if own.len() <= SCOPE_SCAN_MAX {
            return own.iter().any(|s| path.starts_with(s));
        }
        if own.contains(path) {
            return true;
        }
        let mut up = path.parent();
        while let Some(p) = up {
            if own.contains(&p) {
                return true;
            }
            up = p.parent();
        }
        false
    }

    fn earliest(a: Option<Instant>, b: Instant) -> Option<Instant> {
        Some(a.map_or(b, |a| a.min(b)))
    }

    struct Notify {
        tx: Sender<Vec<Effect>>,
        join: JoinHandle<()>,
        told: Arc<Told>,
    }

    // the longest a change in .git waits for the kernel to drop the names the one before it made stale
    const TOLD_WAIT: Duration = Duration::from_millis(250);

    // the batches of effects queued for the kernel that it has not answered yet
    #[derive(Default)]
    struct Told {
        due: Mutex<u64>,
        bell: Condvar,
    }

    impl Told {
        fn queue(&self) {
            *lock(&self.due) += 1;
        }

        fn answered(&self, n: u64) {
            *lock(&self.due) -= n;
            self.bell.notify_all();
        }

        // bounded, as a notification can wait for a request that waits for the very change held back here
        fn wait(&self, longest: Duration) -> bool {
            let due = lock(&self.due);
            let waited = self.bell.wait_timeout_while(due, longest, |n| *n > 0);
            waited.is_ok_and(|(_, late)| !late.timed_out())
        }
    }

    // its identification is how requests are told from injected ones; Claim keeps events from being replayed
    #[cfg(target_os = "macos")]
    fn probe_boot(core: Arc<Core>, inval: fs::Inval, backend: BackendKind) -> Boot {
        Box::new(move |root| {
            let done = match root {
                Some(r) => {
                    let env = Env {
                        root: r.as_fd(),
                        core: &core,
                        inval: &inval,
                    };
                    coherence::run(&env, backend)
                }
                None => coherence::run_unverified(backend),
            };
            if backend == BackendKind::Native {
                core.replace_files(done.entries);
            }
            done.ident
        })
    }

    // a notification can wait on a lock held by a request awaiting a host change, so it never runs on the apply loop
    fn notify_loop(core: &Core, inval: &fs::Inval, rx: &Receiver<Vec<Effect>>, told: &Told) {
        loop {
            // the timeout runs only while a page cache waits for its readers to let go
            let next = match inval.next_due() {
                None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
                Some(due) => rx.recv_timeout(due.saturating_duration_since(Instant::now())),
            };
            let (mut fx, mut n) = match next {
                Ok(fx) => (fx, 1),
                Err(RecvTimeoutError::Timeout) => (Vec::new(), 0),
                Err(RecvTimeoutError::Disconnected) => break,
            };
            while let Ok(more) = rx.try_recv() {
                fx.extend(more);
                n += 1;
            }
            run_effects(core, Some(inval), fx);
            told.answered(n);
            for id in inval.take_due(Instant::now()) {
                core.reload(inval, id, true);
            }
        }
    }

    // every effect here was queued before the first runs, so one entry invalidation covers its repeats
    fn run_effects(core: &Core, inval: Option<&fs::Inval>, fx: Vec<Effect>) {
        let mut entries = FxHashSet::default();
        let mut work: VecDeque<Effect> = fx
            .into_iter()
            .filter(|e| match e {
                Effect::InvalEntry(p, n) => entries.insert((*p, n.clone())),
                _ => true,
            })
            .collect();
        let mut seen = FxHashSet::default();
        while let Some(e) = work.pop_front() {
            match e {
                Effect::InvalInode(id) => {
                    if seen.insert(id)
                        && let Some(k) = inval
                    {
                        core.reload(k, id, false);
                    }
                }
                Effect::Reshow(id) => {
                    if !seen.contains(&id)
                        && let Some(k) = inval
                    {
                        core.reshow(k, id);
                    }
                }
                Effect::InvalEntry(p, n) => {
                    if let Some(k) = inval {
                        k.entry(p, &n);
                    }
                    #[cfg(target_os = "macos")]
                    if let Some(i) = core.inj.get() {
                        i.forgets(p, &n);
                    }
                }
                Effect::Synth(s) => {
                    // windows has no injector: the event settles at once and its invalidations become change notifications
                    #[cfg(unix)]
                    let offered = core.inj.get().is_some_and(|i| i.offer(s.clone()));
                    #[cfg(windows)]
                    let offered = false;
                    if !offered {
                        let mut more = Vec::new();
                        core.tw().settle(&s, &mut more);
                        work.extend(more);
                    }
                }
                Effect::Warm(id, h) => core.prefetch.hint(Hint::Warm(id, h)),
                Effect::WarmPending(id) => core.prefetch.hint(Hint::WarmPending(id)),
                Effect::ConflictPending(id) => {
                    let h = core.t().get(id).and_then(|n| n.meta.hash);
                    if let Some(h) = h {
                        core.prefetch.hint(Hint::Warm(id, h));
                    }
                }
                // read_ver blobs are protected by the cache's open-time window, not by pins
                Effect::Unpin(_) => {}
                Effect::LocalDiscarded(p) => {
                    core.remove_overlay(&p);
                    (core.notice)(Notice {
                        kind: NoticeKind::Discarded,
                        path: p,
                    });
                }
                Effect::Promote(p) => core.promote(&p),
            }
        }
    }

    impl Guest {
        fn set_peer(&self, st: ConnState) {
            put_peer(
                &self.bus,
                peer_view(&self.host_name, &self.key, st, self.rtt_us),
            );
        }

        fn event_loop(&mut self) -> io::Result<()> {
            loop {
                let timer = self.timer();
                let (inbox, back, kick, dials, cmds) = (
                    self.inbox.clone(),
                    self.back.clone(),
                    self.kick_rx.clone(),
                    self.dial_rx.clone(),
                    self.cmds.clone(),
                );
                select! {
                    recv(inbox) -> m => match m {
                        Ok(i) => {
                            self.heard = Instant::now();
                            self.on_in(i)?
                        }
                        Err(_) => self.lost(CloseReason::Eof)?,
                    },
                    recv(back) -> fx => match fx {
                        Ok(fx) => self.queue(fx),
                        Err(_) => self.back = never(),
                    },
                    recv(kick) -> k => if k.is_ok() {
                        let fx = self.core.take_kicked();
                        self.queue(fx);
                    },
                    recv(dials) -> r => match r {
                        Ok(Ok((s, w))) => self.install(s, w)?,
                        Ok(Err(Fail::Fatal(e))) => return Err(e),
                        Ok(Err(_)) => {
                            self.dialing = false;
                            self.spawn_dialer();
                        }
                        Err(_) => {}
                    },
                    recv(cmds) -> c => match c {
                        Ok(UiCmd::Quit) | Err(_) => return Ok(()),
                        Ok(c) if self.node.as_ref().is_some_and(|n| n.answer(&c)) => {}
                        Ok(UiCmd::Revoke(HOST_PEER)) => return Err(self.forget_host()),
                        Ok(UiCmd::ReleaseGit) => self.release_git(),
                        Ok(_) => {}
                    },
                    recv(timer) -> _ => self.tick(),
                }
            }
        }

        // nothing wakes this thread unless there is pending ui or a live link to ping
        fn timer(&self) -> Receiver<Instant> {
            let mut due = self.ui_due;
            if self.link.is_some() {
                due = earliest(due, self.last_ping + PING_EVERY);
                due = earliest(due, self.heard + SILENT_AFTER);
            }
            match due {
                Some(d) => after(d.saturating_duration_since(Instant::now())),
                None => never(),
            }
        }

        fn tick(&mut self) {
            let now = Instant::now();
            if self.ui_due.is_some_and(|d| d <= now) {
                self.ui();
            }
            if self.link.is_some() && now >= self.last_ping + PING_EVERY {
                self.ping();
            }
            // queued input still counts as heard: the loop may only be late in reading it
            if self.link.is_some() && link_silent(self.heard, now) && self.inbox.is_empty() {
                self.heard = now;
                if let Some(l) = &self.link {
                    l.close(CloseReason::Io(io::ErrorKind::TimedOut));
                }
            }
        }

        fn ping(&mut self) {
            self.last_ping = Instant::now();
            if let Some(l) = &self.link {
                let _ = l.send(Msg::Ping { t_ns: now_ns() });
            }
        }

        fn install(&mut self, sess: Session, w: Welcome) -> io::Result<()> {
            same_host(&sess, &self.host_keys)?;
            let Session {
                link, inbox, hello, ..
            } = sess;
            self.host_name = hello.name;
            if self.cfg.dialer.fetch_on_demand() {
                self.core.prefetch.set_demand_only();
                self.core.initial_rules.get_or_init(|| {
                    let rules = self.rules.clone();
                    Box::new(move |core| {
                        let _loading = lock(&rules.loading);
                        if !rules.loaded.load(Relaxed) {
                            rules_scan(core, &rules);
                            rules.loaded.store(true, Relaxed);
                        }
                    })
                });
            }
            let rpc = Rpc::new(link.clone());
            link.keep_in_step();
            // what is queued goes out once the host's view of the tree is in
            self.core.writer.pause();
            self.core.tw().catch_up(true);
            let remote: Arc<dyn Remote> = if self.cfg.read_only {
                Arc::new(ViewerRemote(rpc.clone()))
            } else {
                rpc.clone()
            };
            self.remote.set(Some(remote));
            if let Some(l) = &self.lan {
                l.attach(link.clone());
            }
            *lock(&self.link_slot) = Some(link.clone());
            self.link = Some(link);
            self.rpc = Some(rpc);
            self.inbox = inbox;
            self.heard = Instant::now();
            self.synced_at = None;
            self.behind = Some(w.seq);
            self.dialing = false;
            self.snap_next = None;
            self.synced_entries = 0;
            self.core.case_fold.store(w.fs.case_fold, Relaxed);
            self.core.norm_fold.store(w.fs.norm_fold, Relaxed);
            let project = w.project.clone();
            #[cfg(any(target_os = "macos", windows))]
            {
                self.project = Some(project.clone());
            }
            self.bus.update(|s| s.project = Some(project));
            rules_reset(&self.core, &self.rules, &w.excludes, &w.repos);
            self.core.git.relink();
            self.publish_git();
            self.set_peer(ConnState::Syncing { done: 0, total: 0 });
            self.ping();
            Ok(())
        }

        fn publish_git(&self) {
            let g = self.core.git.ui();
            self.bus.update(|s| s.git = g);
        }

        // asks the host to free the claim this session holds; the host's answer updates the state
        fn release_git(&self) {
            if self.core.git.ui() != GitUi::Held {
                return;
            }
            if let Some(l) = &self.link {
                let n = Notice {
                    kind: NoticeKind::GitRelease,
                    path: RelPath::root(),
                };
                let _ = l.send(Msg::Push(Push::Notice(n)));
            }
        }

        // the host's claim notices drive the guest's view of it; the rest only reach the screen
        fn on_notice(&mut self, n: Notice) {
            match n.kind {
                NoticeKind::GitMode => {
                    self.core.tw().set_git_claim(true);
                    self.core.git.announce(!self.cfg.read_only);
                    self.publish_git();
                }
                NoticeKind::GitHeld | NoticeKind::GitReleased | NoticeKind::GitClaimed => {
                    let changed = self.core.git.apply(&n);
                    if changed {
                        self.publish_git();
                    }
                    // the host already limits how often it names a holder
                    if changed || n.kind == NoticeKind::GitClaimed {
                        self.bus.notice(now_ms(), n);
                    }
                }
                NoticeKind::GitRelease => {}
                _ => self.bus.notice(now_ms(), n),
            }
        }

        // the user withdrew trust in this host: drop its entry, then end like a revoked session
        fn forget_host(&mut self) -> io::Error {
            let _ = self.cfg.trust.forget(&self.key.to_b64());
            self.bye = CloseReason::Revoked;
            denied("this guest forgot the host")
        }

        fn lost(&mut self, why: CloseReason) -> io::Result<()> {
            if matches!(why, CloseReason::Revoked) {
                return Err(denied("the host revoked this guest"));
            }
            self.offline(close_text(&why))
        }

        // the node starts once the session is up; a lan node signals over this guest's sync sessions.
        // a padded project's node waits for the mount, because its root is the project's folder of the base
        fn start_node(&mut self, peer: Option<NodeSpec>) {
            let Some(spec) = peer else { return };
            #[cfg(windows)]
            let on_base = self.cfg.base.is_some();
            #[cfg(not(windows))]
            let on_base = false;
            if padded::node_waits(on_base, self.mounted.is_some()) {
                self.deferred_node = Some(spec);
                return;
            }
            self.run_node(spec);
        }

        fn run_node(&mut self, mut spec: NodeSpec) {
            #[cfg(windows)]
            let mounted = self.mounted.as_ref().map(|m| m.path());
            #[cfg(not(windows))]
            let mounted: Option<&std::path::Path> = None;
            let scope = crate::config::path_id(&spec.root);
            spec.root = padded::node_root(&spec.root, mounted);
            let (signal, lan) = match spec.transport {
                Transport::Lan => {
                    let lan = LanSig::new(
                        self.cfg.identity.id(),
                        spec.name.clone(),
                        spec.host_addr,
                        true,
                    );
                    spec.project_id = lan_project_in(&self.key, &scope);
                    (SignalCfg::With(Arc::new(lan.clone())), Some(lan))
                }
                Transport::Relay | Transport::Cloud => match spec.account.clone() {
                    Some(a) => (SignalCfg::Server(a), None),
                    None => return,
                },
            };
            match NodeSeat::start(spec, signal) {
                Ok(n) => {
                    // the host hears of the node only once it runs
                    if let (Some(lan), Some(l)) = (&lan, &self.link) {
                        lan.attach(l.clone());
                    }
                    self.lan = lan;
                    self.node = Some(n);
                }
                Err(e) => self
                    .bus
                    .update(|s| s.alert(format!("the peer node did not start: {e}"))),
            }
        }

        // the node's jobs and sessions end while the session still serves the mount
        fn stop_node(&mut self) {
            if let Some(n) = self.node.take() {
                n.stop();
            }
            if let Some(l) = self.lan.take() {
                l.detach();
            }
        }

        fn offline(&mut self, reason: String) -> io::Result<()> {
            if let Some(l) = &self.lan {
                l.detach();
            }
            self.remote.set(None);
            *lock(&self.link_slot) = None;
            self.link = None;
            self.rpc = None;
            self.inbox = never();
            self.core.git.relink();
            self.publish_git();
            self.abort_snapshot();
            let healthy = self
                .synced_at
                .take()
                .is_some_and(|t| t.elapsed() >= HEALTHY_AFTER);
            (self.redial_wait, self.redial) = redial_policy(self.redial, healthy);
            self.set_peer(ConnState::Disconnected {
                since_ms: now_ms(),
                reason: Some(reason),
            });
            self.spawn_dialer();
            Ok(())
        }

        // a half-applied snapshot must not be resumed from, so the next hello asks for a fresh one
        fn abort_snapshot(&mut self) {
            if self.snap_next.take().is_some() {
                let mut t = self.core.tw();
                t.snapshot_reset();
                t.set_version(0, 0);
            }
        }

        fn protocol(&mut self, why: &'static str) {
            self.abort_snapshot();
            if let Some(l) = &self.link {
                l.close(CloseReason::Protocol(why));
            }
        }

        fn spawn_dialer(&mut self) {
            let first_wait = std::mem::take(&mut self.redial_wait);
            if self.dialing {
                return;
            }
            self.dialing = true;
            self.dial_stop.store(true, Relaxed);
            let stop = Arc::new(AtomicBool::new(false));
            self.dial_stop = stop.clone();
            let (dialer, id, hs, key, tree, tx, bus) = (
                self.cfg.dialer.clone(),
                self.cfg.identity.clone(),
                me(&self.cfg),
                self.host_keys.clone(),
                self.core.tree.clone(),
                self.dial_tx.clone(),
                self.bus.clone(),
            );
            let spawned = thread::Builder::new()
                .name("proj-dial".into())
                .spawn(move || {
                    let mut backoff = BACKOFF_MIN;
                    bus.update(|s| s.retry_at_ms = Some(now_ms() + first_wait.as_millis() as u64));
                    wait_or_stop(&stop, Instant::now() + first_wait, dialer.as_ref());
                    while !stop.load(Relaxed) {
                        bus.update(|s| s.retry_at_ms = None);
                        match redial_once(dialer.as_ref(), &id, &hs, &key, &tree) {
                            Ok(x) => {
                                bus.update(|s| s.hints.retain(|h| *h != UNVERIFIED_HINT));
                                let _ = tx.send(Ok(x));
                                return;
                            }
                            Err(f @ (Fail::Retry | Fail::Unverified)) => {
                                let max = if matches!(f, Fail::Unverified) {
                                    bus.update(|s| s.hint(UNVERIFIED_HINT));
                                    UNVERIFIED_BACKOFF_MAX
                                } else {
                                    BACKOFF_MAX
                                };
                                let until = Instant::now() + backoff;
                                bus.update(|s| {
                                    s.retry_at_ms = Some(now_ms() + backoff.as_millis() as u64)
                                });
                                backoff = (backoff * 2).min(max);
                                if wait_or_stop(&stop, until, dialer.as_ref()) {
                                    backoff = BACKOFF_MIN;
                                }
                            }
                            Err(e) => {
                                let _ = tx.send(Err(e));
                                return;
                            }
                        }
                    }
                });
            if spawned.is_err() {
                self.dialing = false;
            }
        }

        fn on_in(&mut self, i: In) -> io::Result<()> {
            let i = match i {
                In::Closed(why) => {
                    if let Some(r) = &self.rpc {
                        r.dispatch(In::Closed(why.clone()));
                    }
                    return self.lost(why);
                }
                other => other,
            };
            let m = match (&self.rpc, i) {
                // later pushes name a moved entry's new path, so the move lands first
                (Some(r), In::Msg(Msg::Resp { id, res })) => {
                    let moves = |m: &_| self.core.writer.moves.answered(m);
                    if let Some(any) = r.route_ordered(id, res, moves) {
                        self.core.writer.moves.await_any(&any);
                    }
                    None
                }
                (Some(r), i) => r.dispatch(i),
                (None, i) => match i {
                    In::Msg(m) => Some(m),
                    _ => None,
                },
            };
            match m {
                Some(Msg::Push(p)) => {
                    let done = self.on_push(p);
                    if let Some(l) = &self.link {
                        l.push_applied();
                    }
                    done?
                }
                Some(Msg::Pong { t_ns, host_ns }) => {
                    let now = now_ns();
                    let rtt = now.saturating_sub(t_ns);
                    self.rtt_us = (rtt / 1_000).min(u64::from(u32::MAX)) as u32;
                    let mid = i128::from(t_ns) + i128::from(rtt / 2);
                    self.skew_ms = ((i128::from(host_ns) - mid) / 1_000_000) as i64;
                    self.ui_soon();
                }
                Some(Msg::Bye(Bye::Revoked)) => return Err(denied("the host revoked this guest")),
                Some(Msg::Signal(sig)) => {
                    if let Some(l) = &self.lan {
                        l.deliver(sig);
                    }
                }
                Some(Msg::Req { .. } | Msg::Welcome(_) | Msg::Hello(_)) => {
                    self.protocol("unexpected message from host")
                }
                _ => {}
            }
            Ok(())
        }

        fn on_push(&mut self, p: Push) -> io::Result<()> {
            match p {
                Push::Snapshot {
                    index,
                    seq,
                    part,
                    last,
                    entries,
                } => {
                    if part != self.snap_next.unwrap_or(0) {
                        self.protocol("snapshot parts out of order");
                        return Ok(());
                    }
                    let mut fx = Vec::new();
                    let r = {
                        let mut t = self.core.tw();
                        if part == 0 {
                            t.snapshot_reset();
                            // nothing was sent on this link yet, so all that was answered for is older
                            if self.behind.is_some() {
                                t.clear_acked();
                            }
                        }
                        t.apply_snapshot_part(&entries, last, &mut fx)
                    };
                    self.queue(fx);
                    if let Err(e) = r {
                        self.snap_next = Some(part);
                        self.protocol(e);
                        return Ok(());
                    }
                    self.synced_entries += entries.len() as u64;
                    if last {
                        self.snap_next = None;
                        self.core.tw().set_version(index, seq);
                        self.synced(seq, true)?;
                    } else {
                        self.snap_next = Some(part.saturating_add(1));
                        self.set_peer(ConnState::Syncing {
                            done: self.synced_entries,
                            total: 0,
                        });
                    }
                }
                Push::Changes { seq, changes } => {
                    if self.snap_next.is_some() {
                        self.protocol("changes inside a snapshot");
                        return Ok(());
                    }
                    let mut fx = Vec::new();
                    // macos keeps every name it looked up until told. linux keeps none in .git
                    let mut pauses = match &self.notify {
                        Some(n) if cfg!(target_os = "macos") => {
                            Some((n.told.clone(), tree::pauses(&changes).into_iter()))
                        }
                        _ => None,
                    };
                    // a remove of an entry this guest's own rule edit already ignores moves it to the overlay instead
                    let demote: Vec<RelPath> = {
                        let own = lock(&self.core.own_scopes);
                        let t = self.core.t();
                        let r = self.core.rules();
                        changes
                            .iter()
                            .filter_map(|c| match c {
                                Change::Remove { path } if under_scope(&own, path) => {
                                    let n = t.resolve(path).and_then(|id| t.get(id))?;
                                    (n.domain == GDomain::Synced
                                        && r.classify(path, n.is_dir()) == Class::Ignored)
                                        .then(|| path.clone())
                                }
                                _ => None,
                            })
                            .collect()
                    };
                    let kept = |p: &RelPath| demote.iter().any(|d| p.starts_with(d));
                    // only the newest changes are read for the feed, so a huge batch stays cheap under the lock
                    let feed_from = self.bus.feed().is_on().then(|| rows_dropped(changes.len()));
                    let mut prior = Vec::new();
                    let past = match self.behind {
                        Some(_) => tree::outdated(&changes),
                        None => vec![false; changes.len()],
                    };
                    let mut from = 0;
                    loop {
                        let pause = pauses.as_mut().and_then(|(_, at)| at.next());
                        let to = pause.unwrap_or(changes.len());
                        let moved = || {
                            changes[from..to].iter().filter_map(|c| match c {
                                Change::Rename { from, to } => Some((from, to)),
                                _ => None,
                            })
                        };
                        let names = moved().next().map(|_| self.core.names_move());
                        {
                            let mut t = self.core.tw();
                            for (i, c) in changes.iter().enumerate().take(to).skip(from) {
                                if feed_from.is_some_and(|f| i >= f) {
                                    let was = t
                                        .resolve(peek::prior_path(c))
                                        .and_then(|id| t.get(id))
                                        .map(|n| n.meta.clone());
                                    prior.push((i, was));
                                }
                                if let Change::Remove { path } = c
                                    && kept(path)
                                {
                                    continue;
                                }
                                if !past[i] {
                                    self.core.told_of(&t, c);
                                    t.apply(c, &mut fx);
                                }
                            }
                            self.core.told_all(&mut t);
                            if pause.is_none() {
                                let index = t.index_id();
                                t.set_version(index, seq);
                            }
                        }
                        for (from, to) in moved() {
                            self.core.carry_local(from, to, &mut fx);
                        }
                        drop(names);
                        for (i, c) in changes[from..to].iter().enumerate() {
                            if let Change::Rename { from: was, to: now } = c {
                                let after = &changes[from + i + 1..];
                                self.core.moved_by_host(was, now, after);
                            }
                        }
                        if pause.is_none() {
                            break;
                        }
                        from = to;
                        self.queue(std::mem::take(&mut fx));
                        // a kernel that is stuck holds a batch back once, not at every pause
                        if pauses
                            .as_ref()
                            .is_some_and(|(told, _)| !told.wait(TOLD_WAIT))
                        {
                            pauses = None;
                        }
                    }
                    if let Some(first) = feed_from {
                        let rows = peek::remote_rows(&changes, first, &prior, now_ms(), seq);
                        if !rows.is_empty() {
                            self.bus.feed().push_batch(rows);
                        }
                    }
                    {
                        let r = self.core.rules();
                        for c in &changes {
                            match c {
                                Change::Remove { path } if kept(path) => {}
                                Change::Upsert { path, .. } | Change::Remove { path } => {
                                    if r.is_rule_file(path) {
                                        self.rule_paths.push(path.clone());
                                    }
                                }
                                Change::Rename { from, to } => {
                                    for p in [from, to] {
                                        if r.is_rule_file(p) {
                                            self.rule_paths.push(p.clone());
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if !demote.is_empty() {
                        self.rule_job(RuleJob::Demote(demote));
                    }
                    self.queue(fx);
                    self.synced(seq, false)?;
                }
                Push::Notice(n) => self.on_notice(n),
                // a pushed hash only labels a node: bytes fetched by it are verified before they are stored
                Push::Hashes { index, items } => {
                    let applied: Vec<(RelPath, NodeId, Hash32)> = {
                        let mut t = self.core.tw();
                        if t.index_id() != index {
                            return Ok(());
                        }
                        items
                            .into_iter()
                            .filter_map(|(path, ver, h)| {
                                let id = t.resolve(&path)?;
                                t.learn_hash(id, ver, h).then_some((path, id, h))
                            })
                            .collect()
                    };
                    let rule_files: Vec<RelPath> = {
                        let r = self.core.rules();
                        applied
                            .iter()
                            .filter(|(p, _, _)| r.is_rule_file(p))
                            .map(|(p, _, _)| p.clone())
                            .collect()
                    };
                    if !rule_files.is_empty() {
                        self.rule_job(RuleJob::Paths(rule_files));
                    }
                    for (_, id, h) in applied {
                        self.core.prefetch.hint(Hint::Warm(id, h));
                    }
                }
                Push::HashesDone { index } => {
                    // it follows all there was to tell
                    self.caught_up();
                    if index == self.core.t().index_id() {
                        self.pull_hashes();
                    }
                }
            }
            Ok(())
        }

        // the round trips run on their own thread, never on the one reading the network
        fn pull_hashes(&mut self) {
            if self.hash_stop.load(Relaxed) || self.hash_run.swap(true, Relaxed) {
                return;
            }
            if let Some(j) = self.hash_join.take() {
                let _ = j.join();
            }
            let (core, stop, run, rules_tx) = (
                self.core.clone(),
                self.hash_stop.clone(),
                self.hash_run.clone(),
                self.rules_tx.clone(),
            );
            let spawned = thread::Builder::new()
                .name("proj-hashes".into())
                .spawn(move || {
                    let _run = PullRun(run);
                    let rule_files = pull_pending(&core, &stop);
                    if !rule_files.is_empty()
                        && let Some(tx) = &rules_tx
                    {
                        send_rule_job(tx, RuleJob::Paths(rule_files));
                    }
                });
            match spawned {
                Ok(j) => self.hash_join = Some(j),
                Err(_) => self.hash_run.store(false, Relaxed),
            }
        }

        // a batch is fully applied: ack it, refresh ignore rules, and mount on the first one
        fn caught_up(&mut self) {
            if self.behind.take().is_some() {
                self.core.resume();
            }
        }

        fn synced(&mut self, seq: u64, snapshot: bool) -> io::Result<()> {
            self.synced_at.get_or_insert_with(Instant::now);
            if snapshot || self.behind.is_some_and(|b| seq >= b) {
                self.caught_up();
            }
            if let Some(l) = &self.link {
                let _ = l.send(Msg::Ack { seq });
            }
            if !self.synced {
                self.rule_paths.clear();
                if self.core.initial_rules.get().is_none() {
                    rules_scan(&self.core, &self.rules);
                }
                self.mount()?;
            } else {
                if snapshot {
                    self.rule_job(RuleJob::Scan);
                    self.core.prefetch.hint(Hint::Start);
                }
                if !self.rule_paths.is_empty() {
                    let paths = std::mem::take(&mut self.rule_paths);
                    self.rule_job(RuleJob::Paths(paths));
                }
            }
            self.set_peer(ConnState::Live);
            self.ui_soon();
            Ok(())
        }

        fn rule_job(&self, j: RuleJob) {
            if let Some(tx) = &self.rules_tx {
                send_rule_job(tx, j);
            }
        }

        fn mount(&mut self) -> io::Result<()> {
            self.mount_dev = wipe::device_of(&self.cfg.mount);
            #[cfg(target_os = "linux")]
            let m = fs::mount(self.core.clone(), &self.cfg.mount, self.cfg.allow_other)?;
            #[cfg(target_os = "linux")]
            let (inj, thread, back) = Injector::start(&self.cfg.mount, self.core.tree.clone())?;
            #[cfg(target_os = "macos")]
            let volname = self.project.as_ref().map_or("proj", Name::as_str);
            #[cfg(target_os = "macos")]
            let m = fs::mount(
                self.core.clone(),
                &self.cfg.mount,
                self.cfg.allow_other,
                volname,
            )?;
            #[cfg(target_os = "macos")]
            let backend = m
                .backend()
                .ok_or_else(|| io::Error::other("the mount ended before it began"))?;
            // the self-test has yet to say what becomes of names there; a new version is another file either way
            #[cfg(target_os = "macos")]
            if backend == BackendKind::Native && !self.core.t().replaces() {
                self.core.replace_files(true);
            }
            #[cfg(target_os = "macos")]
            let (inj, thread, back) = Injector::start_probed(
                &self.cfg.mount,
                self.core.tree.clone(),
                self.mount_dev,
                probe_boot(self.core.clone(), m.inval(), backend),
            )?;
            #[cfg(windows)]
            let m = match &self.cfg.base {
                Some(base) => {
                    let project = self
                        .project
                        .as_ref()
                        .ok_or_else(|| io::Error::other("the host named no project to attach"))?;
                    let m = fs::mount_in(self.core.clone(), base, project)?;
                    let at = m.path().to_path_buf();
                    self.bus.update(|s| s.mount = Some(at));
                    m
                }
                None => fs::mount(self.core.clone(), &self.cfg.mount, self.cfg.allow_other)?,
            };
            #[cfg(unix)]
            {
                let _ = self.core.inj.set(inj);
                self.inj = Some(thread);
                self.back = back;
            }
            self.core.tw().set_mounted(true);
            let (tx, rx) = unbounded();
            let (core, inval) = (self.core.clone(), m.inval());
            let told = Arc::new(Told::default());
            let answered = told.clone();
            let join = thread::Builder::new()
                .name("proj-notify".into())
                .spawn(move || notify_loop(&core, &inval, &rx, &answered))?;
            self.notify = Some(Notify { tx, join, told });
            self.mounted = Some(m);
            #[cfg(windows)]
            if let (Some(told), Some(m)) = (&self.cfg.on_mount, &self.mounted) {
                told(m.path());
            }
            self.synced = true;
            self.core.prefetch.hint(Hint::Start);
            self.bus.update(|s| s.mounted = true);
            if let Some(spec) = self.deferred_node.take() {
                self.run_node(spec);
            }
            Ok(())
        }

        fn queue(&mut self, fx: Vec<Effect>) {
            if fx.is_empty() {
                return;
            }
            // promotions take host round trips, so the rules worker runs them, not the notifier
            let (up, fx): (Vec<Effect>, Vec<Effect>) = fx
                .into_iter()
                .partition(|e| matches!(e, Effect::Promote(_)));
            let up: Vec<RelPath> = up
                .into_iter()
                .filter_map(|e| match e {
                    Effect::Promote(p) => Some(p),
                    _ => None,
                })
                .collect();
            if !up.is_empty() {
                self.rule_job(RuleJob::Promote(up));
            }
            match &self.notify {
                Some(n) => {
                    n.told.queue();
                    if let Err(e) = n.tx.send(fx) {
                        run_effects(&self.core, None, e.into_inner());
                    }
                }
                None => run_effects(&self.core, None, fx),
            }
            self.ui_soon();
        }

        fn ui_soon(&mut self) {
            if self.ui_due.is_none() {
                self.ui_due = Some(self.last_ui + UI_EVERY);
            }
        }

        fn ui(&mut self) {
            self.ui_due = None;
            self.last_ui = Instant::now();
            let files = self.core.t().files();
            let (cached, cap) = self.core.cache.usage();
            let c = &self.core.ctr;
            let (hits, misses, commits, merged, refused, inflight) = (
                c.hits.load(Relaxed),
                c.misses.load(Relaxed),
                c.commits.load(Relaxed),
                c.merged.load(Relaxed),
                c.refused.load(Relaxed),
                c.inflight.load(Relaxed),
            );
            #[cfg(unix)]
            let backlog = self.core.inj.get().map_or(0, |i| i.backlog());
            #[cfg(windows)]
            let backlog = 0;
            let passthrough = self.core.passthrough.load(Relaxed);
            let pg = &self.core.prefetch.progress;
            let (pf_total, pf_done) = (pg.total.load(Relaxed), pg.done.load(Relaxed));
            let ram = self.core.cache.ram_stats().unwrap_or_default();
            let (mounted, skew, rtt) = (self.mounted.is_some(), self.skew_ms, self.rtt_us);
            #[cfg(target_os = "macos")]
            let (backend, inval) = coherence::status().unwrap_or_default();
            #[cfg(target_os = "macos")]
            let fault = self.core.inj.get().and_then(|i| i.fault());
            self.bus.update(|s| {
                #[cfg(target_os = "macos")]
                {
                    s.guest.backend = backend;
                    s.guest.inval = inval;
                    if let Some(h) = fault {
                        s.hint(h);
                    }
                }
                s.stats.files = files;
                s.stats.cached_bytes = cached;
                s.stats.cache_cap = cap;
                s.stats.fetches = misses;
                s.stats.commits = commits;
                s.stats.merged = merged;
                s.stats.refused = refused;
                s.stats.inject_backlog = u32::try_from(backlog).unwrap_or(u32::MAX);
                s.stats.skew_ms = skew;
                s.guest.hits = hits;
                s.guest.misses = misses;
                s.guest.inflight = inflight;
                s.guest.passthrough = passthrough;
                s.guest.prefetch_total = pf_total;
                s.guest.prefetch_done = pf_done.min(pf_total);
                s.guest.ram_cap = ram.cap;
                s.guest.ram_bytes = ram.bytes;
                s.guest.ram_hits = ram.hits;
                s.guest.ram_misses = ram.misses;
                s.guest.ram_evictions = ram.evictions;
                s.mounted = mounted;
                if let Some(p) = s.peers.iter_mut().find(|p| p.id == HOST_PEER) {
                    p.rtt_us = rtt;
                }
            });
        }

        // answers kept in order with the pushes come through the inbox, which the loop has stopped reading
        fn answers(&self) -> Option<(Sender<()>, JoinHandle<()>)> {
            let (r, inbox) = (self.rpc.clone()?, self.inbox.clone());
            let (stop, stopped) = bounded(0);
            let run = move || {
                loop {
                    select! {
                        recv(inbox) -> i => match i {
                            Ok(In::Msg(Msg::Resp { id, res })) => {
                                r.route_ordered(id, res, |_| ());
                            }
                            Ok(i) => {
                                r.dispatch(i);
                            }
                            Err(_) => return,
                        },
                        recv(stopped) -> _ => return,
                    }
                }
            };
            let j = thread::Builder::new()
                .name("proj-answers".into())
                .spawn(run);
            Some((stop, j.ok()?))
        }

        // order matters: injector, unmount, pending closes, write pipe and link (so final commits land), then settler
        fn shutdown(mut self) -> Option<&'static str> {
            self.dial_stop.store(true, Relaxed);
            let answers = self.answers();
            // handlers the unmount waits on must not wait for a link the stopped dialer never brings
            self.remote.close();
            self.core.writer.resume();
            self.hash_stop.store(true, Relaxed);
            #[cfg(unix)]
            if let Some(t) = self.inj.take() {
                t.stop();
            }
            self.core.tw().set_mounted(false);
            if let Some(n) = self.notify.take() {
                drop(n.tx);
                let _ = n.join.join();
            }
            let had_mount = self.mounted.is_some();
            let unmounted = self.mounted.take().is_none_or(|m| m.unmount().is_ok());
            self.bus.update(|s| s.mounted = false);
            self.core.writer.drain(Instant::now() + SETTLE_WAIT);
            let left = self.core.queued();
            if left > 0 {
                let text =
                    format!("{left} edits never reached the host and are gone with this session");
                self.bus.update(|s| s.alert(text));
            }
            self.pipe.close();
            self.core.writer.stop_settler();
            if let Some(j) = self.settle_join.take() {
                let _ = j.join();
            }
            if let Some(l) = self.link.take() {
                l.close(self.bye.clone());
            }
            if let Some((stop, j)) = answers {
                drop(stop);
                let _ = j.join();
            }
            *lock(&self.link_slot) = None;
            self.remote.set(None);
            // before the rules queue closes: the pull thread holds a sender and a hold on the core
            if let Some(j) = self.hash_join.take() {
                let _ = j.join();
            }
            self.core.prefetch.stop();
            if let Some(mut w) = self.ram_watch.take() {
                w.stop();
            }
            self.core.cache.drop_ram();
            self.rules_tx = None;
            if let Some(j) = self.rules_join.take() {
                let _ = j.join();
            }
            // a padded project's folder is gone exactly when its detach succeeded; the base itself stays mounted
            #[cfg(windows)]
            let padded = self.cfg.base.is_some();
            #[cfg(not(windows))]
            let padded = false;
            let still_mounted = had_mount
                && (!unmounted
                    || (!padded && wipe::is_mounted_over(&self.cfg.mount, self.mount_dev)));
            let Guest { core, .. } = self;
            let freed = release(core);
            if still_mounted {
                Some(WIPE_MOUNTED_HINT)
            } else if !freed {
                Some(WIPE_BUSY_HINT)
            } else {
                None
            }
        }
    }

    type KnownRules = FxHashMap<RelPath, (Hash32, Arc<[u8]>)>;

    #[derive(Default)]
    struct RuleState {
        known: Mutex<KnownRules>,
        loading: Mutex<()>,
        loaded: AtomicBool,
    }

    enum RuleJob {
        Scan,
        Paths(Vec<RelPath>),
        Promote(Vec<RelPath>),
        Demote(Vec<RelPath>),
    }

    fn send_rule_job(tx: &Sender<RuleJob>, j: RuleJob) {
        if tx.try_send(j).is_err() {
            let _ = tx.try_send(RuleJob::Scan);
        }
    }

    // clears the running flag however the pull thread ends
    struct PullRun(Arc<AtomicBool>);

    impl Drop for PullRun {
        fn drop(&mut self) {
            self.0.store(false, Relaxed);
        }
    }

    // returns the rule files it labelled, so their rules can be applied
    // one pass over the tree: a cursor moves past entries the host has no hash for yet instead of asking them again
    fn pull_pending(core: &Core, stop: &AtomicBool) -> Vec<RelPath> {
        let mut rule_files = Vec::new();
        let mut at = 0;
        while !stop.load(Relaxed) && core.cache.remote().current().is_some() {
            let (index, list) = {
                let t = core.t();
                let (list, next) = t.pending_from(at, PULL_ROUND);
                at = next;
                (t.index_id(), list)
            };
            if list.is_empty() {
                break;
            }
            let asked: Vec<(RelPath, _)> = list.iter().map(|(_, p, v)| (p.clone(), *v)).collect();
            let Ok(got) = core
                .cache
                .pull_hashes(index, &asked, Instant::now() + HASH_WAIT)
            else {
                break;
            };
            let mut applied = Vec::new();
            {
                let mut t = core.tw();
                for ((id, p, v), h) in list.into_iter().zip(got) {
                    if let Some(h) = h
                        && t.learn_hash(id, v, h)
                    {
                        applied.push(p);
                    }
                }
            }
            let r = core.rules();
            rule_files.extend(applied.into_iter().filter(|p| r.is_rule_file(p)));
        }
        rule_files
    }

    fn rules_worker(core: &Core, st: &RuleState, rx: &Receiver<RuleJob>) {
        while let Ok(j) = rx.recv() {
            let mut scan = false;
            let mut paths = Vec::new();
            let mut up = Vec::new();
            let mut down = Vec::new();
            for j in std::iter::once(j).chain(rx.try_iter()) {
                match j {
                    RuleJob::Scan => scan = true,
                    RuleJob::Paths(p) => paths.extend(p),
                    RuleJob::Promote(p) => up.extend(p),
                    RuleJob::Demote(p) => down.extend(p),
                }
            }
            for p in down {
                core.demote(&p);
            }
            if core.initial_rules.get().is_none() || st.loaded.load(Relaxed) {
                if scan {
                    rules_scan(core, st);
                } else if !paths.is_empty() {
                    rules_paths(core, st, paths);
                }
            }
            promote_all(core, up);
        }
    }

    // rebuilds the mirrored rules from the host's welcome and re-applies every rule file text already known
    fn rules_reset(
        core: &Core,
        st: &RuleState,
        excludes: &[ExcludeSrc],
        repos: &[(RelPath, RelPath)],
    ) {
        let mut r = Rules::new(excludes);
        for (wt, gd) in repos {
            r.add_repo(wt, gd);
        }
        for (p, (_, text)) in lock(&st.known).iter() {
            r.update_rule_file(p, Some(&text[..]));
        }
        *core.rules_mut() = r;
    }

    // pending: the node and host version to fetch the file by while the host has not hashed it yet
    struct RuleFile {
        path: RelPath,
        hash: Option<Hash32>,
        size: u64,
        pending: Option<(NodeId, VerKey)>,
    }

    fn rule_file(id: NodeId, n: &GNode, path: RelPath, index: IndexId) -> RuleFile {
        RuleFile {
            path,
            hash: n.meta.hash,
            size: n.meta.size,
            pending: n.ver_key(index).map(|k| (id, k)),
        }
    }

    // every rule file in the host tree; inside .git only the gitdir and its info directory are walked
    type Found = Vec<RuleFile>;

    // second list: guest-only rule files directly inside a synced directory
    fn collect_rule_files(core: &Core) -> (Found, Vec<RelPath>) {
        let t = core.t();
        let index = t.index_id();
        let rules = core.rules();
        let mut out = Vec::new();
        let mut local = Vec::new();
        let mut stack: Vec<(NodeId, RelPath)> = vec![(ROOT, RelPath::root())];
        while let Some((d, path)) = stack.pop() {
            let Some(kids) = t.get(d).and_then(|n| n.children.as_ref()) else {
                continue;
            };
            for (name, &c) in kids {
                let Some(n) = t.get(c) else { continue };
                if n.domain == GDomain::Local || n.vis == Vis::PendingDelete {
                    if n.domain == GDomain::Local
                        && n.meta.kind == Kind::File
                        && let Ok(p) = path.join(name)
                        && rules.is_rule_file(&p)
                    {
                        local.push(p);
                    }
                    continue;
                }
                let Ok(p) = path.join(name) else { continue };
                if n.is_dir() {
                    if n.domain != GDomain::GitRo
                        || name.as_str() == ".git"
                        || name.as_str() == "info"
                    {
                        stack.push((c, p));
                    }
                } else if n.meta.kind == Kind::File && rules.is_rule_file(&p) {
                    out.push(rule_file(c, n, p, index));
                }
            }
        }
        (out, local)
    }

    fn rules_scan(core: &Core, st: &RuleState) {
        let (found, local) = collect_rule_files(core);
        let gone: Vec<RelPath> = {
            let k = lock(&st.known);
            k.keys()
                .filter(|p| !found.iter().any(|f| f.path == **p))
                .cloned()
                .collect()
        };
        let mut scopes = Vec::new();
        for p in gone {
            lock(&st.known).remove(&p);
            if let Some(s) = core.rules_mut().update_rule_file(&p, None) {
                scopes.push(s);
            }
        }
        rules_apply(core, st, found, &mut scopes);
        for p in &local {
            core.local_rule(p);
        }
        promote_all(core, scopes);
    }

    fn rules_paths(core: &Core, st: &RuleState, paths: Vec<RelPath>) {
        let mut found = Vec::new();
        let mut scopes = Vec::new();
        for p in paths {
            let cur = {
                let t = core.t();
                t.resolve(&p)
                    .and_then(|id| t.get(id).map(|n| (id, n)))
                    .filter(|(_, n)| n.meta.kind == Kind::File && n.domain != GDomain::Local)
                    .map(|(id, n)| rule_file(id, n, p.clone(), t.index_id()))
            };
            match cur {
                Some(f) => found.push(f),
                None => {
                    lock(&st.known).remove(&p);
                    if let Some(s) = core.rules_mut().update_rule_file(&p, None) {
                        scopes.push(s);
                    }
                }
            }
        }
        rules_apply(core, st, found, &mut scopes);
        promote_all(core, scopes);
    }

    fn promote_all(core: &Core, mut scopes: Vec<RelPath>) {
        scopes.sort();
        scopes.dedup();
        let mut done: Vec<RelPath> = Vec::new();
        for s in scopes {
            if !done.iter().any(|d| s.starts_with(d)) {
                core.promote(&s);
                done.push(s);
            }
        }
    }

    fn rules_apply(
        core: &Core,
        st: &RuleState,
        mut found: Vec<RuleFile>,
        scopes: &mut Vec<RelPath>,
    ) {
        resolve_pending(&core.cache, &core.tree, &mut found);
        let todo: Vec<(RelPath, Hash32, u64)> = {
            let k = lock(&st.known);
            found
                .into_iter()
                .filter_map(|f| {
                    let h = f.hash?;
                    (f.size <= TEXT_MAX as u64 && k.get(&f.path).is_none_or(|(kh, _)| *kh != h))
                        .then_some((f.path, h, f.size))
                })
                .collect()
        };
        prefetch_rules(&core.cache, &todo);
        for (p, h, size) in todo {
            let text = if size == 0 {
                Some(Vec::new())
            } else {
                core.cache
                    .fetch_whole(&h, &p, size, Instant::now() + RULE_WAIT)
                    .ok()
                    .and_then(|b| b.read_all(TEXT_MAX as u64).ok())
            };
            let Some(text) = text else { continue };
            let scope = core.rules_mut().update_rule_file(&p, Some(&text));
            lock(&st.known).insert(p, (h, text.into()));
            if let Some(s) = scope {
                scopes.push(s);
            }
        }
    }

    // a pending rule file is fetched by version, which also yields its hash; the second round retries replaced ones
    fn resolve_pending(cache: &BlobCache, tree: &RwLock<GTree>, found: &mut [RuleFile]) {
        for _ in 0..2 {
            let asked: Vec<(usize, NodeId, VerKey)> = found
                .iter()
                .enumerate()
                .filter(|(_, f)| f.size <= TEXT_MAX as u64)
                .filter_map(|(i, f)| f.pending.map(|(id, k)| (i, id, k)))
                .collect();
            if asked.is_empty() {
                return;
            }
            let items: Vec<(RelPath, VerKey)> = asked
                .iter()
                .map(|&(i, _, k)| (found[i].path.clone(), k))
                .collect();
            let got = cache.fetch_many_ver(&items, Instant::now() + RULE_WAIT);
            let mut t = fs::tree_write(tree);
            for (&(i, id, k), (_, r)) in asked.iter().zip(got) {
                let f = &mut found[i];
                match r {
                    Ok(v) => {
                        t.learn_hash(id, k.ver, v.hash);
                        f.hash = Some(v.hash);
                        f.pending = None;
                    }
                    Err(_) => {
                        let index = t.index_id();
                        let fresh = t
                            .resolve(&f.path)
                            .and_then(|nid| t.get(nid).map(|n| (nid, n)))
                            .filter(|(_, n)| {
                                n.meta.kind == Kind::File && n.domain != GDomain::Local
                            })
                            .map(|(nid, n)| rule_file(nid, n, f.path.clone(), index));
                        match fresh {
                            Some(fresh) if fresh.pending.map(|p| p.1) != Some(k) => *f = fresh,
                            _ => f.pending = None,
                        }
                    }
                }
            }
        }
    }

    // uncached rule files come back in as few FetchMany round trips as possible, all of them in flight at once
    fn prefetch_rules(cache: &BlobCache, todo: &[(RelPath, Hash32, u64)]) {
        let Some(remote) = cache.remote().current() else {
            return;
        };
        let mut batches: Vec<Vec<(RelPath, Want)>> = vec![Vec::new()];
        let mut bytes = 0u64;
        for (p, h, size) in todo {
            if *size == 0 || *size > RULE_BATCH_BYTES || cache.contains(h) {
                continue;
            }
            let last = batches.last().map_or(0, Vec::len);
            if last > 0 && (bytes + size > RULE_BATCH_BYTES || last >= BATCH_MAX) {
                batches.push(Vec::new());
                bytes = 0;
            }
            bytes += size;
            if let Some(b) = batches.last_mut() {
                b.push((p.clone(), Want::Hash(*h)));
            }
        }
        batches.retain(|b| !b.is_empty());
        let deadline = Instant::now() + RULE_WAIT;
        let store = |batch: &[(RelPath, Want)], r: Result<Reply, RpcError>| {
            let Ok(Reply::Blobs { items }) = r else {
                return;
            };
            let want: FxHashMap<&RelPath, Hash32> = batch
                .iter()
                .filter_map(|(p, w)| match w {
                    Want::Hash(h) => Some((p, *h)),
                    Want::Ver(_) => None,
                })
                .collect();
            for (p, r) in items {
                if let (Ok((got, b)), Some(h)) = (r, want.get(&p))
                    && got == *h
                {
                    let _ = cache.insert_bytes(h, &b.0, Some(&p));
                }
            }
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let mut out = Vec::new();
        for (i, batch) in batches.iter().enumerate() {
            let op = Op::FetchMany {
                items: batch.clone(),
            };
            let tx = tx.clone();
            let done = Box::new(move |r: Result<Reply, RpcError>| {
                let _ = tx.send((i, r));
            });
            match remote.submit(op, done) {
                Ok(id) => out.push((i, id)),
                Err(RpcError::Busy) => {
                    let op = Op::FetchMany {
                        items: batch.clone(),
                    };
                    store(batch, remote.call(op, deadline));
                }
                Err(_) => {}
            }
        }
        drop(tx);
        while !out.is_empty() {
            let Ok((i, r)) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            else {
                break;
            };
            out.retain(|&(j, _)| j != i);
            store(&batches[i], r);
        }
        // past the deadline the rest are given up, as a call that timed out would be
        for (_, id) in out {
            remote.cancel(id);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::crypto::trust::test_keys;
        use crate::net::conn::tests::test_pair;
        use std::sync::atomic::AtomicUsize;

        // records whether the code was confirmed; it dials nowhere
        struct Confirmed(AtomicUsize);

        impl Dialer for Confirmed {
            fn dial(&self, _: &Identity, _: Dial, _: &HsHello) -> Result<Session, NetError> {
                Err(NetError::Io(io::ErrorKind::Unsupported.into()))
            }
            fn label(&self) -> String {
                "test".into()
            }
            fn verifying(&self) -> bool {
                true
            }
            fn verified(&self, _: &PublicKeys) -> Result<(), NetError> {
                self.0.fetch_add(1, Relaxed);
                Ok(())
            }
        }

        fn confirm_rig() -> (Session, Session, Arc<UiBus>, Sender<UiCmd>, Receiver<UiCmd>) {
            let (g, h) = test_pair();
            let (bus, _wake) = UiBus::new(Role::Guest);
            let (tx, rx) = crossbeam_channel::unbounded();
            (g, h, bus, tx, rx)
        }

        #[test]
        fn the_host_key_is_confirmed_only_after_the_host_accepts_and_the_user_agrees() {
            let (g, h, bus, tx, rx) = confirm_rig();
            let d = Confirmed(AtomicUsize::new(0));
            h.link.send(Msg::Pair(PairStep::Verify)).unwrap();
            h.link.send(Msg::Pair(PairStep::HostAccepted)).unwrap();
            // the user answers once the code is on screen, as the interface allows
            let (shown, says) = (bus.clone(), tx.clone());
            let user = thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !shown
                    .read()
                    .peers
                    .iter()
                    .any(|p| matches!(p.state, ConnState::Pairing { .. }))
                {
                    assert!(Instant::now() < deadline, "the code was never shown");
                    thread::sleep(Duration::from_millis(5));
                }
                says.send(UiCmd::Confirm(true)).unwrap();
            });
            assert!(confirm_host(&g, &d, &bus, &rx, false).is_ok());
            user.join().unwrap();
            // the interface can be heard from for as long as it runs
            drop(tx);
            assert_eq!(d.0.load(Relaxed), 1);
            let mut got = None;
            while let Ok(In::Msg(m)) = h.inbox.recv_timeout(Duration::from_secs(5)) {
                if let Msg::Pair(p) = m {
                    got = Some(p);
                    break;
                }
            }
            assert_eq!(got, Some(PairStep::GuestConfirmed));
        }

        #[test]
        fn a_reject_before_any_code_means_busy_and_after_it_a_refusal() {
            let (g, h, bus, _tx, rx) = confirm_rig();
            let d = Confirmed(AtomicUsize::new(0));
            h.link.send(Msg::Pair(PairStep::Rejected)).unwrap();
            assert!(matches!(
                confirm_host(&g, &d, &bus, &rx, false),
                Err(Fail::Retry)
            ));
            assert!(bus.read().hints.contains(&BUSY_HINT));

            let (g, h, bus, tx, rx) = confirm_rig();
            h.link.send(Msg::Pair(PairStep::Verify)).unwrap();
            h.link.send(Msg::Pair(PairStep::Rejected)).unwrap();
            assert!(matches!(
                confirm_host(&g, &d, &bus, &rx, false),
                Err(Fail::Fatal(_))
            ));
            // the user saying the codes differ refuses too, and nothing is confirmed either way
            let (g2, h2, bus2, tx2, rx2) = confirm_rig();
            h2.link.send(Msg::Pair(PairStep::HostAccepted)).unwrap();
            tx2.send(UiCmd::Confirm(false)).unwrap();
            assert!(matches!(
                confirm_host(&g2, &d, &bus2, &rx2, true),
                Err(Fail::Fatal(_))
            ));
            assert_eq!(d.0.load(Relaxed), 0);
            drop((g, tx, bus, h2));
        }

        // hands out one prepared session, as a server that picks the host would
        struct Canned {
            sess: Mutex<Option<Session>>,
            verifying: bool,
        }

        impl Dialer for Canned {
            fn dial(&self, _: &Identity, _: Dial, _: &HsHello) -> Result<Session, NetError> {
                lock(&self.sess)
                    .take()
                    .ok_or(NetError::Io(io::ErrorKind::NotConnected.into()))
            }
            fn label(&self) -> String {
                "test".into()
            }
            fn verifying(&self) -> bool {
                self.verifying
            }
        }

        fn redial_rig(verifying: bool) -> (Canned, Session, Identity, HsHello) {
            let (g, h) = test_pair();
            let d = Canned {
                sess: Mutex::new(Some(g)),
                verifying,
            };
            let hs = HsHello {
                proto: PROTO,
                role: Role::Guest,
                name: Name::new("g").unwrap(),
                verify: false,
            };
            (d, h, Identity::generate().unwrap(), hs)
        }

        fn heard_hello(h: &Session) -> bool {
            loop {
                match h.inbox.recv_timeout(Duration::from_secs(5)) {
                    Ok(In::Msg(Msg::Hello(_))) => return true,
                    Ok(In::Closed(_)) | Err(_) => return false,
                    Ok(_) => {}
                }
            }
        }

        #[test]
        fn a_redial_to_a_host_other_than_the_verified_one_ends_the_guest() {
            let (d, h, id, hs) = redial_rig(false);
            let tree = RwLock::new(GTree::new());
            let verified = test_keys(9);
            match redial_once(&d, &id, &hs, &verified, &tree) {
                Err(Fail::Fatal(e)) => assert_eq!(e.to_string(), HOST_CHANGED),
                _ => panic!("a swapped host must end the guest"),
            }
            assert!(
                !heard_hello(&h),
                "nothing is sent to a host that was not verified"
            );
        }

        #[test]
        fn a_redial_that_would_need_the_code_compared_ends_the_guest() {
            let (d, h, id, hs) = redial_rig(true);
            let tree = RwLock::new(GTree::new());
            let verified = lock(&d.sess).as_ref().unwrap().link.peer_keys().clone();
            match redial_once(&d, &id, &hs, &verified, &tree) {
                Err(Fail::Fatal(e)) => assert_eq!(e.to_string(), REAPPROVE),
                _ => panic!("a redial nobody can confirm must end the guest"),
            }
            assert!(!heard_hello(&h));
        }

        #[test]
        fn a_redial_to_the_verified_host_goes_on_to_the_hello() {
            let (d, h, id, hs) = redial_rig(false);
            let tree = RwLock::new(GTree::new());
            let verified = lock(&d.sess).as_ref().unwrap().link.peer_keys().clone();
            let t = thread::spawn(move || redial_once(&d, &id, &hs, &verified, &tree).err());
            assert!(heard_hello(&h), "the verified host is greeted");
            h.link.close(CloseReason::Local);
            assert!(matches!(t.join().unwrap(), Some(Fail::Retry)));
        }

        #[test]
        fn a_session_is_installed_only_with_the_verified_host_keys() {
            let (g, h) = test_pair();
            let real = g.link.peer_keys().clone();
            assert!(same_host(&g, &real).is_ok());
            let e = same_host(&g, &test_keys(9)).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
            assert_eq!(e.to_string(), HOST_CHANGED);
            assert!(!heard_hello(&h));
        }

        const FORGEABLE: [Reject; 4] = [
            Reject::KeyMismatch,
            Reject::UnknownPeer,
            Reject::PairingDisabled,
            Reject::Refused,
        ];

        #[test]
        fn every_close_reason_reads_as_one_short_line() {
            let all = [
                CloseReason::Eof,
                CloseReason::Io(io::ErrorKind::TimedOut),
                CloseReason::Io(io::ErrorKind::ConnectionReset),
                CloseReason::Io(io::ErrorKind::BrokenPipe),
                CloseReason::Io(io::ErrorKind::PermissionDenied),
                CloseReason::Protocol("snapshot parts out of order"),
                CloseReason::Revoked,
                CloseReason::Local,
            ];
            for why in &all {
                let t = close_text(why);
                assert!(!t.is_empty() && t.len() <= 60, "{t}");
                assert!(!t.chars().any(char::is_control), "{t}");
            }
            assert_eq!(close_text(&CloseReason::Eof), "host closed the connection");
            assert_eq!(
                close_text(&CloseReason::Io(io::ErrorKind::TimedOut)),
                "connection timed out"
            );
            assert_eq!(
                close_text(&CloseReason::Protocol("snapshot parts out of order")),
                "protocol error: snapshot parts out of order"
            );
            let other = close_text(&CloseReason::Io(io::ErrorKind::PermissionDenied));
            assert!(other.starts_with("network error: "), "{other}");
        }

        #[test]
        fn forged_rejects_never_end_the_reconnect_loop() {
            for r in FORGEABLE {
                assert!(matches!(
                    classify(NetError::Rejected(r), false),
                    Fail::Unverified
                ));
            }
            assert!(matches!(
                classify(
                    NetError::Handshake("handshake authentication failed"),
                    false
                ),
                Fail::Unverified
            ));
            assert!(matches!(
                classify(NetError::Rejected(Reject::RateLimited), false),
                Fail::Retry
            ));
        }

        #[test]
        fn a_cloud_server_ending_the_session_stops_the_reconnect_loop() {
            for first in [true, false] {
                let Fail::Fatal(e) = classify(NetError::Ended("the project was deleted"), first)
                else {
                    panic!("an end from the cloud server must stop the guest");
                };
                assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
            }
        }

        #[test]
        fn forged_rejects_on_first_connect_are_reported_unverified_without_repair_advice() {
            for r in FORGEABLE {
                let Fail::Fatal(e) = classify(NetError::Rejected(r), true) else {
                    panic!("first-connect reject must be reported");
                };
                let msg = e.to_string();
                assert!(msg.starts_with("unverified response from host"), "{msg}");
                assert!(!msg.contains("repair") && !msg.contains("revoked"), "{msg}");
            }
            assert!(matches!(
                classify(NetError::Rejected(Reject::RateLimited), true),
                Fail::Retry
            ));
        }

        #[test]
        fn authenticated_key_mismatch_stays_fatal() {
            for first in [true, false] {
                assert!(matches!(
                    classify(NetError::KeyMismatch, first),
                    Fail::Fatal(_)
                ));
            }
        }

        #[test]
        fn sessions_dying_young_back_off_and_a_healthy_one_dials_at_once() {
            let (wait, mut carried) = redial_policy(Duration::ZERO, false);
            assert_eq!(wait, Duration::ZERO, "the first loss dials at once");
            assert_eq!(carried, BACKOFF_MIN);
            let mut waits = Vec::new();
            for _ in 0..20 {
                let (w, c) = redial_policy(carried, false);
                waits.push(w);
                carried = c;
            }
            assert_eq!(waits[0], BACKOFF_MIN);
            assert!(waits.windows(2).all(|p| p[0] <= p[1]));
            assert!(waits.iter().all(|&w| w <= SHORT_SESSION_BACKOFF_MAX));
            assert_eq!(waits[19], SHORT_SESSION_BACKOFF_MAX);
            assert_eq!(
                redial_policy(carried, true),
                (Duration::ZERO, Duration::ZERO)
            );
            assert_eq!(
                redial_policy(Duration::ZERO, true),
                (Duration::ZERO, Duration::ZERO)
            );
        }

        #[test]
        fn a_link_is_silent_after_three_missed_pings() {
            let t0 = Instant::now();
            assert_eq!(SILENT_AFTER, PING_EVERY * 3);
            assert!(!link_silent(
                t0,
                t0 + SILENT_AFTER - Duration::from_millis(1)
            ));
            assert!(link_silent(t0, t0 + SILENT_AFTER));
            assert!(!link_silent(t0 + SILENT_AFTER, t0));
        }

        #[test]
        fn scopes_match_by_ancestor_the_same_as_by_scan() {
            let rp = |s: &str| RelPath::new(s).unwrap();
            let paths = ["a", "a/b", "a/b/c.txt", "ab/c", "x/y/z", "q"].map(rp);
            let mut own: FxHashSet<RelPath> = FxHashSet::default();
            for i in 0..SCOPE_SCAN_MAX + 8 {
                own.insert(rp(&format!("pad{i}/inner")));
            }
            let check = |own: &FxHashSet<RelPath>| {
                for p in &paths {
                    assert_eq!(
                        under_scope(own, p),
                        own.iter().any(|s| p.starts_with(s)),
                        "{}",
                        p.as_str()
                    );
                }
            };
            check(&own);
            assert!(!under_scope(&own, &rp("pad1")));
            assert!(under_scope(&own, &rp("pad1/inner/deep/file")));
            own.insert(rp("a/b"));
            check(&own);
            assert!(under_scope(&own, &rp("a/b")) && under_scope(&own, &rp("a/b/c.txt")));
            assert!(!under_scope(&own, &rp("a")) && !under_scope(&own, &rp("ab/c")));
            own.insert(RelPath::root());
            check(&own);
            assert!(under_scope(&own, &rp("q")));
            assert!(!under_scope(&FxHashSet::default(), &rp("q")));
        }

        use crate::proto::Meta;

        struct Dir(std::path::PathBuf);
        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        fn pending_meta(size: u64) -> Meta {
            Meta {
                kind: Kind::File,
                perm: 0o644,
                size,
                mtime_ns: 0,
                ctime_ns: 0,
                hash: None,
                link: None,
                git_ro: false,
            }
        }

        fn upsert(name: &str, size: u64, ver: u64) -> Change {
            Change::Upsert {
                path: RelPath::new(name).unwrap(),
                meta: pending_meta(size),
                ver,
            }
        }

        fn hash_of(data: &[u8]) -> Hash32 {
            *blake3::hash(data).as_bytes()
        }

        // a host holding rule file contents by version; the first request also applies `bump` to the tree
        struct Host {
            files: Mutex<FxHashMap<u64, Vec<u8>>>,
            rounds: std::sync::atomic::AtomicUsize,
            tree: Arc<RwLock<GTree>>,
            bump: Mutex<Option<Change>>,
            // submitted requests wait here for the test to answer them
            windowed: AtomicBool,
            queued: Mutex<Vec<(Op, super::super::cache::Done)>>,
        }

        impl Remote for Host {
            fn call(&self, op: Op, _d: Instant) -> Result<Reply, crate::net::rpc::RpcError> {
                use crate::net::rpc::RpcError;
                self.rounds.fetch_add(1, Relaxed);
                if let Some(c) = lock(&self.bump).take() {
                    self.tree.write().unwrap().apply(&c, &mut Vec::new());
                }
                let Op::FetchMany { items } = op else {
                    return Err(RpcError::Closed);
                };
                let files = lock(&self.files);
                let items = items
                    .into_iter()
                    .map(|(p, w)| match w {
                        Want::Ver(k) => match files.get(&k.ver) {
                            Some(b) => (p, Ok((hash_of(b), crate::proto::Bytes(b.clone())))),
                            None => (p, Err(crate::proto::WireErr::Gone)),
                        },
                        Want::Hash(h) => match files.values().find(|b| hash_of(b) == h) {
                            Some(b) => (p, Ok((h, crate::proto::Bytes(b.clone())))),
                            None => (p, Err(crate::proto::WireErr::NotFound)),
                        },
                    })
                    .collect();
                Ok(Reply::Blobs { items })
            }
            fn call_stream(
                &self,
                _op: Op,
                _sink: Box<dyn crate::net::rpc::ChunkSink>,
                _d: Instant,
            ) -> Result<Reply, crate::net::rpc::RpcError> {
                Err(crate::net::rpc::RpcError::Closed)
            }
            fn submit(
                &self,
                op: Op,
                done: super::super::cache::Done,
            ) -> Result<crate::proto::ReqId, crate::net::rpc::RpcError> {
                if !self.windowed.load(Relaxed) {
                    return Err(crate::net::rpc::RpcError::Closed);
                }
                let mut q = lock(&self.queued);
                q.push((op, done));
                Ok(q.len() as crate::proto::ReqId)
            }
            fn submit_stream(
                &self,
                _op: Op,
                _sink: Box<dyn crate::net::rpc::ChunkSink>,
                _done: super::super::cache::Done,
            ) -> Result<crate::proto::ReqId, crate::net::rpc::RpcError> {
                Err(crate::net::rpc::RpcError::Closed)
            }
            fn send_chunk(
                &self,
                _id: crate::proto::ReqId,
                _off: u64,
                _last: bool,
                _data: Vec<u8>,
            ) -> Result<(), crate::net::rpc::RpcError> {
                Ok(())
            }
            fn cancel(&self, _id: crate::proto::ReqId) {}
        }

        struct Rig {
            cache: BlobCache,
            tree: Arc<RwLock<GTree>>,
            host: Arc<Host>,
            _dir: Dir,
        }

        fn rig(files: &[(u64, &[u8])], nodes: &[(&str, u64, u64)]) -> Rig {
            static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let dir = Dir(std::env::temp_dir().join(format!(
                "proj-rules-{}-{}",
                std::process::id(),
                N.fetch_add(1, Relaxed)
            )));
            let _ = std::fs::remove_dir_all(&dir.0);
            let tree = Arc::new(RwLock::new(GTree::new()));
            {
                let mut t = tree.write().unwrap();
                for (name, size, ver) in nodes {
                    t.apply(&upsert(name, *size, *ver), &mut Vec::new());
                }
                t.set_version(9, 1);
            }
            let host = Arc::new(Host {
                files: Mutex::new(files.iter().map(|(v, b)| (*v, b.to_vec())).collect()),
                rounds: std::sync::atomic::AtomicUsize::new(0),
                tree: tree.clone(),
                bump: Mutex::new(None),
                windowed: AtomicBool::new(false),
                queued: Mutex::new(Vec::new()),
            });
            let slot = RemoteSlot::new();
            slot.set(Some(host.clone() as Arc<dyn Remote>));
            let cache = BlobCache::open(
                &CacheConfig {
                    dir: dir.0.clone(),
                    cap: Some(1 << 30),
                },
                slot,
            )
            .unwrap();
            Rig {
                cache,
                tree,
                host,
                _dir: dir,
            }
        }

        #[test]
        fn every_rule_batch_is_in_flight_before_any_reply_lands() {
            let blobs: Vec<Vec<u8>> = (0..3u8).map(|i| vec![b'a' + i; 2 << 20]).collect();
            let files: Vec<(u64, &[u8])> = blobs
                .iter()
                .enumerate()
                .map(|(i, b)| (i as u64 + 1, &b[..]))
                .collect();
            let r = rig(&files, &[]);
            r.host.windowed.store(true, Relaxed);
            let todo: Vec<(RelPath, Hash32, u64)> = blobs
                .iter()
                .enumerate()
                .map(|(i, b)| {
                    let p = RelPath::new(&format!("r{i}/.gitignore")).unwrap();
                    (p, hash_of(b), b.len() as u64)
                })
                .collect();
            std::thread::scope(|sc| {
                let run = sc.spawn(|| prefetch_rules(&r.cache, &todo));
                let end = Instant::now() + Duration::from_secs(5);
                while lock(&r.host.queued).len() < todo.len() {
                    assert!(Instant::now() < end, "batches were not all sent");
                    std::thread::sleep(Duration::from_millis(2));
                }
                let queued: Vec<_> = lock(&r.host.queued).drain(..).collect();
                for (op, done) in queued.into_iter().rev() {
                    done(r.host.call(op, Instant::now()));
                }
                run.join().unwrap();
            });
            for (_, h, _) in &todo {
                assert!(r.cache.contains(h));
            }
            assert_eq!(r.host.rounds.load(Relaxed), todo.len());
        }

        fn found_at(r: &Rig, name: &str) -> RuleFile {
            let t = r.tree.read().unwrap();
            let p = RelPath::new(name).unwrap();
            let id = t.resolve(&p).unwrap();
            rule_file(id, t.get(id).unwrap(), p, t.index_id())
        }

        #[test]
        fn a_pending_rule_file_carries_the_version_to_fetch_it_by() {
            let r = rig(&[], &[(".gitignore", 8, 5)]);
            let f = found_at(&r, ".gitignore");
            let k = f.pending.map(|(_, k)| k);
            assert_eq!(
                k,
                Some(VerKey {
                    index: 9,
                    ver: 5,
                    size: 8
                })
            );
            assert_eq!((f.hash, f.size), (None, 8));
            r.tree.write().unwrap().apply(
                &Change::Upsert {
                    path: RelPath::new(".gitignore").unwrap(),
                    meta: Meta {
                        hash: Some([3; 32]),
                        ..pending_meta(8)
                    },
                    ver: 6,
                },
                &mut Vec::new(),
            );
            let f = found_at(&r, ".gitignore");
            assert_eq!((f.pending, f.hash), (None, Some([3; 32])));
        }

        #[test]
        fn pending_rule_files_are_fetched_in_one_round_and_learned() {
            let (gi, ig) = (&b"target/\n"[..], &b"*.log\n"[..]);
            let r = rig(
                &[(5, gi), (6, ig)],
                &[
                    (".gitignore", gi.len() as u64, 5),
                    (".ignore", ig.len() as u64, 6),
                ],
            );
            let mut found = vec![found_at(&r, ".gitignore"), found_at(&r, ".ignore")];
            resolve_pending(&r.cache, &r.tree, &mut found);

            assert_eq!(r.host.rounds.load(Relaxed), 1);
            assert_eq!(found[0].hash, Some(hash_of(gi)));
            assert_eq!(found[1].hash, Some(hash_of(ig)));
            assert!(found.iter().all(|f| f.pending.is_none()));
            assert!(r.cache.contains(&hash_of(gi)) && r.cache.contains(&hash_of(ig)));
            let learned = found_at(&r, ".gitignore");
            assert_eq!(learned.hash, Some(hash_of(gi)));
        }

        #[test]
        fn a_rule_file_replaced_under_the_fetch_is_retried_at_its_new_version() {
            let new = &b"node_modules/\n"[..];
            let r = rig(&[(6, new)], &[(".gitignore", 8, 5)]);
            *lock(&r.host.bump) = Some(upsert(".gitignore", new.len() as u64, 6));
            let mut found = vec![found_at(&r, ".gitignore")];
            resolve_pending(&r.cache, &r.tree, &mut found);

            assert_eq!(r.host.rounds.load(Relaxed), 2);
            assert_eq!(found[0].hash, Some(hash_of(new)));
            assert_eq!(found_at(&r, ".gitignore").hash, Some(hash_of(new)));
        }

        #[test]
        fn an_unresolvable_rule_file_is_left_without_a_hash() {
            let r = rig(&[], &[(".gitignore", 8, 5)]);
            let mut found = vec![found_at(&r, ".gitignore")];
            resolve_pending(&r.cache, &r.tree, &mut found);

            assert_eq!(r.host.rounds.load(Relaxed), 1);
            assert_eq!((found[0].hash, found[0].pending), (None, None));
            assert!(found_at(&r, ".gitignore").pending.is_some());
        }

        #[test]
        fn a_pending_rule_file_over_the_text_limit_is_not_fetched() {
            let r = rig(&[], &[(".gitignore", TEXT_MAX as u64 + 1, 5)]);
            let mut found = vec![found_at(&r, ".gitignore")];
            resolve_pending(&r.cache, &r.tree, &mut found);
            assert_eq!(r.host.rounds.load(Relaxed), 0);
            assert!(found[0].hash.is_none());
        }
    }
}
