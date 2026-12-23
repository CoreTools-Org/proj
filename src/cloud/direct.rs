// direct p2p upgrade for relay sessions; the relay carrier stays up underneath, so a failed round costs nothing

use crate::cloud::{
    driver::{self, Link, PathHandle},
    path::{CarrierId, PathRole, PathStatus, SEG_MAX, check_hello, hello_segment},
};
use crate::crypto::trust::PeerKey;
use quinn::{
    ClientConfig, Connection, Endpoint, EndpointConfig, IdleTimeout, ServerConfig, TransportConfig,
    VarInt,
    crypto::rustls::{QuicClientConfig, QuicServerConfig},
};
use rustls::{
    DigitallySignedStruct, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{CryptoProvider, WebPkiSupportedAlgorithms},
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket as StdUdp},
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::UdpSocket,
    sync::{
        mpsc::{self, error::TrySendError},
        watch,
    },
    task::JoinSet,
    time::{Instant, sleep, sleep_until, timeout},
};

pub const ALPN: &[u8] = b"proj-path/1";
const SERVER_NAME: &str = "proj-path";

const STUN_MAGIC: u32 = 0x2112_A442;
const STUN_BINDING_REQUEST: u16 = 0x0001;
const STUN_BINDING_SUCCESS: u16 = 0x0101;
const STUN_ATTR_MAPPED: u16 = 0x0001;
const STUN_ATTR_XOR_MAPPED: u16 = 0x0020;
const STUN_TOTAL: Duration = Duration::from_millis(1500);
const STUN_RESEND: Duration = Duration::from_millis(500);
const STUN_SENDS: u32 = 3;
const STUN_RESOLVE: Duration = Duration::from_secs(2);

const CAND_MAX: usize = 8;
const ROUND_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_WAIT: Duration = Duration::from_secs(6);
const HELLO_WAIT: Duration = Duration::from_secs(3);
const PUNCH_HOLD: Duration = Duration::from_secs(2);
const RETRY: [Duration; 4] = [
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(30),
];
const UP_WAIT: Duration = Duration::from_secs(5);
// the host answers at most one candidate per gap; a guest sending them faster has its newest one answered next
const HOST_ROUND_GAP: Duration = Duration::from_secs(2);
const HOST_CANDIDATE_TTL: Duration = Duration::from_secs(5);
// room for a distant link to fill; the path window keeps what is actually in flight far below it
const QUIC_WINDOW: u32 = 16 << 20;
// what a connection may make us hold before its hello proved who it is
const STRANGER_WINDOW: u32 = 256 << 10;
// frames this side sends to the peer and has not yet handed to a leg
pub const OUT_QUEUE: usize = 16;

// resolves when the path session has ended and its status channel is gone
pub async fn ended(h: &PathHandle) {
    let mut w = h.watch();
    while w.changed().await.is_ok() {}
}

// of what the peer sends over a leg only candidates matter, and only the newest is kept
pub async fn pump(
    leg_tx: &mpsc::UnboundedSender<String>,
    leg_rx: &mut mpsc::Receiver<String>,
    out_rx: &mut mpsc::Receiver<String>,
    in_tx: &watch::Sender<Option<Cand>>,
) {
    let mut out_open = true;
    loop {
        tokio::select! {
            t = leg_rx.recv() => match t {
                Some(t) => {
                    if let Some(c) = parse_cand(&t) {
                        in_tx.send_replace(Some(c));
                    }
                }
                None => return,
            },
            o = out_rx.recv(), if out_open => match o {
                Some(o) => {
                    if leg_tx.send(o).is_err() {
                        return;
                    }
                }
                None => out_open = false,
            },
        }
    }
}

pub fn parse_session(s: &str) -> Option<[u8; 16]> {
    let hex: Vec<u8> = s.bytes().filter(|b| *b != b'-').collect();
    if hex.len() != 32 {
        return None;
    }
    let nib = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    };
    let mut out = [0u8; 16];
    for (i, pair) in hex.chunks(2).enumerate() {
        out[i] = (nib(pair[0])? << 4) | nib(pair[1])?;
    }
    Some(out)
}

pub fn parse_secret(s: &str) -> Option<[u8; 32]> {
    PeerKey::from_b64(s).map(|k| k.0)
}

pub fn binding_request(txid: &[u8; 12]) -> [u8; 20] {
    let mut b = [0u8; 20];
    b[0..2].copy_from_slice(&STUN_BINDING_REQUEST.to_be_bytes());
    b[4..8].copy_from_slice(&STUN_MAGIC.to_be_bytes());
    b[8..20].copy_from_slice(txid);
    b
}

fn decode_addr(body: &[u8], xor: bool, txid: &[u8; 12]) -> Option<SocketAddr> {
    if body.len() < 4 {
        return None;
    }
    let mut port = u16::from_be_bytes([body[2], body[3]]);
    if xor {
        port ^= (STUN_MAGIC >> 16) as u16;
    }
    let magic = STUN_MAGIC.to_be_bytes();
    match body[1] {
        1 if body.len() >= 8 => {
            let mut a: [u8; 4] = body[4..8].try_into().ok()?;
            if xor {
                for (x, k) in a.iter_mut().zip(magic) {
                    *x ^= k;
                }
            }
            Some(SocketAddr::new(IpAddr::from(a), port))
        }
        2 if body.len() >= 20 => {
            let mut a: [u8; 16] = body[4..20].try_into().ok()?;
            if xor {
                let key = magic.iter().chain(txid.iter());
                for (x, k) in a.iter_mut().zip(key) {
                    *x ^= k;
                }
            }
            Some(SocketAddr::new(IpAddr::from(a), port))
        }
        _ => None,
    }
}

