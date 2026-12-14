use crate::crypto::kem::{
    self, CT_LEN, DecapKey, EK_LEN, EncapKey, IkInit, IkPrefix, IkResp, NONCE_LEN, Secret, XxFinal,
    XxInit, XxResp,
};
use crate::crypto::trust::{Identity, PeerKey, PublicKeys};
use crate::proto::{
    PROTO,
    frame::SEG_MAX,
    hs::{self, HS_MSG_MAX, HsHello, HsMode, PATTERN_PAIR, PATTERN_RESUME, PSK_PAIR, PSK_RESUME},
};
use rayon::prelude::*;
use snow::{Builder, HandshakeState, StatelessTransportState, params::NoiseParams};
use std::{
    io::{self, Read, Write},
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};

pub const REKEY_BYTES: u64 = 1 << 30;
pub const REKEY_AGE: Duration = Duration::from_secs(3600);
pub const MSG_HOST_OUTDATED: &str =
    "the host closed the handshake: it may run an older proj; run `proj update` there";
const TAG: usize = 16;
// below this a run is sealed or opened on the calling thread; waking the pool costs more than it saves
const PAR_SEGS: usize = 2;
const PAR_BYTES: usize = 128 << 10;

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Reject {
    KeyMismatch = 1,
    UnknownPeer = 2,
    RateLimited = 3,
    PairingDisabled = 4,
    Refused = 5,
    // the initiator speaks a handshake from before protocol 3
    Outdated = 6,
    Denied = 7,
}

impl Reject {
    fn from_u8(b: u8) -> Self {
        match b {
            1 => Self::KeyMismatch,
            2 => Self::UnknownPeer,
            3 => Self::RateLimited,
            4 => Self::PairingDisabled,
            6 => Self::Outdated,
            7 => Self::Denied,
            _ => Self::Refused,
        }
    }

    pub fn frame(self) -> [u8; 3] {
        [0, 0, self as u8]
    }
}

#[derive(Debug)]
pub enum HsError {
    Io(io::Error),
    Crypto,
    Malformed(&'static str),
    Rejected(Reject),
    PinMismatch,
}

impl From<io::Error> for HsError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<snow::Error> for HsError {
    fn from(_: snow::Error) -> Self {
        Self::Crypto
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CryptoError {
    TooLarge,
    Exhausted,
    Auth,
}

fn params(mode: HsMode) -> Result<NoiseParams, HsError> {
    let p = match mode {
        HsMode::Pair => PATTERN_PAIR,
        HsMode::Resume => PATTERN_RESUME,
    };
    p.parse::<NoiseParams>()
        .map_err(|_| HsError::Malformed("noise pattern"))
}

fn noise_state(
    id: &Identity,
    mode: HsMode,
    remote: Option<&[u8; 32]>,
    initiator: bool,
) -> Result<HandshakeState, HsError> {
    let prologue = hs::prologue(mode);
    let b = Builder::new(params(mode)?)
        .local_private_key(id.secret())?
        .prologue(&prologue)?;
    let b = match remote {
        Some(r) => b.remote_public_key(r)?,
        None => b,
    };
    Ok(if initiator {
        b.build_initiator()?
    } else {
        b.build_responder()?
    })
}

fn remote_static(st: &HandshakeState) -> Result<[u8; 32], HsError> {
    let r = st
        .get_remote_static()
        .ok_or(HsError::Malformed("no remote static key"))?;
    r.try_into()
        .map_err(|_| HsError::Malformed("remote static key length"))
}

fn write_noise(st: &mut HandshakeState, payload: &[u8], out: &mut Vec<u8>) -> Result<(), HsError> {
    let start = out.len();
    out.resize(start + HS_MSG_MAX, 0);
    match st.write_message(payload, &mut out[start..]) {
        Ok(n) => {
            out.truncate(start + n);
            Ok(())
        }
        Err(e) => {
            out.truncate(start);
            Err(e.into())
        }
    }
}

fn put_frame(body: &[u8], out: &mut Vec<u8>) -> Result<(), HsError> {
    if body.is_empty() || body.len() > HS_MSG_MAX {
        return Err(HsError::Malformed("handshake message too large"));
    }
    out.extend_from_slice(&(body.len() as u16).to_be_bytes());
    out.extend_from_slice(body);
    Ok(())
}

fn established(
    st: HandshakeState,
    mode: HsMode,
    remote: PublicKeys,
    nonces: ([u8; NONCE_LEN], [u8; NONCE_LEN]),
    at: (u64, u64),
) -> Result<Established, HsError> {
    if !st.is_handshake_finished() {
        return Err(HsError::Malformed("handshake incomplete"));
    }
    let hash: [u8; 32] = st
        .get_handshake_hash()
        .try_into()
        .map_err(|_| HsError::Malformed("handshake hash length"))?;
    let t = st.into_stateless_transport_mode()?;
    Ok(Established {
        transport: Arc::new(Transport(RwLock::new(t))),
        remote: remote.id(),
        remote_keys: remote,
        hash,
        mode,
        n_i: nonces.0,
        n_r: nonces.1,
        send_at: at.0,
        recv_at: at.1,
    })
}

// the dialing side: xxpsk3 without a pin, ikpsk2 plus a confirm message with one
pub struct Initiator<'a> {
    id: &'a Identity,
    st: HandshakeState,
    mode: HsMode,
    pin: Option<PublicKeys>,
    eph: Option<DecapKey>,
    ek_e: Box<[u8; EK_LEN]>,
    ct_sr: Option<(Box<[u8; CT_LEN]>, Secret)>,
    n_i: [u8; NONCE_LEN],
    n_r: [u8; NONCE_LEN],
    commit: [u8; kem::COMMIT_LEN],
    hello: Vec<u8>,
    remote: Option<PublicKeys>,
}

impl<'a> Initiator<'a> {
    pub fn new(id: &'a Identity, pin: Option<&PublicKeys>, me: &HsHello) -> Result<Self, HsError> {
        let mode = if pin.is_some() {
            HsMode::Resume
        } else {
            HsMode::Pair
        };
        let st = noise_state(id, mode, pin.map(|p| &p.x), true)?;
        let ct_sr = match pin {
            Some(p) => Some(
                EncapKey::parse(&p.kem[..])
                    .ok_or(HsError::Malformed("pinned host kem key"))?
                    .encap(),
            ),
            None => None,
        };
        let (eph, _seed) = DecapKey::generate()?;
        let n_i = kem::nonce()?;
        let hello = encode_hello(me)?;
        Ok(Self {
            id,
            st,
            mode,
            pin: pin.cloned(),
            ek_e: eph.public(),
            eph: Some(eph),
            ct_sr,
            commit: kem::commit(&n_i, &id.public.x, &id.public.kem, &hello),
            n_i,
            n_r: [0; NONCE_LEN],
            hello,
            remote: None,
        })
    }

