use super::engine::{Attach, Engine, GuestId};
use crate::crypto::noise::{Gate, Reject};
use crate::crypto::trust::{Identity, PeerKey};
use crate::net::conn::{Dial, NetError, Out, Session, accept_stream, dial_stream};
use crate::net::rpc::{Rpc, RpcError};
use crate::proto::{
    Body, Bytes, CHUNK_MAX, Expect, Hello, INLINE_MAX, LinkTarget, Meta, Mk, Msg, Name, Op, PROTO,
    Push, RelPath, Reply, Version, WireErr,
    hs::{HsHello, HsMode, Role},
};
use crossbeam_channel::bounded;
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::PathBuf,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

const REPLY_WAIT: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, PartialEq)]
pub enum LocalErr {
    // the entry is not what the caller expected; nothing was changed
    Conflict { current: Option<Meta> },
    Wire(WireErr),
    Closed,
}

// admits exactly one key, and never pairs
struct OnlyKey(PeerKey);

impl Gate for OnlyKey {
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

fn net_err(e: NetError) -> io::Error {
    match e {
        NetError::Io(e) => e,
        e => io::Error::other(format!("local session failed: {e:?}")),
    }
}

fn rpc_err(e: RpcError) -> LocalErr {
    match e {
        RpcError::Wire(e) => LocalErr::Wire(e),
        RpcError::Closed => LocalErr::Closed,
        RpcError::Timeout => LocalErr::Wire(WireErr::Io),
        RpcError::Busy => LocalErr::Wire(WireErr::Busy),
    }
}

fn done(r: Result<Reply, RpcError>) -> Result<Meta, LocalErr> {
    match r {
        Ok(Reply::Done { meta }) => Ok(meta),
        Ok(Reply::Conflict { current, .. }) => Err(LocalErr::Conflict { current }),
        Ok(_) => Err(LocalErr::Wire(WireErr::Invalid)),
        Err(e) => Err(rpc_err(e)),
    }
}

// speaks the wire protocol over a socketpair so writes meet the same compare-and-set, merge and ignore rules as a remote guest
pub struct LocalClient {
    rpc: Arc<Rpc>,
    id: GuestId,
    key: PeerKey,
    spool: PathBuf,
}

impl LocalClient {
    pub(crate) fn connect(engine: &Engine, who: Attach) -> io::Result<Self> {
        let (a, b) = crate::sys::ipc::pair()?;
        let host = Identity::generate()?;
        let guest = Identity::generate()?;
        let (host_key, key) = (host.public.clone(), guest.id());
        let host_hello = HsHello {
            proto: PROTO,
            role: Role::Host,
            name: engine.core().project.clone(),
            verify: false,
        };
        let accepting = thread::Builder::new()
            .name("proj-local-hs".into())
            .spawn(move || accept_stream(b, &host, &host_hello, &mut OnlyKey(key)))?;
        let me = HsHello {
            proto: PROTO,
            role: Role::Guest,
            name: who.name.clone(),
            verify: false,
        };
        let dialed = dial_stream(a, &guest, Dial::Resume(host_key), &me);
        let accepted = accepting
            .join()
            .map_err(|_| io::Error::other("local handshake panicked"))?;
        let sess = dialed.map_err(net_err)?;
        let (host_side, _) = accepted.map_err(net_err)?;
        let id = engine
            .attach(host_side, who)
            .map_err(|b| io::Error::other(format!("the engine refused the local client: {b:?}")))?;
        let Session { link, inbox, .. } = sess;
        let rpc = Rpc::new(link.clone());
        let build = Name::new(env!("CARGO_PKG_VERSION"))
            .map_err(|_| io::Error::other("invalid build name"))?;
        link.send(Msg::Hello(Hello {
            proto: PROTO,
            build,
            have: None,
        }))
        .map_err(|_| io::Error::other("the local session closed"))?;
        // replies are routed by the link itself; this keeps the pushes acknowledged so the host never counts us as lagging
        let (r, l) = (rpc.clone(), link);
        thread::Builder::new()
            .name("proj-local".into())
            .spawn(move || {
                for i in inbox.iter() {
                    if let Some(Msg::Push(Push::Changes { seq, .. })) = r.dispatch(i) {
                        let _ = l.send(Msg::Ack { seq });
                    }
                }
            })?;
        Ok(Self {
            rpc,
            id,
            key,
            spool: engine.spool_dir().to_path_buf(),
        })
    }

    // the id the engine knows this client by, as it appears as the origin of the batches it causes
    pub fn id(&self) -> GuestId {
        self.id
    }

    // the ephemeral key this client attached with, for Engine::drop_key
    pub fn key(&self) -> PeerKey {
        self.key
    }

    pub(crate) fn call(&self, op: Op) -> Result<Reply, RpcError> {
        self.rpc.call(op, Instant::now() + REPLY_WAIT)
    }