// the mapped address of a binding success response for this transaction, or None for anything else
pub fn parse_binding_response(msg: &[u8], txid: &[u8; 12]) -> Option<SocketAddr> {
    if msg.len() < 20 || msg[0] & 0xC0 != 0 {
        return None;
    }
    if u16::from_be_bytes([msg[0], msg[1]]) != STUN_BINDING_SUCCESS {
        return None;
    }
    let len = usize::from(u16::from_be_bytes([msg[2], msg[3]]));
    if u32::from_be_bytes(msg[4..8].try_into().ok()?) != STUN_MAGIC
        || msg[8..20] != txid[..]
        || len % 4 != 0
        || msg.len() < 20 + len
    {
        return None;
    }
    let mut attrs = &msg[20..20 + len];
    let (mut xor, mut plain) = (None, None);
    while attrs.len() >= 4 {
        let t = u16::from_be_bytes([attrs[0], attrs[1]]);
        let l = usize::from(u16::from_be_bytes([attrs[2], attrs[3]]));
        let body = attrs.get(4..4 + l)?;
        match t {
            STUN_ATTR_XOR_MAPPED => xor = decode_addr(body, true, txid),
            STUN_ATTR_MAPPED => plain = decode_addr(body, false, txid),
            _ => {}
        }
        attrs = attrs.get(4 + ((l + 3) & !3)..)?;
    }
    xor.or(plain)
}

async fn resolve_stun(servers: &[String]) -> Vec<SocketAddr> {
    let mut out = Vec::new();
    for s in servers {
        if let Ok(Ok(mut it)) = timeout(STUN_RESOLVE, tokio::net::lookup_host(s.as_str())).await
            && let Some(a) = it.find(SocketAddr::is_ipv4)
            && !out.contains(&a)
        {
            out.push(a);
        }
    }
    out
}