    pub fn mode(&self) -> HsMode {
        self.mode
    }

    // message 1, framed
    pub fn first(&mut self, out: &mut Vec<u8>) -> Result<(), HsError> {
        let payload = match (self.mode, &self.ct_sr) {
            (HsMode::Pair, _) => XxInit {
                ek: &self.ek_e,
                commit: &self.commit,
            }
            .encode(),
            (HsMode::Resume, Some((ct_sr, _))) => IkInit {
                kem: &self.id.public.kem,
                ek: &self.ek_e,
                ct_sr,
                commit: &self.commit,
                hello: &self.hello,
            }
            .encode(),
            (HsMode::Resume, None) => return Err(HsError::Malformed("resume needs a pinned key")),
        };
        let mut body = Vec::with_capacity(HS_MSG_MAX);
        write_noise(&mut self.st, &payload, &mut body)?;
        put_frame(&body, out)
    }

    // message 2 from the responder; returns its hello
    pub fn second(&mut self, body: &[u8], buf: &mut [u8]) -> Result<HsHello, HsError> {
        let eph = self
            .eph
            .take()
            .ok_or(HsError::Malformed("handshake order"))?;
        match self.mode {
            HsMode::Pair => {
                let n = self.st.read_message(body, buf)?;
                let m = XxResp::decode(&buf[..n]).ok_or(HsError::Malformed("pair message 2"))?;
                let remote = PublicKeys::new(remote_static(&self.st)?, m.kem)
                    .ok_or(HsError::Malformed("host kem key"))?;
                let k_e = eph.decap(m.ct);
                drop(eph);
                let t = kem::transcript_xx(&self.ek_e, m.ct, m.kem);
                self.st.set_psk(PSK_PAIR, &kem::psk_xx(&k_e, &t)[..])?;
                self.n_r = *m.nonce;
                let hello = decode_hello(m.hello)?;
                self.remote = Some(remote);
                Ok(hello)
            }
            HsMode::Resume => {
                let (pre, noise) =
                    IkPrefix::split(body).ok_or(HsError::Malformed("resume message 2"))?;
                let pin = self
                    .pin
                    .clone()
                    .ok_or(HsError::Malformed("handshake order"))?;
                let (ct_sr, k_sr) = self
                    .ct_sr
                    .take()
                    .ok_or(HsError::Malformed("handshake order"))?;
                let k_e = eph.decap(pre.ct_e);
                drop(eph);
                let k_si = self.id.kem().decap(pre.ct_si);
                let t = kem::transcript_ik(
                    &pin.kem,
                    &self.id.public.kem,
                    &self.ek_e,
                    &ct_sr,
                    pre.ct_e,
                    pre.ct_si,
                );
                self.st
                    .set_psk(PSK_RESUME, &kem::psk_ik(&k_e, &k_sr, &k_si, &t)[..])?;
                let n = self.st.read_message(noise, buf)?;
                let m = IkResp::decode(&buf[..n]).ok_or(HsError::Malformed("resume message 2"))?;
                if remote_static(&self.st)? != pin.x {
                    return Err(HsError::PinMismatch);
                }
                self.n_r = *m.nonce;
                let hello = decode_hello(m.hello)?;
                self.remote = Some(pin);
                Ok(hello)
            }
        }
    }

    // message 3, framed, and the finished handshake
    pub fn third(mut self, out: &mut Vec<u8>) -> Result<Established, HsError> {
        let remote = self
            .remote
            .take()
            .ok_or(HsError::Malformed("handshake order"))?;
        let nonces = (self.n_i, self.n_r);
        match self.mode {
            HsMode::Pair => {
                let payload = XxFinal {
                    kem: &self.id.public.kem,
                    nonce: &self.n_i,
                    hello: &self.hello,
                }
                .encode();
                let mut body = Vec::with_capacity(HS_MSG_MAX);
                write_noise(&mut self.st, &payload, &mut body)?;
                put_frame(&body, out)?;
                established(self.st, self.mode, remote, nonces, (0, 0))
            }
            HsMode::Resume => {
                let est = established(self.st, self.mode, remote, nonces, (1, 0))?;
                let mut body = [0u8; kem::CONFIRM_LEN + TAG];
                let n = est
                    .transport
                    .read()
                    .write_message(0, &self.n_i, &mut body)?;
                put_frame(&body[..n], out)?;
                Ok(est)
            }
        }
    }
}

struct ResumeIn {
    prefix: Vec<u8>,
    hello: HsHello,
}

// the listening side; nothing it holds becomes a session before message 3 checks out
pub struct Responder<'a> {
    id: &'a Identity,
    st: HandshakeState,
    mode: HsMode,
    hello: Vec<u8>,
    ek: Option<(Box<[u8; EK_LEN]>, EncapKey)>,
    commit: [u8; kem::COMMIT_LEN],
    resume: Option<ResumeIn>,
    remote: Option<PublicKeys>,
    n_r: [u8; NONCE_LEN],
    peer_hello: Vec<u8>,
}

impl<'a> Responder<'a> {
    pub fn new(id: &'a Identity, mode: HsMode, me: &HsHello) -> Result<Self, HsError> {
        Ok(Self {
            id,
            st: noise_state(id, mode, None, false)?,
            mode,
            hello: encode_hello(me)?,
            ek: None,
            commit: [0; kem::COMMIT_LEN],
            resume: None,
            remote: None,
            n_r: kem::nonce()?,
            peer_hello: Vec::new(),
        })
    }

    pub fn mode(&self) -> HsMode {
        self.mode
    }

    // message 1; in resume mode the gate sees the claimed key as a cheap pre-check
    pub fn first(
        &mut self,
        body: &[u8],
        buf: &mut [u8],
        gate: &mut dyn Gate,
    ) -> Result<(), HsError> {
        let n = self.st.read_message(body, buf)?;
        match self.mode {
            HsMode::Pair => {
                let m = XxInit::decode(&buf[..n]).ok_or(HsError::Malformed("pair message 1"))?;
                let ek = EncapKey::parse(m.ek).ok_or(HsError::Malformed("ephemeral kem key"))?;
                self.ek = Some((Box::new(*m.ek), ek));
                self.commit = *m.commit;
                Ok(())
            }
            HsMode::Resume => {
                let m = IkInit::decode(&buf[..n]).ok_or(HsError::Malformed("resume message 1"))?;
                let remote = PublicKeys::new(remote_static(&self.st)?, m.kem)
                    .ok_or(HsError::Malformed("guest kem key"))?;
                let ek = EncapKey::parse(m.ek).ok_or(HsError::Malformed("ephemeral kem key"))?;
                let hello = decode_hello(m.hello)?;
                gate.peer(HsMode::Resume, &remote.id(), &hello)
                    .map_err(HsError::Rejected)?;
                let k_sr = self.id.kem().decap(m.ct_sr);
                let (ct_e, k_e) = ek.encap();
                let guest = EncapKey::parse(m.kem).ok_or(HsError::Malformed("guest kem key"))?;
                let (ct_si, k_si) = guest.encap();
                let t =
                    kem::transcript_ik(&self.id.public.kem, m.kem, m.ek, m.ct_sr, &ct_e, &ct_si);
                self.st
                    .set_psk(PSK_RESUME, &kem::psk_ik(&k_e, &k_sr, &k_si, &t)[..])?;
                self.commit = *m.commit;
                self.peer_hello = m.hello.to_vec();
                self.resume = Some(ResumeIn {
                    prefix: IkPrefix {
                        ct_e: &ct_e,
                        ct_si: &ct_si,
                    }
                    .encode(),
                    hello,
                });
                self.remote = Some(remote);
                Ok(())
            }
        }
    }

