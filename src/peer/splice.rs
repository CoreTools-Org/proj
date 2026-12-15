// one end of a lan peer session whose path segments travel inside sync sessions as `Signal::Seg`: the path
// layer runs over a byte pipe, the pipe's bytes go out in segments under a credit window, and the direct quic
// upgrade looks for interface routes only, with no stun

use crate::cloud::{
    direct::{self, Cand, Params, Signals},
    driver::{self, SIGNAL_MAX},
    path::{CarrierId, PathRole},
    rt,
};
use crate::net::conn::Link;
use crate::proto::{
    Bytes, Msg,
    peer::{SEG_MAX, SPLICE_WINDOW, SessionId, Signal},
};
use crate::sys::ipc::PairStream;
use std::{
    io,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, DuplexStream, ReadHalf, WriteHalf},
    sync::{Semaphore, mpsc, watch},
    task::AbortHandle,
};

const PIPE_BUF: usize = 256 << 10;
// a full bulk queue is retried this often; the queue drains at the speed of the sync session
const FULL_RETRY: Duration = Duration::from_millis(2);
// segments waiting to be written; with the byte window this bounds what the other end can make this one hold
const SEGS_MAX: usize = 4096;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// how a splice end reaches the other end
pub trait SigOut: Send + Sync {
    // a segment, queued behind file data without waiting: a full queue hands it back, None means gone for good
    fn bulk(&self, s: Signal) -> Result<(), Option<Signal>>;
    // credits, candidates and closes; false once the way out is gone
    fn ctl(&self, s: Signal) -> bool;
}

// the sync session a splice end sends on
pub struct LinkOut(pub Link);

impl SigOut for LinkOut {
    fn bulk(&self, s: Signal) -> Result<(), Option<Signal>> {
        self.0
            .offer_bulk(Msg::Signal(s))
            .map_err(|m| match m.map(|m| *m) {
                Some(Msg::Signal(s)) => Some(s),
                _ => None,
            })
    }

    fn ctl(&self, s: Signal) -> bool {
        self.0.send(Msg::Signal(s)).is_ok()
    }
}

// segments the other end sent and this end has not yet written and credited back; more than its window
// is a breach the session does not survive
struct Inbox {
    tx: mpsc::Sender<Vec<u8>>,
    held: Arc<AtomicUsize>,
}

impl Inbox {
    fn new() -> (Self, mpsc::Receiver<Vec<u8>>, Arc<AtomicUsize>) {
        let (tx, rx) = mpsc::channel(SEGS_MAX);
        let held = Arc::new(AtomicUsize::new(0));
        (
            Self {
                tx,
                held: held.clone(),
            },
            rx,
            held,
        )
    }

    // false once the other end sent past its window or queued more segments than may wait
    fn put(&self, data: Vec<u8>) -> bool {
        if data.is_empty() {
            return true;
        }
        let len = data.len();
        let before = self.held.fetch_add(len, Ordering::AcqRel);
        if before + len > SPLICE_WINDOW as usize {
            return false;
        }
        match self.tx.try_send(data) {
            Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => true,
            Err(mpsc::error::TrySendError::Full(_)) => false,
        }
    }
}

// where the segments, credits and candidates the other end sent are handed in
pub struct SpliceIn {
    segs: Inbox,
    credit: Arc<Semaphore>,
    cands: watch::Sender<Option<Cand>>,
    tasks: Mutex<Vec<AbortHandle>>,
}

impl SpliceIn {
    // false when the other end broke its window; the caller then ends the session
    #[must_use]
    pub fn seg(&self, data: Vec<u8>) -> bool {
        self.segs.put(data)
    }

    // a credit never lets the window grow past its size, whatever the other end claims
    pub fn credit(&self, bytes: u32) {
        let room = (SPLICE_WINDOW as usize).saturating_sub(self.credit.available_permits());
        self.credit.add_permits((bytes as usize).min(room));
    }

    pub fn cand(&self, text: &str) {
        if let Some(c) = direct::parse_cand(text) {
            self.cands.send_replace(Some(c));
        }
    }

    // the pipe, the upgrade and the path session stop, so the node's stream ends even before the node closes it
    pub fn close(&self) {
        for t in lock(&self.tasks).drain(..) {
            t.abort();
        }
    }
}

impl Drop for SpliceIn {
    fn drop(&mut self) {
        self.close();
    }
}

