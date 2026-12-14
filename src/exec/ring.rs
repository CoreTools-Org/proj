// a job's merged output, addressed by absolute byte offset; the writer never waits, the oldest frames give way
use crate::sys::lock;
use crossbeam_channel::Sender;
use std::{
    collections::VecDeque,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

pub const FRAME_MAX: usize = 32 * 1024;
pub const RING_DEFAULT: u64 = 8 << 20;
pub const RING_MAX: u64 = 64 << 20;
pub const POOL_MAX: u64 = 256 << 20;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stream {
    Out,
    Err,
    Pty,
}

impl Stream {
    pub fn code(self) -> u8 {
        match self {
            Self::Out => 0,
            Self::Err => 1,
            Self::Pty => 2,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Frame {
    pub stream: Stream,
    pub off: u64,
    pub data: Vec<u8>,
}

impl Frame {
    pub fn end(&self) -> u64 {
        self.off + self.data.len() as u64
    }
}

// the bytes every ring may hold together; a ring reserves its whole capacity up front
#[derive(Debug)]
pub struct Pool {
    cap: u64,
    used: Mutex<u64>,
}

#[derive(Debug)]
pub struct Lease {
    pool: Arc<Pool>,
    bytes: u64,
}

impl Pool {
    pub fn new(cap: u64) -> Arc<Self> {
        Arc::new(Self {
            cap,
            used: Mutex::new(0),
        })
    }

    pub fn reserve(self: &Arc<Self>, bytes: u64) -> Option<Lease> {
        let mut used = lock(&self.used);
        if used.saturating_add(bytes) > self.cap {
            return None;
        }
        *used += bytes;
        Some(Lease {
            pool: self.clone(),
            bytes,
        })
    }

    pub fn used(&self) -> u64 {
        *lock(&self.used)
    }

    pub fn cap(&self) -> u64 {
        self.cap
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut used = lock(&self.pool.used);
        *used = used.saturating_sub(self.bytes);
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Chunk {
    pub frames: Vec<Frame>,
    // where this read began: the requested offset, or the oldest held one if that was already gone
    pub start: u64,
    // the oldest offset still held, and one past the newest byte written
    pub first: u64,
    pub end: u64,
    // every byte the ring has dropped so far
    pub dropped: u64,
    // bytes between the requested offset and the start that are gone
    pub skipped: u64,
    pub closed: bool,
}

impl Chunk {
    // where the next read should start
    pub fn next(&self) -> u64 {
        self.frames.last().map_or(self.start, Frame::end)
    }

    pub fn len(&self) -> usize {
        self.frames.iter().map(|f| f.data.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }
}

#[derive(Debug, Default)]
struct State {
    frames: VecDeque<Frame>,
    first: u64,
    end: u64,
    held: u64,
    dropped: u64,
    closed: bool,
    wakers: Vec<Sender<()>>,
}

#[derive(Debug)]
pub struct Ring {
    cap: u64,
    st: Mutex<State>,
    cv: Condvar,
    _lease: Option<Lease>,
}

impl Ring {
    pub fn new(cap: u64, lease: Option<Lease>) -> Self {
        Self {
            cap: cap.clamp(FRAME_MAX as u64, RING_MAX),
            st: Mutex::new(State::default()),
            cv: Condvar::new(),
            _lease: lease,
        }
    }

    pub fn cap(&self) -> u64 {
        self.cap
    }

    pub fn push(&self, stream: Stream, mut data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let mut st = lock(&self.st);
        if st.closed {
            return;
        }
        while !data.is_empty() {
            let room = match st.frames.back() {
                Some(f) if f.stream == stream => FRAME_MAX - f.data.len(),
                _ => 0,
            };
            let n = if room > 0 {
                let n = room.min(data.len());
                if let Some(f) = st.frames.back_mut() {
                    f.data.extend_from_slice(&data[..n]);
                }
                n
            } else {
                let n = FRAME_MAX.min(data.len());
                let off = st.end;
                st.frames.push_back(Frame {
                    stream,
                    off,
                    data: data[..n].to_vec(),
                });
                n
            };
            st.end += n as u64;
            st.held += n as u64;
            data = &data[n..];
            self.trim(&mut st);
        }
        drop(self.wake(st));
    }

    fn trim(&self, st: &mut State) {
        while st.held > self.cap {
            let over = st.held - self.cap;
            let Some(f) = st.frames.front_mut() else {
                break;
            };
            let gone = if (f.data.len() as u64) <= over {
                let n = f.data.len() as u64;
                st.frames.pop_front();
                n
            } else {
                f.data.drain(..over as usize);
                f.off += over;
                over
            };
            st.held -= gone;
            st.dropped += gone;
        }
        st.first = st.frames.front().map_or(st.end, |f| f.off);
    }

    fn wake<'a>(
        &self,
        mut st: std::sync::MutexGuard<'a, State>,
    ) -> std::sync::MutexGuard<'a, State> {
        st.wakers.retain(|w| {
            !matches!(
                w.try_send(()),
                Err(crossbeam_channel::TrySendError::Disconnected(_))
            )
        });
        self.cv.notify_all();
        st
    }

    // the job has ended: no more output, and every waiter learns it
    pub fn close(&self) {
        let mut st = lock(&self.st);
        st.closed = true;
        drop(self.wake(st));
    }

    pub fn read_from(&self, off: u64, max: usize) -> Chunk {
        let st = lock(&self.st);
        let start = off.max(st.first);
        let skipped = st.first.saturating_sub(off);
        let mut frames = Vec::new();
        let mut left = max;
        if start < st.end && left > 0 {
            let i = st.frames.partition_point(|f| f.end() <= start);
            for f in st.frames.range(i..) {
                if left == 0 {
                    break;
                }
                let from = (start.max(f.off) - f.off) as usize;
                let n = (f.data.len() - from).min(left);
                frames.push(Frame {
                    stream: f.stream,
                    off: f.off + from as u64,
                    data: f.data[from..from + n].to_vec(),
                });
                left -= n;
            }
        }
        Chunk {
            frames,
            start,
            first: st.first,
            end: st.end,
            dropped: st.dropped,
            skipped,
            closed: st.closed,
        }
    }

    pub fn bounds(&self) -> (u64, u64, u64) {
        let st = lock(&self.st);
        (st.first, st.end, st.dropped)
    }

    pub fn closed(&self) -> bool {
        lock(&self.st).closed
    }

    // blocks until a byte at or past `off` exists, the ring closes, or the timeout passes; true if there is data
    pub fn wait_past(&self, off: u64, timeout: Duration) -> bool {
        let until = Instant::now() + timeout;
        let mut st = lock(&self.st);
        loop {
            if st.end > off {
                return true;
            }
            if st.closed {
                return false;
            }
            let now = Instant::now();
            if now >= until {
                return false;
            }
            st = self
                .cv
                .wait_timeout(st, until - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    // a bounded channel nudged after every write and at close, for waiters that cannot block a thread
    pub fn notify(&self, tx: Sender<()>) {
        let mut st = lock(&self.st);
        if st.end > 0 || st.closed {
            let _ = tx.try_send(());
        }
        st.wakers.push(tx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::bounded;
    use std::thread;

    fn bytes(c: &Chunk) -> Vec<u8> {
        c.frames
            .iter()
            .flat_map(|f| f.data.iter().copied())
            .collect()
    }

    #[test]
    fn offsets_are_absolute_and_streams_stay_apart() {
        let r = Ring::new(RING_DEFAULT, None);
        r.push(Stream::Out, b"hello ");
        r.push(Stream::Out, b"world");
        r.push(Stream::Err, b"oops");
        let c = r.read_from(0, usize::MAX);
        assert_eq!((c.first, c.end, c.dropped, c.skipped), (0, 15, 0, 0));
        assert_eq!(c.frames.len(), 2);
        assert_eq!(c.frames[0].stream, Stream::Out);
        assert_eq!(c.frames[0].data, b"hello world");
        assert_eq!((c.frames[1].stream, c.frames[1].off), (Stream::Err, 11));
        let mid = r.read_from(6, 7);
        assert_eq!(bytes(&mid), b"worldoo");
        assert_eq!(mid.frames[0].off, 6);
        assert_eq!(mid.next(), 13);
        assert!(r.read_from(15, 10).frames.is_empty());
        assert!(r.read_from(99, 10).frames.is_empty());
    }

    #[test]
    fn frames_never_exceed_the_maximum() {
        let r = Ring::new(RING_DEFAULT, None);
        r.push(Stream::Out, &vec![7u8; FRAME_MAX * 2 + 5]);
        r.push(Stream::Out, &[1u8; 3]);
        let c = r.read_from(0, usize::MAX);
        assert_eq!(c.frames.len(), 3);
        assert!(c.frames.iter().all(|f| f.data.len() <= FRAME_MAX));
        assert_eq!(c.end, (FRAME_MAX * 2 + 8) as u64);
        let offs: Vec<u64> = c.frames.iter().map(|f| f.off).collect();
        assert_eq!(offs, vec![0, FRAME_MAX as u64, FRAME_MAX as u64 * 2]);
    }

    #[test]
    fn the_oldest_bytes_are_dropped_and_counted() {
        let cap = FRAME_MAX as u64;
        let r = Ring::new(cap, None);
        let mut written = 0u64;
        for i in 0..100u8 {
            let s = if i % 3 == 0 { Stream::Err } else { Stream::Out };
            r.push(s, &[i; 1000]);
            written += 1000;
        }
        let (first, end, dropped) = r.bounds();
        assert_eq!(end, written);
        assert_eq!(dropped, written - cap);
        assert_eq!(first, dropped);
        let c = r.read_from(0, usize::MAX);
        assert_eq!(c.skipped, first);
        assert_eq!(c.frames.first().map(|f| f.off), Some(first));
        assert_eq!(bytes(&c).len() as u64, cap);
        // the last byte belongs to the last push
        assert_eq!(bytes(&c).last(), Some(&99));
    }

    #[test]
    fn capacity_is_clamped_to_the_limits() {
        assert_eq!(Ring::new(1, None).cap(), FRAME_MAX as u64);
        assert_eq!(Ring::new(u64::MAX, None).cap(), RING_MAX);
    }

    #[test]
    fn the_pool_bounds_every_ring_together_and_frees_on_drop() {
        let p = Pool::new(3 * RING_DEFAULT);
        let a = p.reserve(RING_DEFAULT).unwrap();
        let b = p.reserve(2 * RING_DEFAULT).unwrap();
        assert!(p.reserve(1).is_none());
        drop(a);
        assert_eq!(p.used(), 2 * RING_DEFAULT);
        let r = Ring::new(RING_DEFAULT, p.reserve(RING_DEFAULT));
        assert!(p.reserve(1).is_none());
        drop(r);
        drop(b);
        assert_eq!(p.used(), 0);
    }

    #[test]
    fn waiters_wake_on_data_and_on_close() {
        let r = Arc::new(Ring::new(RING_DEFAULT, None));
        assert!(!r.wait_past(0, Duration::from_millis(10)));
        let (tx, rx) = bounded(1);
        r.notify(tx);
        assert!(rx.try_recv().is_err());
        let w = r.clone();
        let t = thread::spawn(move || w.wait_past(0, Duration::from_secs(10)));
        r.push(Stream::Out, b"x");
        assert!(t.join().unwrap());
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok());
        let w = r.clone();
        let t = thread::spawn(move || w.wait_past(1, Duration::from_secs(10)));
        r.close();
        assert!(!t.join().unwrap());
        assert!(r.read_from(0, 10).closed);
        r.push(Stream::Out, b"late");
        assert_eq!(r.bounds().1, 1);
    }

    #[test]
    fn a_concurrent_reader_sees_every_byte_in_order_or_an_accounted_gap() {
        let r = Arc::new(Ring::new(FRAME_MAX as u64 * 4, None));
        let total: u64 = 4 << 20;
        let w = r.clone();
        let writer = thread::spawn(move || {
            let mut n = 0u64;
            while n < total {
                let block: Vec<u8> = (n..n + 4096).map(|i| (i % 251) as u8).collect();
                w.push(Stream::Out, &block);
                n += 4096;
            }
            w.close();
        });
        let mut off = 0u64;
        let mut seen = 0u64;
        let mut gaps = 0u64;
        loop {
            let c = r.read_from(off, 64 * 1024);
            gaps += c.skipped;
            for f in &c.frames {
                for (i, b) in f.data.iter().enumerate() {
                    assert_eq!(*b, ((f.off + i as u64) % 251) as u8);
                }
                seen += f.data.len() as u64;
            }
            assert_eq!(c.start, off.max(c.first));
            off = c.next();
            if c.closed && off >= c.end {
                break;
            }
            r.wait_past(off, Duration::from_millis(50));
        }
        writer.join().unwrap();
        assert_eq!(seen + gaps, total);
        assert!(r.bounds().2 >= gaps);
    }
}