    // message 2, framed
    pub fn second(&mut self, out: &mut Vec<u8>) -> Result<(), HsError> {
        let mut body = Vec::with_capacity(HS_MSG_MAX);
        match self.mode {
            HsMode::Pair => {
                let (ek_e, ek) = self
                    .ek
                    .take()
                    .ok_or(HsError::Malformed("handshake order"))?;
                let (ct_e, k_e) = ek.encap();
                let t = kem::transcript_xx(&ek_e, &ct_e, &self.id.public.kem);
                self.st.set_psk(PSK_PAIR, &kem::psk_xx(&k_e, &t)[..])?;
                let payload = XxResp {
                    ct: &ct_e,
                    kem: &self.id.public.kem,
                    nonce: &self.n_r,
                    hello: &self.hello,
                }
                .encode();
                write_noise(&mut self.st, &payload, &mut body)?;
            }
            HsMode::Resume => {
                let r = self
                    .resume
                    .as_ref()
                    .ok_or(HsError::Malformed("handshake order"))?;
                body.extend_from_slice(&r.prefix);
                let payload = IkResp {
                    nonce: &self.n_r,
                    hello: &self.hello,
                }
                .encode();
                write_noise(&mut self.st, &payload, &mut body)?;
            }
        }
        put_frame(&body, out)
    }

    // message 3: the pairing initiator's keys, or the resume confirm; the commitment of message 1 must hold
    pub fn third(
        mut self,
        body: &[u8],
        buf: &mut [u8],
        gate: &mut dyn Gate,
    ) -> Result<(Established, HsHello), HsError> {
        match self.mode {
            HsMode::Pair => {
                let n = self.st.read_message(body, buf)?;
                let m = XxFinal::decode(&buf[..n]).ok_or(HsError::Malformed("pair message 3"))?;
                let x_i = remote_static(&self.st)?;
                if !kem::commit_ok(&self.commit, m.nonce, &x_i, m.kem, m.hello) {
                    return Err(HsError::Crypto);
                }
                let remote =
                    PublicKeys::new(x_i, m.kem).ok_or(HsError::Malformed("guest kem key"))?;
                let hello = decode_hello(m.hello)?;
                gate.peer(HsMode::Pair, &remote.id(), &hello)
                    .map_err(HsError::Rejected)?;
                let est = established(self.st, self.mode, remote, (*m.nonce, self.n_r), (0, 0))?;
                Ok((est, hello))
            }
            HsMode::Resume => {
                let r = self
                    .resume
                    .take()
                    .ok_or(HsError::Malformed("handshake order"))?;
                let remote = self
                    .remote
                    .take()
                    .ok_or(HsError::Malformed("handshake order"))?;
                if body.len() != kem::CONFIRM_LEN + TAG {
                    return Err(HsError::Malformed("resume confirm length"));
                }
                let x_i = remote.x;
                let mut est = established(
                    self.st,
                    self.mode,
                    remote,
                    ([0; NONCE_LEN], self.n_r),
                    (0, 1),
                )?;
                let n = est
                    .transport
                    .read()
                    .read_message(0, body, buf)
                    .map_err(|_| HsError::Crypto)?;
                let n_i =
                    *kem::decode_confirm(&buf[..n]).ok_or(HsError::Malformed("resume confirm"))?;
                if !kem::commit_ok(
                    &self.commit,
                    &n_i,
                    &x_i,
                    &est.remote_keys.kem,
                    &self.peer_hello,
                ) {
                    return Err(HsError::Crypto);
                }
                est.n_i = n_i;
                Ok((est, r.hello))
            }
        }
    }
}

pub struct Established {
    transport: Arc<Transport>,
    pub remote: PeerKey,
    pub remote_keys: PublicKeys,
    pub hash: [u8; 32],
    pub mode: HsMode,
    n_i: [u8; NONCE_LEN],
    n_r: [u8; NONCE_LEN],
    // a resume confirm used nonce 0 in the initiator's direction
    send_at: u64,
    recv_at: u64,
}

impl Established {
    pub fn sas(&self) -> [u8; 8] {
        kem::sas(&self.hash, &self.n_i, &self.n_r)
    }

    pub fn split(self) -> (Sealer, Opener) {
        let s = Sealer {
            t: self.transport.clone(),
            nonce: self.send_at,
            bytes: 0,
            since: Instant::now(),
        };
        let o = Opener {
            t: self.transport,
            nonce: self.recv_at,
            epoch: 0,
        };
        (s, o)
    }
}

struct Transport(RwLock<StatelessTransportState>);

impl Transport {
    fn read(&self) -> std::sync::RwLockReadGuard<'_, StatelessTransportState> {
        self.0.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, StatelessTransportState> {
        self.0.write().unwrap_or_else(|e| e.into_inner())
    }
}

pub struct Sealer {
    t: Arc<Transport>,
    nonce: u64,
    bytes: u64,
    since: Instant,
}

// where sealed segments are appended; every byte a seal grows it by is overwritten or cut again before it returns
pub trait SealBuf {
    fn sealed_len(&self) -> usize;
    // n more bytes at the end, for the caller to overwrite
    fn grow(&mut self, n: usize) -> &mut [u8];
    fn cut(&mut self, n: usize);
}

impl SealBuf for Vec<u8> {
    fn sealed_len(&self) -> usize {
        self.len()
    }

    fn grow(&mut self, n: usize) -> &mut [u8] {
        let s = self.len();
        self.resize(s + n, 0);
        &mut self[s..]
    }

    fn cut(&mut self, n: usize) {
        self.truncate(n);
    }
}

// an output buffer reused batch after batch: only bytes it never held are zeroed, the rest are overwritten in place
#[derive(Default)]
pub struct SealOut {
    buf: Vec<u8>,
    len: usize,
}

impl SealOut {
    pub fn with_capacity(n: usize) -> Self {
        Self {
            buf: Vec::with_capacity(n),
            len: 0,
        }
    }