// sends a binding request to every server from this socket and collects the reflexive addresses that come back
async fn gather_reflexive(sock: &UdpSocket, servers: &[SocketAddr]) -> Vec<SocketAddr> {
    let mut asks: Vec<(SocketAddr, [u8; 12])> = Vec::new();
    for s in servers {
        let mut id = [0u8; 12];
        if getrandom::fill(&mut id).is_ok() {
            asks.push((*s, id));
        }
    }
    let mut answered = vec![false; asks.len()];
    let mut found: Vec<SocketAddr> = Vec::new();
    let start = Instant::now();
    let end = start + STUN_TOTAL;
    let mut next_send = start;
    let mut sends = 0;
    let mut buf = [0u8; 1500];
    while !asks.is_empty() && answered.iter().any(|a| !a) {
        let now = Instant::now();
        if now >= end {
            break;
        }
        if now >= next_send && sends < STUN_SENDS {
            for (i, (s, id)) in asks.iter().enumerate() {
                if !answered[i] {
                    let _ = sock.send_to(&binding_request(id), s).await;
                }
            }
            sends += 1;
            next_send = now + STUN_RESEND;
        }
        let wake = if sends < STUN_SENDS {
            next_send.min(end)
        } else {
            end
        };
        match timeout(
            wake.saturating_duration_since(now),
            sock.recv_from(&mut buf),
        )
        .await
        {
            Ok(Ok((n, _))) => {
                for (i, (_, id)) in asks.iter().enumerate() {
                    if let Some(a) = parse_binding_response(&buf[..n], id) {
                        answered[i] = true;
                        if !found.contains(&a) {
                            found.push(a);
                        }
                        break;
                    }
                }
            }
            Ok(Err(_)) => break,
            Err(_) => {}
        }
    }
    found
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cand {
    pub addrs: Vec<SocketAddr>,
    // sha-256 of the sender's quic certificate
    pub fp: [u8; 32],
}

// dialable: not loopback, link-local, multicast or unspecified (also ipv4-mapped), and with a port
pub fn usable(a: &SocketAddr) -> bool {
    if a.port() == 0 {
        return false;
    }
    let v4_ok = |v: Ipv4Addr| {
        !(v.is_loopback()
            || v.is_unspecified()
            || v.octets()[0] == 0
            || v.is_multicast()
            || v.is_link_local()
            || v.is_broadcast())
    };
    match a.ip() {
        IpAddr::V4(v) => v4_ok(v),
        IpAddr::V6(v) => match v.to_ipv4_mapped() {
            Some(m) => v4_ok(m),
            None => {
                !(v.is_loopback()
                    || v.is_unspecified()
                    || v.is_multicast()
                    || (v.segments()[0] & 0xffc0) == 0xfe80)
            }
        },
    }
}

pub fn cand_message(c: &Cand) -> String {
    json!({
        "t": "cand",
        "addrs": c.addrs.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "fp": PeerKey(c.fp).to_b64(),
    })
    .to_string()
}

// a `cand` text frame, or None for any other frame, one over the signal size cap or one with nothing dialable
pub fn parse_cand(text: &str) -> Option<Cand> {
    if text.len() > driver::SIGNAL_MAX {
        return None;
    }
    let v: Value = serde_json::from_str(text).ok()?;
    if v.get("t")?.as_str()? != "cand" {
        return None;
    }
    let fp = PeerKey::from_b64(v.get("fp")?.as_str()?)?.0;
    let mut addrs: Vec<SocketAddr> = Vec::new();
    for a in v.get("addrs")?.as_array()? {
        let Some(a) = a.as_str().and_then(|s| s.parse::<SocketAddr>().ok()) else {
            continue;
        };
        if usable(&a) && !addrs.contains(&a) && addrs.len() < CAND_MAX {
            addrs.push(a);
        }
    }
    (!addrs.is_empty()).then_some(Cand { addrs, fp })
}

// addresses of the interfaces that route towards the stun servers; connecting a udp socket sends nothing
fn route_addrs(port: u16, targets: &[SocketAddr]) -> Vec<SocketAddr> {
    let fallback = SocketAddr::from((Ipv4Addr::new(192, 0, 2, 1), 9));
    let targets: Vec<SocketAddr> = if targets.is_empty() {
        vec![fallback]
    } else {
        targets.to_vec()
    };
    let mut out = Vec::new();
    for t in targets {
        let Ok(s) = StdUdp::bind((Ipv4Addr::UNSPECIFIED, 0)) else {
            continue;
        };
        if s.connect(t).is_err() {
            continue;
        }
        if let Ok(local) = s.local_addr() {
            let a = SocketAddr::new(local.ip(), port);
            if usable(&a) && !out.contains(&a) {
                out.push(a);
            }
        }
    }
    out
}

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn cert_fp(der: &[u8]) -> [u8; 32] {
    let d = Sha256::digest(der);
    let mut fp = [0u8; 32];
    fp.copy_from_slice(d.as_slice());
    fp
}

// accepts exactly the certificate whose sha-256 the peer announced over signalling
#[derive(Debug)]
struct Pinned {
    fp: [u8; 32],
    algs: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if cert_fp(end_entity.as_ref()) == self.fp {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(
                "certificate does not match the pinned fingerprint".into(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

fn make_cert() -> io::Result<(CertificateDer<'static>, PrivateKeyDer<'static>)> {
    // p-384: about 192-bit security, above rsa-4096; rsa keys are never used
    let key =
        rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P384_SHA384).map_err(io::Error::other)?;
    let params =
        rcgen::CertificateParams::new(vec![SERVER_NAME.to_owned()]).map_err(io::Error::other)?;
    let cert = params.self_signed(&key).map_err(io::Error::other)?;
    let der = PrivatePkcs8KeyDer::from(key.serialize_der());
    Ok((cert.der().clone(), PrivateKeyDer::Pkcs8(der)))
}

fn transport() -> Arc<TransportConfig> {
    let mut t = TransportConfig::default();
    t.keep_alive_interval(Some(Duration::from_secs(3)));
    if let Ok(idle) = IdleTimeout::try_from(Duration::from_secs(10)) {
        t.max_idle_timeout(Some(idle));
    }
    t.stream_receive_window(VarInt::from_u32(QUIC_WINDOW));
    t.receive_window(VarInt::from_u32(STRANGER_WINDOW));
    t.send_window(QUIC_WINDOW.into());
    Arc::new(t)
}

fn server_config(
    cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
) -> io::Result<ServerConfig> {
    let mut tls = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(io::Error::other)?
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .map_err(io::Error::other)?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let quic = QuicServerConfig::try_from(Arc::new(tls)).map_err(io::Error::other)?;
    let mut cfg = ServerConfig::with_crypto(Arc::new(quic));
    cfg.transport_config(transport());
    Ok(cfg)
}

fn client_config(peer_fp: [u8; 32]) -> io::Result<ClientConfig> {
    let provider = provider();
    let verifier = Arc::new(Pinned {
        fp: peer_fp,
        algs: provider.signature_verification_algorithms,
    });
    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(io::Error::other)?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let quic = QuicClientConfig::try_from(Arc::new(tls)).map_err(io::Error::other)?;
    let mut cfg = ClientConfig::new(Arc::new(quic));
    cfg.transport_config(transport());
    Ok(cfg)
}

// an endpoint that both serves and dials on this socket, with a fresh self-signed certificate
fn new_endpoint(sock: StdUdp) -> io::Result<(Endpoint, [u8; 32])> {
    let (cert, key) = make_cert()?;
    let fp = cert_fp(cert.as_ref());
    let server = server_config(cert, key)?;
    let runtime = quinn::default_runtime().ok_or_else(|| io::Error::other("no async runtime"))?;
    let ep = Endpoint::new(EndpointConfig::default(), Some(server), sock, runtime)?;
    Ok((ep, fp))
}

// binds a udp socket, learns its addresses, then hands it to a quic endpoint
async fn open_local(stun: &[String]) -> io::Result<(Endpoint, Cand)> {
    let std_sock = StdUdp::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    std_sock.set_nonblocking(true)?;
    let port = std_sock.local_addr()?.port();
    let sock = UdpSocket::from_std(std_sock)?;
    let servers = resolve_stun(stun).await;
    let mut addrs = route_addrs(port, &servers);
    for r in gather_reflexive(&sock, &servers).await {
        if usable(&r) && !addrs.contains(&r) {
            addrs.push(r);
        }
    }
    addrs.truncate(CAND_MAX);
    let (ep, fp) = new_endpoint(sock.into_std()?)?;
    Ok((ep, Cand { addrs, fp }))
}

async fn write_seg(send: &mut quinn::SendStream, seg: &[u8]) -> bool {
    let mut f = Vec::with_capacity(4 + seg.len());
    f.extend_from_slice(&(seg.len() as u32).to_be_bytes());
    f.extend_from_slice(seg);
    send.write_all(&f).await.is_ok()
}

async fn read_seg(recv: &mut quinn::RecvStream) -> Option<Vec<u8>> {
    let mut l = [0u8; 4];
    recv.read_exact(&mut l).await.ok()?;
    let n = u32::from_be_bytes(l) as usize;
    if n == 0 || n > SEG_MAX {
        return None;
    }
    let mut s = vec![0u8; n];
    recv.read_exact(&mut s).await.ok()?;
    Some(s)
}

#[derive(Clone, Copy)]
struct Secrets {
    session: [u8; 16],
    secret: [u8; 32],
}

// the guest side: connect, open the stream, prove knowledge of the path secret and check the host's proof
async fn dial_one(
    ep: Endpoint,
    cfg: ClientConfig,
    addr: SocketAddr,
    k: Secrets,
) -> Option<(Connection, Link)> {
    let connecting = ep.connect_with(cfg, addr, SERVER_NAME).ok()?;
    let conn = timeout(CONNECT_WAIT, connecting).await.ok()?.ok()?;
    let (mut send, mut recv) = conn.open_bi().await.ok()?;
    if !write_seg(
        &mut send,
        &hello_segment(&k.secret, &k.session, PathRole::Guest),
    )
    .await
    {
        return None;
    }
    let seg = timeout(HELLO_WAIT, read_seg(&mut recv)).await.ok()??;
    if !check_hello(&k.secret, &k.session, PathRole::Host, &seg) {
        conn.close(1u32.into(), b"hello");
        return None;
    }
    conn.set_receive_window(VarInt::from_u32(QUIC_WINDOW));
    Some((conn, driver::quic_link(send, recv)))
}

// the host side: wait for the guest's stream, verify its hello, answer with ours
async fn accept_one(incoming: quinn::Incoming, k: Secrets) -> Option<(Connection, Link)> {
    let conn = timeout(CONNECT_WAIT, incoming).await.ok()?.ok()?;
    let (mut send, mut recv) = timeout(HELLO_WAIT, conn.accept_bi()).await.ok()?.ok()?;
    let seg = timeout(HELLO_WAIT, read_seg(&mut recv)).await.ok()??;
    if !check_hello(&k.secret, &k.session, PathRole::Guest, &seg) {
        conn.close(1u32.into(), b"hello");
        return None;
    }
    if !write_seg(
        &mut send,
        &hello_segment(&k.secret, &k.session, PathRole::Host),
    )
    .await
    {
        return None;
    }
    conn.set_receive_window(VarInt::from_u32(QUIC_WINDOW));
    Some((conn, driver::quic_link(send, recv)))
}

pub struct Params {
    pub role: PathRole,
    pub session: [u8; 16],
    pub secret: [u8; 32],
    pub stun: Vec<String>,
}

// the stable signalling side of a session: frames to send to the peer, and the newest candidate it sent
pub struct Signals {
    pub tx: mpsc::Sender<String>,
    pub rx: watch::Receiver<Option<Cand>>,
}

// the next candidate the peer sends; None once the signalling has ended
async fn wait_cand(rx: &mut watch::Receiver<Option<Cand>>) -> Option<Cand> {
    loop {
        rx.changed().await.ok()?;
        if let Some(c) = rx.borrow_and_update().clone() {
            return Some(c);
        }
    }
}

async fn connect_any(ep: &Endpoint, peer: &Cand, k: Secrets) -> Option<(Connection, Link)> {
    let cfg = client_config(peer.fp).ok()?;
    let mut set = JoinSet::new();
    for a in &peer.addrs {
        set.spawn(dial_one(ep.clone(), cfg.clone(), *a, k));
    }
    while let Some(r) = set.join_next().await {
        if let Ok(Some(found)) = r {
            set.abort_all();
            return Some(found);
        }
    }
    None
}

async fn guest_round(
    p: &Params,
    sig: &mut Signals,
    handle: &PathHandle,
) -> Option<(Endpoint, Connection)> {
    let (ep, mine) = open_local(&p.stun).await.ok()?;
    // a candidate from an earlier round answers nothing in this one
    sig.rx.borrow_and_update();
    if sig.tx.try_send(cand_message(&mine)).is_err() {
        ep.close(0u32.into(), b"");
        return None;
    }
    let peer = timeout(ROUND_TIMEOUT, wait_cand(&mut sig.rx))
        .await
        .ok()??;
    // an inbound punch from the host is refused so it does not sit in the accept queue
    let drain = {
        let ep = ep.clone();
        tokio::spawn(async move {
            while let Some(i) = ep.accept().await {
                i.refuse();
            }
        })
    };
    let k = Secrets {
        session: p.session,
        secret: p.secret,
    };
    let got = timeout(ROUND_TIMEOUT, connect_any(&ep, &peer, k))
        .await
        .ok()
        .flatten();
    drain.abort();
    let Some((conn, link)) = got else {
        ep.close(0u32.into(), b"");
        return None;
    };
    if !handle.attach(CarrierId::Direct, link) {
        ep.close(0u32.into(), b"");
        return None;
    }
    Some((ep, conn))
}

async fn wait_up(status: &mut watch::Receiver<PathStatus>, limit: Duration) -> bool {
    timeout(limit, async {
        loop {
            if status.borrow().direct_up {
                return true;
            }
            if status.changed().await.is_err() {
                return false;
            }
        }
    })
    .await
    .unwrap_or(false)
}

async fn guest_loop(p: Params, handle: PathHandle, mut sig: Signals) {
    let mut status = handle.watch();
    let mut step = 0usize;
    let mut wait = Duration::ZERO;
    loop {
        let st = *status.borrow();
        if st.direct_up || !st.relay_up {
            if status.changed().await.is_err() {
                return;
            }
            continue;
        }
        if !wait.is_zero() {
            sleep(wait).await;
        }
        if status.has_changed().is_err() {
            return;
        }
        if status.borrow().direct_up {
            continue;
        }
        match guest_round(&p, &mut sig, &handle).await {
            Some((ep, conn)) => {
                step = 0;
                wait = RETRY[0];
                tokio::spawn(async move {
                    conn.closed().await;
                    ep.close(0u32.into(), b"");
                });
                wait_up(&mut status, UP_WAIT).await;
            }
            None => {
                wait = RETRY[step.min(RETRY.len() - 1)];
                step += 1;
            }
        }
    }
}

// tells the server which carrier the session is on, for the dashboard
async fn report(mut w: watch::Receiver<PathStatus>, tx: mpsc::Sender<String>) {
    let mut last = None;
    loop {
        let st = *w.borrow_and_update();
        let sample = st.via.map(|via| (via, st.rtt_us));
        if sample != last {
            last = sample;
            if let Some(via) = st.via {
                let name = if via == CarrierId::Direct {
                    "direct"
                } else {
                    "relay"
                };
                let msg = json!({ "t": "path", "via": name, "rtt_us": st.rtt_us.unwrap_or(0) });
                if tx.send(msg.to_string()).await.is_err() {
                    return;
                }
            }
        }
        if w.changed().await.is_err() {
            return;
        }
    }
}

async fn host_round(ep: Endpoint, guest: Cand, k: Secrets, handle: PathHandle) {
    // outgoing connects only open the nat towards the guest; they are dropped when unused
    let mut punches = JoinSet::new();
    if let Ok(cfg) = client_config(guest.fp) {
        for a in &guest.addrs {
            let (ep, cfg, a) = (ep.clone(), cfg.clone(), *a);
            punches.spawn(async move {
                if let Ok(c) = ep.connect_with(cfg, a, SERVER_NAME)
                    && let Ok(Ok(conn)) = timeout(PUNCH_HOLD, c).await
                {
                    sleep(PUNCH_HOLD).await;
                    conn.close(0u32.into(), b"punch");
                }
            });
        }
    }
    let mut tasks: JoinSet<Option<(Connection, Link)>> = JoinSet::new();
    let deadline = Instant::now() + ROUND_TIMEOUT;
    let won = loop {
        tokio::select! {
            inc = ep.accept() => match inc {
                Some(inc) => { tasks.spawn(accept_one(inc, k)); }
                None => break None,
            },
            Some(r) = tasks.join_next(), if !tasks.is_empty() => {
                if let Ok(Some(found)) = r {
                    break Some(found);
                }
            }
            () = sleep_until(deadline) => break None,
        }
    };
    punches.abort_all();
    tasks.abort_all();
    let Some((conn, link)) = won else {
        ep.close(0u32.into(), b"");
        return;
    };
    if !handle.attach(CarrierId::Direct, link) {
        ep.close(0u32.into(), b"");
        return;
    }
    conn.closed().await;
    ep.close(0u32.into(), b"");
}

async fn host_loop(p: Params, handle: PathHandle, mut sig: Signals) {
    let k = Secrets {
        session: p.session,
        secret: p.secret,
    };
    let mut round = JoinSet::new();
    let mut last: Option<Instant> = None;
    let mut warm = warm_host(&p.stun, &mut sig.rx).await;
    loop {
        if warm.is_none() && sig.rx.changed().await.is_err() {
            return;
        }
        if let Some(t) = last {
            sleep_until(t + HOST_ROUND_GAP).await;
        }
        let prepared = warm.take();
        let Some(guest) = sig.rx.borrow_and_update().clone() else {
            continue;
        };
        if handle.status().direct_up {
            continue;
        }
        round.shutdown().await;
        last = Some(Instant::now());
        let local = match prepared {
            Some(local) => local,
            None => open_local(&p.stun).await,
        };
        let Ok((ep, mine)) = local else {
            continue;
        };
        match sig.tx.try_send(cand_message(&mine)) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                ep.close(0u32.into(), b"");
                continue;
            }
            Err(TrySendError::Closed(_)) => return,
        }
        round.spawn(host_round(ep, guest, k, handle.clone()));
    }
}

async fn warm_host(
    stun: &[String],
    rx: &mut watch::Receiver<Option<Cand>>,
) -> Option<io::Result<(Endpoint, Cand)>> {
    let local = open_local(stun);
    tokio::pin!(local);
    tokio::select! {
        changed = rx.changed() => {
            changed.ok()?;
            Some(local.await)
        }
        ready = &mut local => {
            match timeout(HOST_CANDIDATE_TTL, rx.changed()).await {
                Ok(Ok(())) => Some(ready),
                Ok(Err(_)) | Err(_) => None,
            }
        }
    }
}

// runs the direct upgrade for one relay session until the session ends
pub async fn run(p: Params, handle: PathHandle, sig: Signals) {
    let h = handle.clone();
    match p.role {
        PathRole::Guest => {
            let rep = tokio::spawn(report(handle.watch(), sig.tx.clone()));
            tokio::select! {
                () = guest_loop(p, handle, sig) => {}
                () = ended(&h) => {}
            }
            rep.abort();
        }
        PathRole::Host => {
            tokio::select! {
                () = host_loop(p, handle, sig) => {}
                () = ended(&h) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TX: [u8; 12] = *b"0123456789ab";

    #[tokio::test]
    async fn the_dashboard_gets_fresh_round_trips_on_the_same_relay() {
        let (status, rx) = watch::channel(PathStatus::default());
        let (tx, mut reports) = mpsc::channel(1);
        let task = tokio::spawn(report(rx, tx));
        for rtt in [2_300_000, 40_000] {
            status.send_replace(PathStatus {
                via: Some(CarrierId::Relay),
                relay_up: true,
                rtt_us: Some(rtt),
                ..PathStatus::default()
            });
            let text = timeout(Duration::from_secs(1), reports.recv())
                .await
                .expect("missing path update")
                .unwrap();
            let msg: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(msg, json!({"t":"path", "via":"relay", "rtt_us":rtt}));
        }
        drop(status);
        task.await.unwrap();
    }

    // a binding success response carrying `attrs`, each already encoded (type, len, body, padding)
    fn response(txid: &[u8; 12], attrs: &[Vec<u8>]) -> Vec<u8> {
        let body: Vec<u8> = attrs.concat();
        let mut m = Vec::new();
        m.extend_from_slice(&STUN_BINDING_SUCCESS.to_be_bytes());
        m.extend_from_slice(&(body.len() as u16).to_be_bytes());
        m.extend_from_slice(&STUN_MAGIC.to_be_bytes());
        m.extend_from_slice(txid);
        m.extend_from_slice(&body);
        m
    }

    fn attr(t: u16, body: &[u8]) -> Vec<u8> {
        let mut a = t.to_be_bytes().to_vec();
        a.extend_from_slice(&(body.len() as u16).to_be_bytes());
        a.extend_from_slice(body);
        while !a.len().is_multiple_of(4) {
            a.push(0);
        }
        a
    }

    fn xor_v4(ip: [u8; 4], port: u16) -> Vec<u8> {
        let m = STUN_MAGIC.to_be_bytes();
        let p = (port ^ (STUN_MAGIC >> 16) as u16).to_be_bytes();
        let mut b = vec![0, 1, p[0], p[1]];
        b.extend(ip.iter().zip(m).map(|(a, k)| a ^ k));
        attr(STUN_ATTR_XOR_MAPPED, &b)
    }

    #[test]
    fn binding_request_has_the_rfc_5389_header() {
        let r = binding_request(&TX);
        assert_eq!(&r[0..2], &[0x00, 0x01]);
        assert_eq!(&r[2..4], &[0, 0]);
        assert_eq!(&r[4..8], &[0x21, 0x12, 0xA4, 0x42]);
        assert_eq!(&r[8..20], &TX);
    }

    #[test]
    fn xor_mapped_address_decodes_like_rfc_5769() {
        // 192.0.2.1:32853 as in the rfc 5769 sample response
        let m = response(&TX, &[xor_v4([192, 0, 2, 1], 32853)]);
        assert_eq!(
            parse_binding_response(&m, &TX),
            Some("192.0.2.1:32853".parse().unwrap())
        );
    }

    #[test]
    fn attributes_before_the_mapped_address_are_skipped_with_padding() {
        let software = attr(0x8022, b"test vector");
        let m = response(&TX, &[software, xor_v4([203, 0, 113, 9], 4000)]);
        assert_eq!(
            parse_binding_response(&m, &TX),
            Some("203.0.113.9:4000".parse().unwrap())
        );
    }

    #[test]
    fn xor_mapped_wins_over_plain_mapped_and_plain_is_the_fallback() {
        let plain = attr(STUN_ATTR_MAPPED, &[0, 1, 0x0F, 0xA0, 10, 0, 0, 1]);
        let m = response(&TX, std::slice::from_ref(&plain));
        assert_eq!(
            parse_binding_response(&m, &TX),
            Some("10.0.0.1:4000".parse().unwrap())
        );
        let m = response(&TX, &[plain, xor_v4([198, 51, 100, 2], 5000)]);
        assert_eq!(
            parse_binding_response(&m, &TX),
            Some("198.51.100.2:5000".parse().unwrap())
        );
    }

    #[test]
    fn xor_mapped_ipv6_uses_the_transaction_id() {
        let ip: std::net::Ipv6Addr = "2001:db8::1234".parse().unwrap();
        let key: Vec<u8> = STUN_MAGIC
            .to_be_bytes()
            .iter()
            .chain(TX.iter())
            .copied()
            .collect();
        let port = (6000u16 ^ (STUN_MAGIC >> 16) as u16).to_be_bytes();
        let mut b = vec![0, 2, port[0], port[1]];
        b.extend(ip.octets().iter().zip(key).map(|(a, k)| a ^ k));
        let m = response(&TX, &[attr(STUN_ATTR_XOR_MAPPED, &b)]);
        assert_eq!(
            parse_binding_response(&m, &TX),
            Some(SocketAddr::new(IpAddr::V6(ip), 6000))
        );
    }

    #[test]
    fn responses_for_other_transactions_or_malformed_are_rejected() {
        let good = response(&TX, &[xor_v4([192, 0, 2, 1], 1)]);
        assert!(parse_binding_response(&good, b"zzzzzzzzzzzz").is_none());
        assert!(parse_binding_response(&good[..19], &TX).is_none());
        assert!(parse_binding_response(&good[..good.len() - 4], &TX).is_none());
        let mut bad_magic = good.clone();
        bad_magic[4] ^= 1;
        assert!(parse_binding_response(&bad_magic, &TX).is_none());
        let mut error = good.clone();
        error[0..2].copy_from_slice(&0x0111u16.to_be_bytes());
        assert!(parse_binding_response(&error, &TX).is_none());
        let mut overrun = response(&TX, &[attr(STUN_ATTR_MAPPED, &[0, 1, 0, 0, 1, 1, 1, 1])]);
        overrun[23] = 200;
        assert!(parse_binding_response(&overrun, &TX).is_none());
        assert!(parse_binding_response(&response(&TX, &[]), &TX).is_none());
    }

    #[test]
    fn candidates_round_trip_and_drop_undialable_addresses() {
        let c = Cand {
            addrs: vec![
                "192.168.1.5:5000".parse().unwrap(),
                "203.0.113.7:6000".parse().unwrap(),
            ],
            fp: [7; 32],
        };
        assert_eq!(parse_cand(&cand_message(&c)), Some(c.clone()));

        let fp = PeerKey([9; 32]).to_b64();
        let text = json!({
            "t": "cand",
            "addrs": ["127.0.0.1:1000", "0.0.0.0:2000", "169.254.1.1:3000", "[fe80::1]:4000", "10.0.0.2:0",
                      "224.0.0.1:5000", "not an addr", "10.0.0.3:7000", "10.0.0.3:7000"],
            "fp": fp,
        })
        .to_string();
        let got = parse_cand(&text).unwrap();
        assert_eq!(
            got.addrs,
            vec!["10.0.0.3:7000".parse::<SocketAddr>().unwrap()]
        );
        assert_eq!(got.fp, [9; 32]);
    }

    #[test]
    fn candidate_frames_are_validated() {
        let fp = PeerKey([1; 32]).to_b64();
        assert!(parse_cand(r#"{"t":"path","via":"direct"}"#).is_none());
        assert!(parse_cand("not json").is_none());
        assert!(parse_cand(&json!({"t":"cand","addrs":[],"fp":fp}).to_string()).is_none());
        assert!(
            parse_cand(&json!({"t":"cand","addrs":["10.0.0.1:1"],"fp":"short"}).to_string())
                .is_none()
        );
        assert!(parse_cand(&json!({"t":"cand","fp":fp}).to_string()).is_none());
        let many: Vec<String> = (1..=20).map(|i| format!("10.0.0.{i}:9000")).collect();
        let c = parse_cand(&json!({"t":"cand","addrs":many,"fp":fp}).to_string()).unwrap();
        assert_eq!(c.addrs.len(), CAND_MAX);
    }

    #[test]
    fn session_ids_and_secrets_parse() {
        let s = parse_session("0194f1a2-b3c4-7d5e-8f60-0123456789ab").unwrap();
        assert_eq!(s[0], 0x01);
        assert_eq!(s[15], 0xab);
        assert_eq!(parse_session("0194F1A2B3C47D5E8F600123456789AB"), Some(s));
        assert!(parse_session("short").is_none());
        assert!(parse_session("0194f1a2-b3c4-7d5e-8f60-0123456789zz").is_none());
        let key = PeerKey([5; 32]);
        assert_eq!(parse_secret(&key.to_b64()), Some([5; 32]));
        assert!(parse_secret("AAAA").is_none());
    }

    fn cand_at(port: u16) -> Cand {
        Cand {
            addrs: vec![SocketAddr::from(([203, 0, 113, 7], port))],
            fp: [3; 32],
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pump_moves_frames_both_ways_and_ends_with_the_leg() {
        let (leg_tx, mut leg_sent) = mpsc::unbounded_channel::<String>();
        let (leg_feed, mut leg_rx) = mpsc::channel::<String>(8);
        let (out_tx, mut out_rx) = mpsc::channel::<String>(OUT_QUEUE);
        let (in_tx, mut in_rx) = watch::channel(None);
        let task = tokio::spawn(async move {
            pump(&leg_tx, &mut leg_rx, &mut out_rx, &in_tx).await;
        });
        out_tx.send("to peer".into()).await.unwrap();
        assert_eq!(leg_sent.recv().await.unwrap(), "to peer");
        leg_feed.send("not a candidate".into()).await.unwrap();
        leg_feed.send(cand_message(&cand_at(1000))).await.unwrap();
        assert_eq!(wait_cand(&mut in_rx).await, Some(cand_at(1000)));
        drop(leg_feed);
        timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_candidate_flood_keeps_only_the_newest_and_drops_oversized_frames() {
        let (leg_tx, _leg_sent) = mpsc::unbounded_channel::<String>();
        let (leg_feed, mut leg_rx) = mpsc::channel::<String>(8);
        let (_out_tx, mut out_rx) = mpsc::channel::<String>(OUT_QUEUE);
        let (in_tx, mut in_rx) = watch::channel(None);
        let task = tokio::spawn(async move {
            pump(&leg_tx, &mut leg_rx, &mut out_rx, &in_tx).await;
        });
        for port in 1..=500 {
            leg_feed.send(cand_message(&cand_at(port))).await.unwrap();
        }
        let mut big = cand_at(9)
            .addrs
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        big.resize(1000, "203.0.113.9:9".to_owned());
        let huge =
            json!({ "t": "cand", "addrs": big, "fp": PeerKey([3; 32]).to_b64() }).to_string();
        assert!(huge.len() > driver::SIGNAL_MAX && parse_cand(&huge).is_none());
        leg_feed.send(huge).await.unwrap();
        drop(leg_feed);
        timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(in_rx.borrow_and_update().clone(), Some(cand_at(500)));
        assert!(!in_rx.has_changed().unwrap_or(false));
    }

    #[test]
    fn candidates_never_name_this_machine_or_a_broadcast_target() {
        for bad in [
            "127.0.0.1:9",
            "0.0.0.0:9",
            "0.1.2.3:9",
            "169.254.1.1:9",
            "224.0.0.1:9",
            "255.255.255.255:9",
            "[::1]:9",
            "[::]:9",
            "[fe80::1]:9",
            "[ff02::1]:9",
            "[::ffff:127.0.0.1]:9",
            "[::ffff:169.254.0.1]:9",
            "203.0.113.7:0",
        ] {
            assert!(!usable(&bad.parse().unwrap()), "{bad}");
        }
        assert!(usable(&"203.0.113.7:9".parse().unwrap()));
        assert!(usable(&"[2001:db8::1]:9".parse().unwrap()));
        let many: Vec<String> = (1..=40).map(|p| format!("203.0.113.7:{p}")).collect();
        let text =
            json!({ "t": "cand", "addrs": many, "fp": PeerKey([3; 32]).to_b64() }).to_string();
        assert_eq!(parse_cand(&text).unwrap().addrs.len(), CAND_MAX);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_host_answers_a_burst_of_candidates_with_one_round_per_gap() {
        let (handle, _carriers) = driver::channel();
        let (out_tx, mut out_rx) = mpsc::channel::<String>(OUT_QUEUE);
        let (in_tx, in_rx) = watch::channel(None);
        let p = Params {
            role: PathRole::Host,
            session: [1; 16],
            secret: crate::cloud::random_bytes(),
            stun: Vec::new(),
        };
        let host = tokio::spawn(host_loop(
            p,
            handle,
            Signals {
                tx: out_tx,
                rx: in_rx,
            },
        ));
        in_tx.send_replace(Some(cand_at(1)));
        let first = timeout(Duration::from_secs(5), out_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(parse_cand(&first).is_some());
        for port in 2..=50 {
            in_tx.send_replace(Some(cand_at(port)));
            tokio::task::yield_now().await;
        }
        sleep(HOST_ROUND_GAP / 2).await;
        assert!(out_rx.try_recv().is_err(), "a second round inside the gap");
        let second = timeout(HOST_ROUND_GAP * 2, out_rx.recv()).await.unwrap();
        assert!(second.is_some());
        sleep(HOST_ROUND_GAP + HOST_ROUND_GAP / 2).await;
        assert!(out_rx.try_recv().is_err(), "rounds without new candidates");
        host.abort();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_host_starts_stun_before_a_guest_candidate_arrives() {
        let stun = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = stun.local_addr().unwrap().to_string();
        let (_tx, mut rx) = watch::channel(None);
        let mut request = [0; 20];
        let first = async {
            let (n, _) = stun.recv_from(&mut request).await.unwrap();
            assert_eq!(n, request.len());
            assert_eq!(request[..2], STUN_BINDING_REQUEST.to_be_bytes());
        };
        let servers = [address];
        tokio::select! {
            result = timeout(Duration::from_secs(5), first) => result.unwrap(),
            _ = warm_host(&servers, &mut rx) => panic!("discovery returned before a candidate"),
        }
    }

    #[test]
    fn route_addresses_skip_loopback_and_carry_the_port() {
        for a in route_addrs(4242, &[]) {
            assert_eq!(a.port(), 4242);
            assert!(usable(&a));
        }
    }

    #[test]
    fn the_verifier_accepts_only_the_pinned_certificate() {
        let (cert, _) = make_cert().unwrap();
        let (other, _) = make_cert().unwrap();
        let algs = provider().signature_verification_algorithms;
        let name = ServerName::try_from(SERVER_NAME).unwrap();
        let pinned = Pinned {
            fp: cert_fp(cert.as_ref()),
            algs,
        };
        assert!(
            pinned
                .verify_server_cert(&cert, &[], &name, &[], UnixTime::now())
                .is_ok()
        );
        assert!(
            pinned
                .verify_server_cert(&other, &[], &name, &[], UnixTime::now())
                .is_err()
        );
    }

    #[test]
    fn tls_configs_build_for_both_roles() {
        let (cert, key) = make_cert().unwrap();
        server_config(cert, key).unwrap();
        client_config([3; 32]).unwrap();
    }

    fn local_endpoint() -> (Endpoint, SocketAddr, [u8; 32]) {
        let sock = StdUdp::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = sock.local_addr().unwrap();
        let (ep, fp) = new_endpoint(sock).unwrap();
        (ep, addr, fp)
    }

    fn accepting(
        host: &Endpoint,
        k: Secrets,
    ) -> tokio::task::JoinHandle<Option<(Connection, Link)>> {
        let host = host.clone();
        tokio::spawn(async move {
            let inc = host.accept().await.unwrap();
            accept_one(inc, k).await
        })
    }

    // quinn's default stream window stalls an unread stream near 1.25 MB
    #[tokio::test(flavor = "current_thread")]
    async fn one_stream_takes_far_more_than_the_default_window_unread() {
        let (guest, _, _) = local_endpoint();
        let (host, host_addr, host_fp) = local_endpoint();
        let server = host.clone();
        let accepted = tokio::spawn(async move { server.accept().await.unwrap().await.unwrap() });
        let cfg = client_config(host_fp).unwrap();
        let conn = guest
            .connect_with(cfg, host_addr, SERVER_NAME)
            .unwrap()
            .await
            .unwrap();
        let peer = accepted.await.unwrap();
        let (mut send, _recv) = conn.open_bi().await.unwrap();
        let data = vec![0u8; 8 << 20];
        let stranger = timeout(Duration::from_millis(500), send.write_all(&data)).await;
        assert!(
            stranger.is_err(),
            "an unproven peer was given the full window"
        );
        peer.set_receive_window(VarInt::from_u32(QUIC_WINDOW));
        timeout(Duration::from_secs(5), send.write_all(&data))
            .await
            .expect("the stream window stalled the write")
            .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_carrier_forms_over_loopback_only_with_the_right_secret_and_certificate() {
        let (guest, _, _) = local_endpoint();
        let (host, host_addr, host_fp) = local_endpoint();
        let k = Secrets {
            session: [4; 16],
            secret: crate::cloud::random_bytes(),
        };

        let acceptor = accepting(&host, k);
        let cfg = client_config(host_fp).unwrap();
        let (_gc, mut glink) = dial_one(guest.clone(), cfg, host_addr, k)
            .await
            .expect("guest carrier");
        let (_hc, mut hlink) = acceptor.await.unwrap().expect("host carrier");
        glink.tx.send(b"ping".to_vec()).await.unwrap();
        assert_eq!(
            timeout(Duration::from_secs(5), hlink.rx.recv())
                .await
                .unwrap()
                .unwrap(),
            b"ping"
        );
        hlink.tx.send(b"pong".to_vec()).await.unwrap();
        assert_eq!(
            timeout(Duration::from_secs(5), glink.rx.recv())
                .await
                .unwrap()
                .unwrap(),
            b"pong"
        );

        let wrong = Secrets {
            session: [4; 16],
            secret: crate::cloud::random_bytes(),
        };
        let acceptor = accepting(&host, k);
        let cfg = client_config(host_fp).unwrap();
        assert!(
            dial_one(guest.clone(), cfg, host_addr, wrong)
                .await
                .is_none()
        );
        assert!(acceptor.await.unwrap().is_none());

        let acceptor = accepting(&host, k);
        let cfg = client_config([0; 32]).unwrap();
        assert!(dial_one(guest, cfg, host_addr, k).await.is_none());
        assert!(acceptor.await.unwrap().is_none());
    }
}