    // a request whose reply streams chunks, such as a ranged read
    #[cfg(test)]
    pub(crate) fn call_stream(
        &self,
        op: Op,
        sink: Box<dyn crate::net::rpc::ChunkSink>,
    ) -> Result<Reply, RpcError> {
        self.rpc.call_stream(op, sink, Instant::now() + REPLY_WAIT)
    }

    // writes `len` bytes read from `data` as `path`, provided the entry is still what `base` expects
    pub fn commit(
        &self,
        path: &RelPath,
        base: Expect,
        data: &mut dyn Read,
        len: u64,
        perm: Option<u16>,
        mtime_ns: Option<i64>,
    ) -> Result<Meta, LocalErr> {
        let io_err = |_: io::Error| LocalErr::Wire(WireErr::Io);
        let short = LocalErr::Wire(WireErr::Invalid);
        let mut hasher = blake3::Hasher::new();
        if len <= INLINE_MAX as u64 {
            let mut buf = Vec::with_capacity(len as usize);
            Read::take(&mut *data, len)
                .read_to_end(&mut buf)
                .map_err(io_err)?;
            if buf.len() as u64 != len {
                return Err(short);
            }
            hasher.update(&buf);
            let op = Op::Commit {
                path: path.clone(),
                base,
                new: Version {
                    hash: *hasher.finalize().as_bytes(),
                    size: len,
                },
                perm,
                body: Body::Inline(Bytes(buf)),
                sync: false,
                mtime_ns,
            };
            return done(self.call(op));
        }
        // the hash must be sent before the content, so a stream is spooled to a file that has no name
        let mut spool = self.spool_file().map_err(io_err)?;
        let mut buf = vec![0u8; CHUNK_MAX];
        let mut left = len;
        while left > 0 {
            let n = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
            match data.read(&mut buf[..n]) {
                Ok(0) => return Err(short),
                Ok(k) => {
                    hasher.update(&buf[..k]);
                    spool.write_all(&buf[..k]).map_err(io_err)?;
                    left -= k as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(io_err(e)),
            }
        }
        spool.seek(SeekFrom::Start(0)).map_err(io_err)?;
        let op = Op::Commit {
            path: path.clone(),
            base,
            new: Version {
                hash: *hasher.finalize().as_bytes(),
                size: len,
            },
            perm,
            body: Body::Stream { len },
            sync: false,
            mtime_ns,
        };
        let (tx, rx) = bounded(1);
        let id = self
            .rpc
            .submit(
                op,
                Box::new(move |r| {
                    let _ = tx.send(r);
                }),
            )
            .map_err(rpc_err)?;
        let mut off = 0u64;
        while off < len {
            let n = buf
                .len()
                .min(usize::try_from(len - off).unwrap_or(usize::MAX));
            if let Err(e) = spool.read_exact(&mut buf[..n]) {
                self.rpc.cancel(id);
                return Err(io_err(e));
            }
            off += n as u64;
            let out = Out::Chunk {
                id,
                off: off - n as u64,
                last: off == len,
                data: buf[..n].to_vec(),
            };
            if self.rpc.link().send_out(out).is_err() {
                self.rpc.cancel(id);
                return Err(LocalErr::Closed);
            }
        }
        let wait = REPLY_WAIT + Duration::from_secs(len >> 20);
        match rx.recv_timeout(wait) {
            Ok(r) => done(r),
            Err(_) => {
                self.rpc.cancel(id);
                Err(LocalErr::Wire(WireErr::Io))
            }
        }
    }

    pub fn remove(&self, path: &RelPath, expect: Expect) -> Result<Meta, LocalErr> {
        done(self.call(Op::Remove {
            path: path.clone(),
            expect,
        }))
    }

    pub fn mkdir(&self, path: &RelPath, perm: u16) -> Result<Meta, LocalErr> {
        done(self.call(Op::Mk {
            path: path.clone(),
            what: Mk::Dir { perm },
        }))
    }

    pub fn symlink(&self, path: &RelPath, target: &LinkTarget) -> Result<Meta, LocalErr> {
        done(self.call(Op::Mk {
            path: path.clone(),
            what: Mk::Symlink {
                target: target.clone(),
            },
        }))
    }

    fn spool_file(&self) -> io::Result<File> {
        let mut r = [0u8; 8];
        getrandom::fill(&mut r).map_err(|_| io::Error::other("system random source failed"))?;
        let path = self
            .spool
            .join(format!("spool-{:016x}", u64::from_le_bytes(r)));
        let f =
            crate::sys::private_mode(OpenOptions::new().read(true).write(true).create_new(true))
                .open(&path)?;
        let _ = std::fs::remove_file(&path);
        Ok(f)
    }
}

impl Drop for LocalClient {
    fn drop(&mut self) {
        self.rpc.link().close(crate::net::conn::CloseReason::Local);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::engine::tests::started;
    use std::path::Path;

    fn rp(s: &str) -> RelPath {
        RelPath::new(s).unwrap()
    }

    fn noise(n: usize) -> Vec<u8> {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    fn put(c: &LocalClient, path: &str, base: Expect, body: &[u8]) -> Result<Meta, LocalErr> {
        c.commit(
            &rp(path),
            base,
            &mut &body[..],
            body.len() as u64,
            None,
            None,
        )
    }

    #[test]
    fn a_small_file_is_committed_inline() {
        let (t, e) = started(|_| {});
        let c = e.local().unwrap();
        let meta = put(&c, "a.txt", Expect::Absent, b"hello").unwrap();
        assert_eq!(meta.size, 5);
        assert_eq!(meta.hash, Some(*blake3::hash(b"hello").as_bytes()));
        assert_eq!(std::fs::read(t.0.join("root/a.txt")).unwrap(), b"hello");
        drop(c);
        e.stop().unwrap();
    }

    #[test]
    fn a_large_file_is_committed_as_a_stream_of_chunks() {
        let (t, e) = started(|_| {});
        let c = e.local().unwrap();
        let body = noise(3 * CHUNK_MAX + 17);
        assert!(body.len() > INLINE_MAX);
        let meta = put(&c, "big.bin", Expect::Absent, &body).unwrap();
        assert_eq!(meta.size, body.len() as u64);
        assert_eq!(meta.hash, Some(*blake3::hash(&body).as_bytes()));
        assert_eq!(std::fs::read(t.0.join("root/big.bin")).unwrap(), body);
        let left: Vec<_> = std::fs::read_dir(t.0.join("state"))
            .unwrap()
            .flatten()
            .filter(|d| d.file_name().to_string_lossy().starts_with("spool-"))
            .collect();
        assert!(left.is_empty());
        drop(c);
        e.stop().unwrap();
    }

    #[test]
    fn a_stale_expectation_is_a_conflict_that_changes_nothing() {
        let (t, e) = started(|_| {});
        let c = e.local().unwrap();
        let v1 = put(&c, "f", Expect::Absent, b"one").unwrap();
        let v2 = put(&c, "f", Expect::Is(v1.version().unwrap()), b"two").unwrap();
        match put(&c, "f", Expect::Is(v1.version().unwrap()), b"three") {
            Err(LocalErr::Conflict { current: Some(m) }) => assert_eq!(m.hash, v2.hash),
            other => panic!("expected a conflict, got {other:?}"),
        }
        assert!(matches!(
            put(&c, "f", Expect::Absent, b"four"),
            Err(LocalErr::Conflict { .. })
        ));
        assert_eq!(std::fs::read(t.0.join("root/f")).unwrap(), b"two");
        drop(c);
        e.stop().unwrap();
    }

    #[test]
    fn a_source_shorter_than_its_length_is_refused() {
        let (t, e) = started(|_| {});
        let c = e.local().unwrap();
        let r = c.commit(&rp("s"), Expect::Absent, &mut &b"abc"[..], 10, None, None);
        assert_eq!(r, Err(LocalErr::Wire(WireErr::Invalid)));
        let long = noise(INLINE_MAX + 100);
        let r = c.commit(
            &rp("l"),
            Expect::Absent,
            &mut &long[..INLINE_MAX + 50],
            long.len() as u64,
            None,
            None,
        );
        assert_eq!(r, Err(LocalErr::Wire(WireErr::Invalid)));
        assert!(!t.0.join("root/s").exists() && !t.0.join("root/l").exists());
        drop(c);
        e.stop().unwrap();
    }

    #[test]
    fn directories_links_and_removals_follow_the_same_rules() {
        let (t, e) = started(|_| {});
        let c = e.local().unwrap();
        let d = c.mkdir(&rp("d"), 0o755).unwrap();
        assert_eq!(d.kind, crate::proto::Kind::Dir);
        let target = LinkTarget::new("../f").unwrap();
        let l = c.symlink(&rp("d/l"), &target).unwrap();
        assert_eq!(l.kind, crate::proto::Kind::Symlink);
        assert_eq!(
            std::fs::read_link(t.0.join("root/d/l")).unwrap(),
            Path::new("../f")
        );
        let f = put(&c, "f", Expect::Absent, b"x").unwrap();
        assert!(matches!(
            c.remove(&rp("f"), Expect::Absent),
            Err(LocalErr::Conflict { .. })
        ));
        c.remove(&rp("f"), Expect::Is(f.version().unwrap()))
            .unwrap();
        assert!(!t.0.join("root/f").exists());
        drop(c);
        e.stop().unwrap();
    }
}