    pub fn clear(&mut self) {
        self.len = 0;
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn capacity(&self) -> usize {
        self.buf.capacity()
    }
}

impl SealBuf for SealOut {
    fn sealed_len(&self) -> usize {
        self.len
    }

    fn grow(&mut self, n: usize) -> &mut [u8] {
        let (s, e) = (self.len, self.len + n);
        if self.buf.len() < e {
            self.buf.resize(e, 0);
        }
        self.len = e;
        &mut self.buf[s..e]
    }

    fn cut(&mut self, n: usize) {
        self.len = self.len.min(n);
    }
}

impl Sealer {
    // the length prefix and the write_message output cover the grown bytes; anything it did not write is cut
    pub fn seal<B: SealBuf + ?Sized>(&mut self, pt: &[u8], out: &mut B) -> Result<(), CryptoError> {
        if pt.len() > SEG_MAX {
            return Err(CryptoError::TooLarge);
        }
        if self.nonce == u64::MAX {
            return Err(CryptoError::Exhausted);
        }
        let start = out.sealed_len();
        let dst = out.grow(2 + pt.len() + TAG);
        let (len, body) = dst.split_at_mut(2);
        let n = match self.t.read().write_message(self.nonce, pt, body) {
            Ok(n) => n,
            Err(_) => {
                out.cut(start);
                return Err(CryptoError::Auth);
            }
        };
        len.copy_from_slice(&(n as u16).to_be_bytes());
        out.cut(start + 2 + n);
        self.nonce += 1;
        self.bytes += n as u64;
        Ok(())
    }

    // seals plain[a..a + n] for each span under consecutive nonces, on all cores when the run is large
    pub fn seal_many<B: SealBuf + ?Sized>(
        &mut self,
        plain: &[u8],
        spans: &[(usize, usize)],
        out: &mut B,
    ) -> Result<(), CryptoError> {
        let total: usize = spans.iter().map(|s| s.1).sum();
        if spans.len() < PAR_SEGS || total < PAR_BYTES {
            for &(a, n) in spans {
                let pt = a
                    .checked_add(n)
                    .and_then(|e| plain.get(a..e))
                    .ok_or(CryptoError::TooLarge)?;
                self.seal(pt, out)?;
            }
            return Ok(());
        }
        let mut pts = Vec::with_capacity(spans.len());
        for &(a, n) in spans {
            let pt = a
                .checked_add(n)
                .and_then(|e| plain.get(a..e))
                .filter(|p| p.len() <= SEG_MAX)
                .ok_or(CryptoError::TooLarge)?;
            pts.push(pt);
        }
        let count = spans.len() as u64;
        if self.nonce.checked_add(count).is_none() {
            return Err(CryptoError::Exhausted);
        }
        let start = out.sealed_len();
        let mut jobs = Vec::with_capacity(pts.len());
        // each job overwrites its whole slot or fails the run, so no stale byte is ever sent
        let mut rest = out.grow(total + spans.len() * (2 + TAG));
        for (i, pt) in pts.into_iter().enumerate() {
            let (dst, tail) = rest.split_at_mut(2 + pt.len() + TAG);
            rest = tail;
            jobs.push((self.nonce + i as u64, pt, dst));
        }
        let g = self.t.read();
        let st: &StatelessTransportState = &g;
        let ok = jobs.into_par_iter().all(|(nonce, pt, dst)| {
            let (len, body) = dst.split_at_mut(2);
            match st.write_message(nonce, pt, body) {
                Ok(m) if m == body.len() => {
                    len.copy_from_slice(&(m as u16).to_be_bytes());
                    true
                }
                _ => false,
            }
        });
        drop(g);
        if !ok {
            out.cut(start);
            return Err(CryptoError::Auth);
        }
        self.nonce += count;
        self.bytes += (total + spans.len() * TAG) as u64;
        Ok(())
    }

    pub fn rekey_due(&self) -> bool {
        self.bytes >= REKEY_BYTES || self.since.elapsed() >= REKEY_AGE
    }

    pub fn rekey(&mut self) {
        self.t.write().rekey_outgoing();
        self.bytes = 0;
        self.since = Instant::now();
    }
}

pub struct Opener {
    t: Arc<Transport>,
    nonce: u64,
    epoch: u64,
}

impl Opener {
    // opens a run of segments under consecutive nonces, on all cores when the run is large; returns the first nonce
    pub fn open_many(
        &mut self,
        cts: &[&[u8]],
        outs: Vec<&mut [u8]>,
        res: &mut Vec<Result<usize, CryptoError>>,
    ) -> Result<u64, CryptoError> {
        let count = cts.len() as u64;
        let base = self.nonce;
        if base.checked_add(count).is_none() || cts.len() != outs.len() {
            return Err(CryptoError::Exhausted);
        }
        let total: usize = cts.iter().map(|c| c.len()).sum();
        let g = self.t.read();
        let st: &StatelessTransportState = &g;
        res.clear();
        if cts.len() < PAR_SEGS || total < PAR_BYTES {
            res.extend(
                cts.iter()
                    .zip(outs)
                    .enumerate()
                    .map(|(i, (ct, out))| open_one(st, base + i as u64, ct, out)),
            );
        } else {
            cts.par_iter()
                .zip(outs)
                .enumerate()
                .map(|(i, (ct, out))| open_one(st, base + i as u64, ct, out))
                .collect_into_vec(res);
        }
        drop(g);
        self.nonce += count;
        Ok(base)
    }