// the byte stream the node's handshake and session run over, and where the other end's traffic goes in;
// `ended` runs once the path session is over
pub fn open(
    session: SessionId,
    secret: [u8; 32],
    role: PathRole,
    out: Arc<dyn SigOut>,
    upgrade: bool,
    ended: Box<dyn FnOnce() + Send>,
) -> io::Result<(PairStream, Arc<SpliceIn>)> {
    let h = rt::handle()?;
    let _in_rt = h.enter();
    let (app, drv) = crate::sys::ipc::pair()?;
    let (handle, carriers) = driver::channel();
    let path = driver::spawn_session(drv, carriers, role)?.abort_handle();
    let (near, far) = tokio::io::duplex(PIPE_BUF);
    let (nr, nw) = tokio::io::split(near);
    handle.attach(CarrierId::Relay, driver::stream_link(nr, nw));
    let (fr, fw) = tokio::io::split(far);
    let credit = Arc::new(Semaphore::new(SPLICE_WINDOW as usize));
    let (inbox, seg_rx, held) = Inbox::new();
    let (cand_tx, cand_rx) = watch::channel(None);
    let mut tasks = vec![
        path,
        tokio::spawn(send_segs(session, fr, credit.clone(), out.clone())).abort_handle(),
        tokio::spawn(take_segs(session, fw, seg_rx, held, out.clone())).abort_handle(),
    ];
    if upgrade {
        let (sig_tx, mut sig_rx) = mpsc::channel::<String>(direct::OUT_QUEUE);
        let params = Params {
            role,
            session,
            secret,
            stun: Vec::new(),
        };
        let signals = Signals {
            tx: sig_tx,
            rx: cand_rx,
        };
        tasks.push(tokio::spawn(direct::run(params, handle.clone(), signals)).abort_handle());
        let o = out.clone();
        tasks.push(
            tokio::spawn(async move {
                while let Some(text) = sig_rx.recv().await {
                    if text.len() <= SIGNAL_MAX && !o.ctl(Signal::Cand { session, text }) {
                        return;
                    }
                }
            })
            .abort_handle(),
        );
    }
    let o = out;
    tasks.push(
        tokio::spawn(async move {
            direct::ended(&handle).await;
            o.ctl(Signal::Close { session });
            ended();
        })
        .abort_handle(),
    );
    Ok((
        app,
        Arc::new(SpliceIn {
            segs: inbox,
            credit,
            cands: cand_tx,
            tasks: Mutex::new(tasks),
        }),
    ))
}

async fn send_segs(
    session: SessionId,
    mut from: ReadHalf<DuplexStream>,
    credit: Arc<Semaphore>,
    out: Arc<dyn SigOut>,
) {
    let mut buf = vec![0u8; SEG_MAX];
    loop {
        let n = match from.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        let Ok(p) = credit.acquire_many(n as u32).await else {
            return;
        };
        p.forget();
        let mut s = Signal::Seg {
            session,
            seg: Bytes(buf[..n].to_vec()),
        };
        loop {
            match out.bulk(s) {
                Ok(()) => break,
                Err(Some(back)) => {
                    s = back;
                    tokio::time::sleep(FULL_RETRY).await;
                }
                Err(None) => return,
            }
        }
    }
}

// every segment handed on is credited back, so the other end may send that much more
async fn take_segs(
    session: SessionId,
    mut to: WriteHalf<DuplexStream>,
    mut segs: mpsc::Receiver<Vec<u8>>,
    held: Arc<AtomicUsize>,
    out: Arc<dyn SigOut>,
) {
    while let Some(d) = segs.recv().await {
        let bytes = u32::try_from(d.len()).unwrap_or(u32::MAX);
        if to.write_all(&d).await.is_err() {
            return;
        }
        held.fetch_sub(d.len(), Ordering::AcqRel);
        if !out.ctl(Signal::Credit { session, bytes }) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sender_past_its_window_is_cut_off_and_never_grows_the_queue() {
        let (inbox, mut rx, held) = Inbox::new();
        let seg = vec![7u8; SEG_MAX];
        let fit = SPLICE_WINDOW as usize / SEG_MAX;
        for _ in 0..fit {
            assert!(inbox.put(seg.clone()));
        }
        assert!(
            !inbox.put(seg.clone()),
            "a segment past the window was taken"
        );
        assert!(held.load(Ordering::Acquire) > SPLICE_WINDOW as usize);
        let mut n = 0;
        while rx.try_recv().is_ok() {
            n += 1;
        }
        assert_eq!(n, fit);
        let (inbox, _rx, _held) = Inbox::new();
        for _ in 0..SEGS_MAX {
            assert!(inbox.put(vec![1]));
        }
        assert!(
            !inbox.put(vec![1]),
            "tiny segments past the queue were taken"
        );
        assert!(inbox.put(Vec::new()), "an empty segment costs nothing");
    }
}