    // a segment of a run whose earlier part rekeyed, opened again under the new key
    pub fn open_at(&self, nonce: u64, ct: &[u8], out: &mut [u8]) -> Result<usize, CryptoError> {
        open_one(&self.t.read(), nonce, ct, out)
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn open(&mut self, ct: &[u8], out: &mut [u8]) -> Result<usize, CryptoError> {
        if ct.len() < TAG || ct.len() - TAG > out.len() {
            return Err(CryptoError::TooLarge);
        }
        if self.nonce == u64::MAX {
            return Err(CryptoError::Exhausted);
        }
        let n = open_one(&self.t.read(), self.nonce, ct, out)?;
        self.nonce += 1;
        Ok(n)
    }

    pub fn rekey(&mut self) {
        self.t.write().rekey_incoming();
        self.epoch += 1;
    }
}

fn open_one(
    st: &StatelessTransportState,
    nonce: u64,
    ct: &[u8],
    out: &mut [u8],
) -> Result<usize, CryptoError> {
    if ct.len() < TAG || ct.len() - TAG > out.len() {
        return Err(CryptoError::TooLarge);
    }
    if nonce == u64::MAX {
        return Err(CryptoError::Exhausted);
    }
    st.read_message(nonce, ct, out)
        .map_err(|_| CryptoError::Auth)
}

pub trait Gate {
    fn mode(&mut self, m: HsMode) -> Result<(), Reject>;
    fn peer(&mut self, m: HsMode, key: &PeerKey, hello: &HsHello) -> Result<(), Reject>;
}

fn read_frame<S: Read>(io: &mut S, buf: &mut [u8]) -> Result<usize, HsError> {
    let mut l = [0u8; 2];
    io.read_exact(&mut l)?;
    let n = u16::from_be_bytes(l) as usize;
    if n == 0 {
        let mut c = [0u8; 1];
        io.read_exact(&mut c)?;
        return Err(HsError::Rejected(Reject::from_u8(c[0])));
    }
    if n > HS_MSG_MAX || n > buf.len() {
        return Err(HsError::Malformed("handshake message too large"));
    }
    io.read_exact(&mut buf[..n])?;
    Ok(n)
}

fn encode_hello(h: &HsHello) -> Result<Vec<u8>, HsError> {
    postcard::to_allocvec(h).map_err(|_| HsError::Malformed("hello encode"))
}

fn decode_hello(b: &[u8]) -> Result<HsHello, HsError> {
    match postcard::take_from_bytes::<HsHello>(b) {
        Ok((h, rest)) if rest.is_empty() && h.proto == PROTO => Ok(h),
        _ => Err(HsError::Malformed("bad hello")),
    }
}

pub fn initiate<S: Read + Write>(
    io: &mut S,
    id: &Identity,
    pin: Option<&PublicKeys>,
    me: &HsHello,
) -> Result<(Established, HsHello), HsError> {
    let mut hs = Initiator::new(id, pin, me)?;
    let mut out = Vec::with_capacity(HS_MSG_MAX);
    out.push(hs.mode() as u8);
    hs.first(&mut out)?;
    io.write_all(&out)?;
    io.flush()?;
    let mut buf = vec![0u8; 2 * HS_MSG_MAX];
    let (msg, payload) = buf.split_at_mut(HS_MSG_MAX);
    let n = match read_frame(io, msg) {
        // a host before protocol 3 drops a mode byte it does not know without a word
        Err(HsError::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {
            return Err(HsError::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                MSG_HOST_OUTDATED,
            )));
        }
        r => r?,
    };
    let peer = hs.second(&msg[..n], payload)?;
    out.clear();
    let est = hs.third(&mut out)?;
    io.write_all(&out)?;
    io.flush()?;
    Ok((est, peer))
}

fn refuse<S: Write>(io: &mut S, e: HsError) -> HsError {
    if let HsError::Rejected(r) = e {
        let _ = io.write_all(&r.frame());
    }
    e
}

pub fn respond<S: Read + Write>(
    io: &mut S,
    id: &Identity,
    me: &HsHello,
    gate: &mut dyn Gate,
) -> Result<(Established, HsHello), HsError> {
    let mut b = [0u8; 1];
    io.read_exact(&mut b)?;
    if HsMode::is_legacy(b[0]) {
        return Err(refuse(io, HsError::Rejected(Reject::Outdated)));
    }
    let mode = HsMode::from_u8(b[0]).ok_or(HsError::Malformed("bad handshake mode"))?;
    if let Err(r) = gate.mode(mode) {
        return Err(refuse(io, HsError::Rejected(r)));
    }
    let mut hs = Responder::new(id, mode, me)?;
    let mut out = Vec::with_capacity(HS_MSG_MAX);
    let mut buf = vec![0u8; 2 * HS_MSG_MAX];
    let (msg, payload) = buf.split_at_mut(HS_MSG_MAX);
    let n = read_frame(io, msg)?;
    match hs.first(&msg[..n], payload, gate) {
        Ok(()) => {}
        Err(HsError::Crypto) if mode == HsMode::Resume => {
            let _ = io.write_all(&Reject::KeyMismatch.frame());
            return Err(HsError::Crypto);
        }
        Err(e) => return Err(refuse(io, e)),
    }
    hs.second(&mut out)?;
    io.write_all(&out)?;
    io.flush()?;
    let n = read_frame(io, msg)?;
    hs.third(&msg[..n], payload, gate)
        .map_err(|e| refuse(io, e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{Name, hs::Role};
    use crate::sys::ipc::pair;
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        thread,
    };
    use zeroize::Zeroizing;

    struct Open;
    impl Gate for Open {
        fn mode(&mut self, _: HsMode) -> Result<(), Reject> {
            Ok(())
        }
        fn peer(&mut self, _: HsMode, _: &PeerKey, _: &HsHello) -> Result<(), Reject> {
            Ok(())
        }
    }

    struct Known(PeerKey);
    impl Gate for Known {
        fn mode(&mut self, _: HsMode) -> Result<(), Reject> {
            Ok(())
        }
        fn peer(&mut self, _: HsMode, k: &PeerKey, _: &HsHello) -> Result<(), Reject> {
            if *k == self.0 {
                Ok(())
            } else {
                Err(Reject::UnknownPeer)
            }
        }
    }

    // counts the pre-checks it let through
    struct Counted<'a>(PeerKey, &'a AtomicUsize);
    impl Gate for Counted<'_> {
        fn mode(&mut self, _: HsMode) -> Result<(), Reject> {
            Ok(())
        }
        fn peer(&mut self, _: HsMode, k: &PeerKey, _: &HsHello) -> Result<(), Reject> {
            self.1.fetch_add(1, Ordering::Relaxed);
            if *k == self.0 {
                Ok(())
            } else {
                Err(Reject::UnknownPeer)
            }
        }
    }

    fn hello(role: Role, n: &str) -> HsHello {
        HsHello {
            proto: PROTO,
            role,
            name: Name::new(n).unwrap(),
            verify: false,
        }
    }

    fn ident(n: u8) -> Identity {
        Identity::from_seeds(Zeroizing::new([n; 32]), Zeroizing::new([n; 64])).unwrap()
    }

    type Side = Result<(Established, HsHello), HsError>;

    fn run(
        pin: Option<PublicKeys>,
        host: Identity,
        guest: Identity,
        mut gate: Box<dyn Gate + Send>,
    ) -> (Side, Side) {
        let (mut a, mut b) = pair().unwrap();
        let h = thread::spawn(move || {
            let r = respond(&mut b, &host, &hello(Role::Host, "host"), &mut *gate);
            drop(b);
            r
        });
        let g = initiate(&mut a, &guest, pin.as_ref(), &hello(Role::Guest, "guest"));
        drop(a);
        (g, h.join().unwrap())
    }

    fn roundtrip(g: Established, h: Established) {
        let (mut gs, mut go) = g.split();
        let (mut hs, mut ho) = h.split();
        let mut wire = Vec::new();
        let mut pt = vec![0u8; 65_535];
        for i in 0..3u8 {
            wire.clear();
            gs.seal(&[i; 100], &mut wire).unwrap();
            let n = ho.open(&wire[2..], &mut pt).unwrap();
            assert_eq!(&pt[..n], &[i; 100]);
            wire.clear();
            hs.seal(b"back", &mut wire).unwrap();
            let n = go.open(&wire[2..], &mut pt).unwrap();
            assert_eq!(&pt[..n], b"back");
        }
        gs.rekey();
        ho.rekey();
        wire.clear();
        gs.seal(b"after rekey", &mut wire).unwrap();
        let n = ho.open(&wire[2..], &mut pt).unwrap();
        assert_eq!(&pt[..n], b"after rekey");
        wire.clear();
        gs.seal(b"x", &mut wire).unwrap();
        wire[4] ^= 1;
        assert_eq!(ho.open(&wire[2..], &mut pt), Err(CryptoError::Auth));
        assert_eq!(
            gs.seal(&vec![0u8; SEG_MAX + 1], &mut wire),
            Err(CryptoError::TooLarge)
        );
    }

    #[test]
    fn xx_round_trip_agrees_on_keys_and_sas() {
        let host = Identity::generate().unwrap();
        let guest = Identity::generate().unwrap();
        let (hk, gk) = (host.public.clone(), guest.public.clone());
        let (g, h) = run(None, host, guest, Box::new(Open));
        let (g, gh) = g.unwrap();
        let (h, hh) = h.unwrap();
        assert_eq!(g.remote, hk.id());
        assert_eq!(h.remote, gk.id());
        assert_eq!(g.remote_keys, hk);
        assert_eq!(h.remote_keys, gk);
        assert_eq!(gh.role, Role::Host);
        assert_eq!(hh.role, Role::Guest);
        assert_eq!(g.sas(), h.sas());
        assert_eq!(g.hash, h.hash);
        assert_eq!(g.mode, HsMode::Pair);
        roundtrip(g, h);
    }

    #[test]
    fn a_reused_seal_buffer_carries_only_freshly_sealed_bytes() {
        let (g, h) = run(
            None,
            Identity::generate().unwrap(),
            Identity::generate().unwrap(),
            Box::new(Open),
        );
        let (mut gs, _) = g.unwrap().0.split();
        let (_, mut ho) = h.unwrap().0.split();
        let mut out = SealOut::default();
        let mut pt = vec![0u8; 65_535];
        let mut open_all = |out: &SealOut, want: &[&[u8]]| {
            let mut wire = out.as_slice();
            for w in want {
                let n = usize::from(u16::from_be_bytes([wire[0], wire[1]]));
                assert_eq!(n, w.len() + TAG);
                let m = ho.open(&wire[2..2 + n], &mut pt).unwrap();
                assert_eq!(&pt[..m], *w);
                wire = &wire[2 + n..];
            }
            assert!(wire.is_empty());
        };
        // a large run leaves stale ciphertext behind the cleared buffer for the smaller ones after it
        let big = vec![0xAAu8; SEG_MAX];
        let plain = [big.clone(), big].concat();
        gs.seal_many(&plain, &[(0, SEG_MAX), (SEG_MAX, SEG_MAX)], &mut out)
            .unwrap();
        open_all(&out, &[&plain[..SEG_MAX], &plain[SEG_MAX..]]);
        out.clear();
        gs.seal(b"short", &mut out).unwrap();
        gs.seal(b"", &mut out).unwrap();
        open_all(&out, &[b"short", b""]);
        out.clear();
        let small: Vec<u8> = (0..3 * 70_000u32).map(|i| i as u8).collect();
        let spans = [(0, 1), (1, 60_000), (60_001, 60_000), (120_001, 60_000)];
        gs.seal_many(&small, &spans, &mut out).unwrap();
        open_all(&out, &spans.map(|(a, n)| &small[a..a + n]));
        assert_eq!(
            gs.seal(&vec![0u8; SEG_MAX + 1], &mut out),
            Err(CryptoError::TooLarge)
        );
        assert_eq!(out.as_slice().len(), 4 * (2 + TAG) + 180_001);
    }

    #[test]
    fn ik_round_trip_with_pinned_keys() {
        let host = Identity::generate().unwrap();
        let guest = Identity::generate().unwrap();
        let (hk, gk) = (host.public.clone(), guest.public.clone());
        let (g, h) = run(Some(hk.clone()), host, guest, Box::new(Known(gk.id())));
        let (g, _) = g.unwrap();
        let (h, _) = h.unwrap();
        assert_eq!(g.remote, hk.id());
        assert_eq!(h.remote, gk.id());
        assert_eq!(h.remote_keys, gk);
        assert_eq!(g.mode, HsMode::Resume);
        assert_eq!(g.sas(), h.sas());
        roundtrip(g, h);
    }

    #[test]
    fn ik_pin_mismatch_is_rejected_without_fallback() {
        let host = Identity::generate().unwrap();
        let guest = Identity::generate().unwrap();
        let wrong = Identity::generate().unwrap().public;
        let gk = guest.id();
        let (g, h) = run(Some(wrong), host, guest, Box::new(Known(gk)));
        assert!(matches!(g, Err(HsError::Rejected(Reject::KeyMismatch))));
        assert!(matches!(h, Err(HsError::Crypto)));
    }

    #[test]
    fn ik_with_a_wrong_pinned_kem_key_fails() {
        let host = Identity::generate().unwrap();
        let guest = Identity::generate().unwrap();
        let pin = PublicKeys {
            x: host.public.x,
            kem: Identity::generate().unwrap().public.kem,
        };
        let gk = guest.id();
        let (g, h) = run(Some(pin), host, guest, Box::new(Known(gk)));
        assert!(matches!(g, Err(HsError::Crypto)), "{:?}", g.err());
        assert!(h.is_err());
    }

    #[test]
    fn ik_unknown_guest_is_rejected() {
        let host = Identity::generate().unwrap();
        let guest = Identity::generate().unwrap();
        let hk = host.public.clone();
        let (g, h) = run(Some(hk), host, guest, Box::new(Known(PeerKey([9; 32]))));
        assert!(matches!(g, Err(HsError::Rejected(Reject::UnknownPeer))));
        assert!(matches!(h, Err(HsError::Rejected(Reject::UnknownPeer))));
    }

    fn body(frame: &[u8]) -> Vec<u8> {
        let n = u16::from_be_bytes([frame[0], frame[1]]) as usize;
        assert_eq!(frame.len(), n + 2);
        frame[2..].to_vec()
    }

    fn at(len: usize, off: isize) -> usize {
        if off < 0 {
            (len as isize + off) as usize
        } else {
            off as usize
        }
    }

    // drives both sides through the three messages, flipping one bit of message `msg` at `off`; true when both finish and agree
    fn drive(host: &Identity, guest: &Identity, resume: bool, flip: Option<(u8, isize)>) -> bool {
        let pin = resume.then(|| host.public.clone());
        let mut gate = Open;
        let mut buf = vec![0u8; HS_MSG_MAX];
        let mut i = Initiator::new(guest, pin.as_ref(), &hello(Role::Guest, "g")).unwrap();
        let mode = i.mode();
        let mut r = Responder::new(host, mode, &hello(Role::Host, "h")).unwrap();
        let tamper = |m: u8, b: &mut Vec<u8>| {
            if let Some((which, off)) = flip
                && which == m
            {
                let k = at(b.len(), off);
                b[k] ^= 0x10;
            }
        };
        let mut f = Vec::new();
        i.first(&mut f).unwrap();
        let mut m1 = body(&f);
        tamper(1, &mut m1);
        if r.first(&m1, &mut buf, &mut gate).is_err() {
            return false;
        }
        f.clear();
        r.second(&mut f).unwrap();
        let mut m2 = body(&f);
        tamper(2, &mut m2);
        if i.second(&m2, &mut buf).is_err() {
            return false;
        }
        f.clear();
        let Ok(ge) = i.third(&mut f) else {
            return false;
        };
        let mut m3 = body(&f);
        tamper(3, &mut m3);
        let Ok((he, _)) = r.third(&m3, &mut buf, &mut gate) else {
            return false;
        };
        let agree = ge.hash == he.hash && ge.sas() == he.sas();
        let (mut gs, _) = ge.split();
        let (_, mut ho) = he.split();
        let mut wire = Vec::new();
        gs.seal(b"ok", &mut wire).unwrap();
        let mut pt = [0u8; 16];
        agree && ho.open(&wire[2..], &mut pt).is_ok()
    }

    #[test]
    fn flipped_bits_in_every_field_of_every_message_fail() {
        let (host, guest) = (ident(1), ident(2));
        assert!(drive(&host, &guest, false, None));
        assert!(drive(&host, &guest, true, None));
        let hello_len = encode_hello(&hello(Role::Guest, "g")).unwrap().len() as isize;
        // xx: e | ek_e, C | tag
        let xx1 = [0, 31, 32, 32 + 1183, 32 + 1184, 32 + 1215, -16, -1];
        // xx: e | s, tag | ct_e, kem_R, n_R, hello_R | tag
        let s2 = 32 + 48;
        let xx2 = [0, 32, 32 + 47, s2, s2 + 1088, s2 + 2272, s2 + 2304, -17, -1];
        // xx: s, tag | kem_I, n_I, hello_I | tag
        let xx3 = [0, 47, 48, 48 + 1184, 48 + 1216, -17, -1];
        // ik: e | s, tag | kem_I, ek_e, ct_sR, C, hello_I | tag
        let p1 = 32 + 48;
        let ik1 = [
            0,
            32,
            79,
            p1,
            p1 + 1184,
            p1 + 2368,
            p1 + 3456,
            p1 + 3488,
            -17,
            -1,
        ];
        // ik: ct_e, ct_sI (cleartext) | e | n_R, hello_R | tag
        let ik2 = [0, 1087, 1088, 2175, 2176, 2176 + 32, 2176 + 64, -17, -1];
        // ik: confirm n_I | tag
        let ik3 = [0, 31, 32, -1];
        for (resume, msg, offs) in [
            (false, 1u8, &xx1[..]),
            (false, 2, &xx2[..]),
            (false, 3, &xx3[..]),
            (true, 1, &ik1[..]),
            (true, 2, &ik2[..]),
            (true, 3, &ik3[..]),
        ] {
            for &off in offs {
                assert!(
                    !drive(&host, &guest, resume, Some((msg, off))),
                    "resume={resume} msg={msg} off={off} hello={hello_len}"
                );
            }
        }
    }

    #[test]
    fn a_tampered_commitment_fails_on_message_three() {
        let (host, guest) = (ident(3), ident(4));
        for pin in [None, Some(host.public.clone())] {
            let mut buf = vec![0u8; HS_MSG_MAX];
            let mut i = Initiator::new(&guest, pin.as_ref(), &hello(Role::Guest, "g")).unwrap();
            i.commit[5] ^= 1;
            let mut r = Responder::new(&host, i.mode(), &hello(Role::Host, "h")).unwrap();
            let mut f = Vec::new();
            i.first(&mut f).unwrap();
            r.first(&body(&f), &mut buf, &mut Open).unwrap();
            f.clear();
            r.second(&mut f).unwrap();
            i.second(&body(&f), &mut buf).unwrap();
            f.clear();
            i.third(&mut f).unwrap();
            assert!(matches!(
                r.third(&body(&f), &mut buf, &mut Open),
                Err(HsError::Crypto)
            ));
        }
    }

    #[test]
    fn sas_differs_when_either_nonce_differs() {
        let (host, guest) = (ident(5), ident(6));
        let (g, h) = run(None, host, guest, Box::new(Open));
        let (g, _) = g.unwrap();
        let (mut h, _) = h.unwrap();
        assert_eq!(g.sas(), h.sas());
        h.n_i[0] ^= 1;
        assert_ne!(g.sas(), h.sas());
        h.n_i[0] ^= 1;
        h.n_r[31] ^= 1;
        assert_ne!(g.sas(), h.sas());
    }

    #[test]
    fn a_replayed_resume_message_one_never_yields_a_session() {
        let (host, guest) = (ident(7), ident(8));
        let mut buf = vec![0u8; HS_MSG_MAX];
        let mut i = Initiator::new(&guest, Some(&host.public), &hello(Role::Guest, "g")).unwrap();
        let mut r = Responder::new(&host, HsMode::Resume, &hello(Role::Host, "h")).unwrap();
        let mut f = Vec::new();
        i.first(&mut f).unwrap();
        let m1 = f.clone();
        r.first(&body(&f), &mut buf, &mut Open).unwrap();
        f.clear();
        r.second(&mut f).unwrap();
        i.second(&body(&f), &mut buf).unwrap();
        f.clear();
        let _ge = i.third(&mut f).unwrap();
        let m3 = f.clone();
        r.third(&body(&m3), &mut buf, &mut Open).unwrap();

        // a fresh responder fed the recorded message 1 and the recorded confirm
        let seen = AtomicUsize::new(0);
        let mut r = Responder::new(&host, HsMode::Resume, &hello(Role::Host, "h")).unwrap();
        r.first(&body(&m1), &mut buf, &mut Counted(guest.id(), &seen))
            .unwrap();
        f.clear();
        r.second(&mut f).unwrap();
        assert!(matches!(
            r.third(&body(&m3), &mut buf, &mut Open),
            Err(HsError::Crypto)
        ));
        assert_eq!(seen.load(Ordering::Relaxed), 1);

        // over a stream: the replay passes the pre-check, then ends without a session
        let mut wire = vec![HsMode::Resume as u8];
        wire.extend_from_slice(&m1);
        wire.extend_from_slice(&m3);
        let mut cur = Duplex {
            r: io::Cursor::new(wire),
            w: Vec::new(),
        };
        let seen = AtomicUsize::new(0);
        let r = respond(
            &mut cur,
            &host,
            &hello(Role::Host, "h"),
            &mut Counted(guest.id(), &seen),
        );
        assert!(matches!(r, Err(HsError::Crypto)), "{:?}", r.err());
        assert_eq!(seen.load(Ordering::Relaxed), 1);

        let mut wire = vec![HsMode::Resume as u8];
        wire.extend_from_slice(&m1);
        let mut cur = Duplex {
            r: io::Cursor::new(wire),
            w: Vec::new(),
        };
        let r = respond(&mut cur, &host, &hello(Role::Host, "h"), &mut Open);
        assert!(matches!(r, Err(HsError::Io(ref e)) if e.kind() == io::ErrorKind::UnexpectedEof));
    }

    #[test]
    fn the_resume_confirm_cannot_be_replayed_as_data() {
        let (host, guest) = (ident(9), ident(10));
        let mut buf = vec![0u8; HS_MSG_MAX];
        let mut i = Initiator::new(&guest, Some(&host.public), &hello(Role::Guest, "g")).unwrap();
        let mut r = Responder::new(&host, HsMode::Resume, &hello(Role::Host, "h")).unwrap();
        let mut f = Vec::new();
        i.first(&mut f).unwrap();
        r.first(&body(&f), &mut buf, &mut Open).unwrap();
        f.clear();
        r.second(&mut f).unwrap();
        i.second(&body(&f), &mut buf).unwrap();
        f.clear();
        let ge = i.third(&mut f).unwrap();
        let confirm = body(&f);
        let (he, _) = r.third(&confirm, &mut buf, &mut Open).unwrap();
        let (mut gs, _) = ge.split();
        let (_, mut ho) = he.split();
        let mut pt = [0u8; 64];
        assert_eq!(ho.open(&confirm, &mut pt), Err(CryptoError::Auth));
        let mut wire = Vec::new();
        gs.seal(b"first", &mut wire).unwrap();
        let n = ho.open(&wire[2..], &mut pt).unwrap();
        assert_eq!(&pt[..n], b"first");
    }

    #[test]
    fn legacy_modes_are_refused_as_outdated() {
        let host = ident(11);
        for m in [1u8, 2] {
            let mut cur = Duplex {
                r: io::Cursor::new(vec![m, 0, 32]),
                w: Vec::new(),
            };
            let r = respond(&mut cur, &host, &hello(Role::Host, "h"), &mut Open);
            assert!(matches!(r, Err(HsError::Rejected(Reject::Outdated))));
            assert_eq!(cur.w, [0, 0, 6]);
        }
        assert_eq!(Reject::from_u8(6), Reject::Outdated);
        assert_eq!(Reject::from_u8(7), Reject::Denied);
        assert_eq!(Reject::from_u8(99), Reject::Refused);
    }

    #[test]
    fn an_old_host_closing_after_the_mode_byte_is_named() {
        let guest = ident(12);
        for pin in [None, Some(ident(13).public)] {
            let mut cur = Duplex {
                r: io::Cursor::new(Vec::new()),
                w: Vec::new(),
            };
            let e = initiate(&mut cur, &guest, pin.as_ref(), &hello(Role::Guest, "g"))
                .err()
                .unwrap();
            assert!(
                matches!(e, HsError::Io(ref x) if x.kind() == io::ErrorKind::UnexpectedEof && x.to_string().contains("older proj")),
                "{e:?}"
            );
            assert_eq!(cur.w[0], if pin.is_some() { 4 } else { 3 });
        }
    }

    #[test]
    fn tampered_and_truncated_handshakes_fail() {
        let host = Identity::generate().unwrap();
        let guest = Identity::generate().unwrap();
        let mut payload = vec![0u8; HS_MSG_MAX];

        let mut i = Initiator::new(&guest, None, &hello(Role::Guest, "g")).unwrap();
        let mut r = Responder::new(&host, HsMode::Pair, &hello(Role::Host, "h")).unwrap();
        let mut m1 = Vec::new();
        i.first(&mut m1).unwrap();
        r.first(&m1[2..], &mut payload, &mut Open).unwrap();
        let mut m2 = Vec::new();
        r.second(&mut m2).unwrap();
        let last = m2.len() - 1;
        m2[last] ^= 0x40;
        assert!(matches!(
            i.second(&m2[2..], &mut payload),
            Err(HsError::Crypto)
        ));

        let mut i = Initiator::new(&guest, Some(&host.public), &hello(Role::Guest, "g")).unwrap();
        let mut r = Responder::new(&host, HsMode::Resume, &hello(Role::Host, "h")).unwrap();
        let mut m1 = Vec::new();
        i.first(&mut m1).unwrap();
        m1.truncate(m1.len() - 5);
        assert!(r.first(&m1[2..], &mut payload, &mut Open).is_err());

        let mut wire = vec![HsMode::Resume as u8];
        wire.extend_from_slice(&200u16.to_be_bytes());
        wire.extend_from_slice(&[1u8; 50]);
        let mut cur = Duplex {
            r: io::Cursor::new(wire),
            w: Vec::new(),
        };
        let e = respond(&mut cur, &host, &hello(Role::Host, "h"), &mut Open)
            .err()
            .unwrap();
        assert!(matches!(e, HsError::Io(ref x) if x.kind() == io::ErrorKind::UnexpectedEof));

        let mut wire = vec![HsMode::Pair as u8];
        wire.extend_from_slice(&((HS_MSG_MAX + 1) as u16).to_be_bytes());
        let mut cur = Duplex {
            r: io::Cursor::new(wire),
            w: Vec::new(),
        };
        assert!(matches!(
            respond(&mut cur, &host, &hello(Role::Host, "h"), &mut Open),
            Err(HsError::Malformed(_))
        ));

        let mut cur = Duplex {
            r: io::Cursor::new(vec![9u8]),
            w: Vec::new(),
        };
        assert!(matches!(
            respond(&mut cur, &host, &hello(Role::Host, "h"), &mut Open),
            Err(HsError::Malformed(_))
        ));
    }

    struct Duplex {
        r: io::Cursor<Vec<u8>>,
        w: Vec<u8>,
    }
    impl Read for Duplex {
        fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
            self.r.read(b)
        }
    }
    impl Write for Duplex {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.w.write(b)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
}
