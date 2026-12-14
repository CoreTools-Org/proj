use crate::crypto::kem::{self, DecapKey, EK_LEN, EncapKey, PUB_LEN, SEED_LEN, X_LEN};
use crate::proto::{Name, hs::Role};
use snow::{
    params::DHChoice,
    resolvers::{CryptoResolver, DefaultResolver},
};
use std::{
    fmt,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};
use zeroize::Zeroizing;

pub const IDENTITY_FILE: &str = "identity";
pub const PEERS_FILE: &str = "peers";
pub const IDENTITY_V2_FILE: &str = "identity.v2";
pub const PEERS_V2_FILE: &str = "peers.v2";
pub const EXPORT_PREFIX: &str = "proj-pub3:";
pub const MIGRATION_NOTICE: &str =
    "new post-quantum identity: run `proj login` again and re-pair LAN peers";
const ID_MAGIC: &[u8; 8] = b"projid3\0";
const ID_LEN: usize = ID_MAGIC.len() + X_LEN + SEED_LEN;
const ID_V2_LEN: u64 = 32;
pub(crate) const PEERS_MAX_BYTES: u64 = 1 << 20;

// a machine's key id: blake3 over its x25519 and ml-kem public keys
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct PeerKey(pub [u8; 32]);

impl PeerKey {
    pub fn fpr(&self) -> [u8; 8] {
        let mut out = [0u8; 8];
        out.copy_from_slice(&self.0[..8]);
        out
    }

    pub fn fpr_hex(&self) -> String {
        hex(&self.fpr())
    }

    pub fn to_b64(&self) -> String {
        b64_encode(&self.0)
    }

    pub fn from_b64(s: &str) -> Option<Self> {
        let v = b64_decode(s.trim(), 32)?;
        let mut k = [0u8; 32];
        k.copy_from_slice(&v);
        Some(Self(k))
    }
}

// both public halves of a machine identity; the kem key passed the fips 203 checks
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct PublicKeys {
    pub x: [u8; X_LEN],
    pub kem: Box<[u8; EK_LEN]>,
}

impl fmt::Debug for PublicKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PublicKeys")
            .field("fpr", &self.fpr_hex())
            .finish_non_exhaustive()
    }
}

impl PublicKeys {
    pub fn new(x: [u8; X_LEN], kem: &[u8]) -> Option<Self> {
        EncapKey::parse(kem)?;
        let mut k = Box::new([0u8; EK_LEN]);
        k.copy_from_slice(kem);
        Some(Self { x, kem: k })
    }

    pub fn id(&self) -> PeerKey {
        PeerKey(kem::key_id(&self.x, &self.kem))
    }

    pub fn fpr_hex(&self) -> String {
        self.id().fpr_hex()
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        [&self.x[..], &self.kem[..]].concat()
    }

    pub fn from_bytes(b: &[u8]) -> Option<Self> {
        if b.len() != PUB_LEN {
            return None;
        }
        let (x, kem) = b.split_first_chunk::<X_LEN>()?;
        Self::new(*x, kem)
    }

    pub fn to_b64(&self) -> String {
        b64_encode(&self.to_bytes())
    }

    pub fn from_b64(s: &str) -> Option<Self> {
        Self::from_bytes(&b64_decode(s.trim(), PUB_LEN)?)
    }

    pub fn export(&self) -> String {
        format!("{EXPORT_PREFIX}{}", self.to_b64())
    }

    // only the exported form; a bare 32-byte key from an older proj is refused
    pub fn from_export(s: &str) -> Option<Self> {
        Self::from_b64(s.trim().strip_prefix(EXPORT_PREFIX)?)
    }
}

pub fn hex(b: &[u8]) -> String {
    const H: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(b.len() * 2);
    for &x in b {
        s.push(H[(x >> 4) as usize] as char);
        s.push(H[(x & 15) as usize] as char);
    }
    s
}

pub struct Identity {
    x: Zeroizing<[u8; X_LEN]>,
    seed: Zeroizing<[u8; SEED_LEN]>,
    kem: DecapKey,
    pub public: PublicKeys,
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Identity")
            .field("fpr", &self.public.fpr_hex())
            .finish_non_exhaustive()
    }
}

impl Identity {
    pub fn from_seeds(
        x: Zeroizing<[u8; X_LEN]>,
        seed: Zeroizing<[u8; SEED_LEN]>,
    ) -> io::Result<Self> {
        let kem = DecapKey::from_seed(&seed);
        let public = PublicKeys {
            x: x25519_public(&x)?,
            kem: kem.public(),
        };
        Ok(Self {
            x,
            seed,
            kem,
            public,
        })
    }

    pub fn generate() -> io::Result<Self> {
        let mut x = Zeroizing::new([0u8; X_LEN]);
        let mut seed = Zeroizing::new([0u8; SEED_LEN]);
        getrandom::fill(&mut x[..])
            .and_then(|()| getrandom::fill(&mut seed[..]))
            .map_err(|_| io::Error::other("system random source failed"))?;
        Self::from_seeds(x, seed)
    }

    pub fn id(&self) -> PeerKey {
        self.public.id()
    }

    // x25519 with this identity's private key; None for a bad peer key or a low-order point
    pub fn dh(&self, peer: &[u8]) -> Option<[u8; 32]> {
        x25519(&self.x, peer).map(|k| *k)
    }

    pub(crate) fn secret(&self) -> &[u8; X_LEN] {
        &self.x
    }

    pub(crate) fn kem(&self) -> &DecapKey {
        &self.kem
    }

    fn encode(&self) -> Zeroizing<Vec<u8>> {
        let mut v = Zeroizing::new(Vec::with_capacity(ID_LEN));
        v.extend_from_slice(ID_MAGIC);
        v.extend_from_slice(&self.x[..]);
        v.extend_from_slice(&self.seed[..]);
        v
    }

    pub fn load(dir: &Path) -> io::Result<Self> {
        check_private_dir(dir)?;
        let mut f = open_private(&dir.join(IDENTITY_FILE))?;
        let bad = |m: &str| io::Error::new(io::ErrorKind::InvalidData, m.to_owned());
        let len = f.metadata()?.len();
        if len == ID_V2_LEN {
            return Err(bad(
                "identity file is from an older proj; any proj command migrates it",
            ));
        }
        if len != ID_LEN as u64 {
            return Err(bad("identity file must be exactly 104 bytes"));
        }
        let mut raw = Zeroizing::new([0u8; ID_LEN]);
        f.read_exact(&mut raw[..])?;
        Self::decode(&raw[..])
    }

    // the contents of an identity file
    pub fn decode(raw: &[u8]) -> io::Result<Self> {
        let bad = |m: &str| io::Error::new(io::ErrorKind::InvalidData, m.to_owned());
        if raw.len() != ID_LEN {
            return Err(bad("identity file must be exactly 104 bytes"));
        }
        let (magic, rest) = raw.split_at(ID_MAGIC.len());
        if magic != ID_MAGIC {
            return Err(bad("identity file has an unknown format"));
        }
        let mut x = Zeroizing::new([0u8; X_LEN]);
        let mut seed = Zeroizing::new([0u8; SEED_LEN]);
        x.copy_from_slice(&rest[..X_LEN]);
        seed.copy_from_slice(&rest[X_LEN..]);
        Self::from_seeds(x, seed)
    }

    // a v2 identity is set aside first (see migrate_v2), so this always ends with a v3 identity
    pub fn load_or_create(dir: &Path) -> io::Result<Self> {
        ensure_private_dir(dir)?;
        migrate_v2(dir)?;
        match Self::load(dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            r => return r,
        }
        let id = Self::generate()?;
        let tmp = dir.join(".identity.tmp");
        match fs::remove_file(&tmp) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let mut f = create_private(&tmp)?;
        f.write_all(&id.encode())?;
        f.sync_all()?;
        drop(f);
        // hard link refuses to clobber an identity another process created meanwhile
        let linked = fs::hard_link(&tmp, dir.join(IDENTITY_FILE));
        let _ = fs::remove_file(&tmp);
        match linked {
            Ok(()) => {
                sync_dir(dir)?;
                Ok(id)
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Self::load(dir),
            Err(e) => Err(e),
        }
    }
}

// hard cut: a 32-byte v2 identity and its peers file are kept as identity.v2 and peers.v2; true when moved
pub fn migrate_v2(dir: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(dir.join(IDENTITY_FILE)) {
        Ok(m) if m.is_file() && m.len() == ID_V2_LEN => {}
        Ok(_) => return Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    }
    check_private_dir(dir)?;
    // peers first: a crash in between leaves a v2 identity, so the next run finishes the move
    retire(dir, PEERS_FILE, PEERS_V2_FILE)?;
    retire(dir, IDENTITY_FILE, IDENTITY_V2_FILE)?;
    sync_dir(dir)?;
    Ok(true)
}

fn retire(dir: &Path, from: &str, to: &str) -> io::Result<()> {
    let (src, dst) = (dir.join(from), dir.join(to));
    match fs::hard_link(&src, &dst) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            if fs::read(&src)? != fs::read(&dst)? {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "{} already exists; move it away so the old {from} file can be kept",
                        dst.display()
                    ),
                ));
            }
        }
        Err(e) => return Err(e),
    }
    match fs::remove_file(&src) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

pub fn x25519_public(secret: &[u8; 32]) -> io::Result<[u8; 32]> {
    let mut dh = DefaultResolver
        .resolve_dh(&DHChoice::Curve25519)
        .ok_or_else(|| io::Error::other("x25519 unavailable"))?;
    dh.set(&secret[..]);
    let mut k = [0u8; 32];
    let p = dh.pubkey();
    if p.len() != 32 {
        return Err(io::Error::other("x25519 public key length"));
    }
    k.copy_from_slice(p);
    Ok(k)
}

// x25519 with any secret, such as an ephemeral one; None for a bad peer key or a low-order point
pub fn x25519(secret: &[u8; 32], peer: &[u8]) -> Option<Zeroizing<[u8; 32]>> {
    if peer.len() != 32 {
        return None;
    }
    let mut d = DefaultResolver.resolve_dh(&DHChoice::Curve25519)?;
    d.set(&secret[..]);
    let mut out = Zeroizing::new([0u8; 32]);
    d.dh(peer, &mut out[..]).ok()?;
    (out.iter().fold(0u8, |a, b| a | b) != 0).then_some(out)
}

#[derive(Clone, Debug)]
pub struct TrustEntry {
    pub key: PeerKey,
    pub public: PublicKeys,
    pub role: Role,
    pub name: Name,
    pub added_unix: u64,
}

pub struct Trust {
    dir: PathBuf,
    entries: Mutex<Vec<TrustEntry>>,
}

impl Trust {
    pub fn load(dir: &Path) -> io::Result<Self> {
        ensure_private_dir(dir)?;
        let entries = match read_private_text(&dir.join(PEERS_FILE), "peers")? {
            Some(text) => parse_peers(&text)?,
            None => Vec::new(),
        };
        Ok(Self {
            dir: dir.to_path_buf(),
            entries: Mutex::new(entries),
        })
    }

    pub fn get(&self, k: &PeerKey) -> Option<TrustEntry> {
        self.lock().iter().find(|e| e.key == *k).cloned()
    }

    pub fn entries(&self) -> Vec<TrustEntry> {
        self.lock().clone()
    }

    pub fn add(&self, e: TrustEntry) -> io::Result<()> {
        if !name_storable(e.name.as_str()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "peer name contains control characters",
            ));
        }
        if e.key != e.public.id() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "peer key id does not match its public keys",
            ));
        }
        let mut g = self.lock();
        let mut next = g.clone();
        match next.iter_mut().find(|x| x.key == e.key) {
            Some(x) => *x = e,
            None => next.push(e),
        }
        self.persist(&next)?;
        *g = next;
        Ok(())
    }

    pub fn forget(&self, selector: &str) -> io::Result<Vec<TrustEntry>> {
        let sel = selector.trim();
        if sel.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "empty selector",
            ));
        }
        let mut g = self.lock();
        let (gone, keep): (Vec<TrustEntry>, Vec<TrustEntry>) =
            g.iter().cloned().partition(|e| selects(e, sel));
        if !gone.is_empty() {
            self.persist(&keep)?;
            *g = keep;
        }
        Ok(gone)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<TrustEntry>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn persist(&self, entries: &[TrustEntry]) -> io::Result<()> {
        let mut text = String::with_capacity(entries.len() * 1_760);
        for e in entries {
            let role = match e.role {
                Role::Host => "host",
                Role::Guest => "guest",
                Role::Peer => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "a peer key is not a sync trust entry",
                    ));
                }
            };
            text.push_str(role);
            text.push(' ');
            text.push_str(&e.key.to_b64());
            text.push(' ');
            text.push_str(&e.public.to_b64());
            text.push(' ');
            text.push_str(e.name.as_str());
            text.push(' ');
            text.push_str(&e.added_unix.to_string());
            text.push('\n');
        }
        write_atomic(&self.dir, PEERS_FILE, text.as_bytes())
    }
}

// None when the file does not exist; a loose, foreign or oversized file is an error
pub(crate) fn read_private_text(p: &Path, what: &str) -> io::Result<Option<String>> {
    let f = match open_private(p) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut text = String::new();
    f.take(PEERS_MAX_BYTES + 1).read_to_string(&mut text)?;
    if text.len() as u64 > PEERS_MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{what} file too large"),
        ));
    }
    Ok(Some(text))
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn selects(e: &TrustEntry, sel: &str) -> bool {
    if e.name.as_str() == sel || e.key.to_b64() == sel {
        return true;
    }
    sel.len() >= 4
        && sel.bytes().all(|b| b.is_ascii_hexdigit())
        && e.key.fpr_hex().starts_with(&sel.to_ascii_lowercase())
}

pub(crate) fn name_storable(s: &str) -> bool {
    !s.chars().any(char::is_control) && !s.starts_with(' ') && !s.ends_with(' ')
}

// a key id with the public keys it must name
pub(crate) fn parse_keys(id: &str, public: &str) -> Option<(PeerKey, PublicKeys)> {
    let key = PeerKey::from_b64(id)?;
    let public = PublicKeys::from_b64(public)?;
    (public.id() == key).then_some((key, public))
}

pub fn parse_peers(text: &str) -> io::Result<Vec<TrustEntry>> {
    let bad =
        |what: &str| io::Error::new(io::ErrorKind::InvalidData, format!("peers file: {what}"));
    let mut out: Vec<TrustEntry> = Vec::new();
    for line in text.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut it = line.splitn(4, ' ');
        let (Some(role), Some(key), Some(public), Some(rest)) =
            (it.next(), it.next(), it.next(), it.next())
        else {
            return Err(bad("malformed line"));
        };
        let role = match role {
            "host" => Role::Host,
            "guest" => Role::Guest,
            _ => return Err(bad("unknown role")),
        };
        let (key, public) = parse_keys(key, public).ok_or_else(|| bad("bad key"))?;
        let (name, added) = rest.rsplit_once(' ').ok_or_else(|| bad("malformed line"))?;
        let name = Name::new(name).map_err(|_| bad("bad name"))?;
        let added_unix = added.parse::<u64>().map_err(|_| bad("bad timestamp"))?;
        if out.iter().any(|e| e.key == key) {
            return Err(bad("duplicate key"));
        }
        out.push(TrustEntry {
            key,
            public,
            role,
            name,
            added_unix,
        });
    }
    Ok(out)
}

pub fn check_private_dir(dir: &Path) -> io::Result<()> {
    crate::sys::private::check_dir(dir)
}

pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    crate::sys::private::ensure_dir(dir)
}

pub fn open_private(p: &Path) -> io::Result<File> {
    crate::sys::private::open(p)
}

fn create_private(p: &Path) -> io::Result<File> {
    crate::sys::private::create(p)
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    crate::sys::sync_dir(dir)
}

// unpredictable, exclusively created temp name: a planted file or symlink cannot be written through, writers never share one
fn create_temp(dir: &Path, name: &str) -> io::Result<(PathBuf, File)> {
    let mut last = None;
    for _ in 0..8 {
        let mut r = [0u8; 8];
        getrandom::fill(&mut r).map_err(|_| io::Error::other("system random source failed"))?;
        let tmp = dir.join(format!(".{name}.{:016x}.tmp", u64::from_le_bytes(r)));
        match create_private(&tmp) {
            Ok(f) => return Ok((tmp, f)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => last = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::from(io::ErrorKind::AlreadyExists)))
}

pub fn write_atomic(dir: &Path, name: &str, data: &[u8]) -> io::Result<()> {
    let (tmp, mut f) = create_temp(dir, name)?;
    let r = f.write_all(data).and_then(|()| f.sync_all());
    drop(f);
    if let Err(e) = r.and_then(|()| fs::rename(&tmp, dir.join(name))) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    sync_dir(dir)
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn b64_encode(src: &[u8]) -> String {
    let mut s = String::with_capacity(src.len().div_ceil(3) * 4);
    for c in src.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        s.push(B64[(n >> 18) as usize & 63] as char);
        s.push(B64[(n >> 12) as usize & 63] as char);
        s.push(if c.len() > 1 {
            B64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        s.push(if c.len() > 2 {
            B64[n as usize & 63] as char
        } else {
            '='
        });
    }
    s
}

fn b64_val(c: u8) -> Option<u32> {
    B64.iter().position(|&x| x == c).map(|v| v as u32)
}

// canonical padded base64 of exactly `n` bytes
fn b64_decode(s: &str, n: usize) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    if n == 0 || b.len() != n.div_ceil(3) * 4 {
        return None;
    }
    let quads = b.len() / 4;
    let mut out = Vec::with_capacity(n);
    for (i, q) in b.chunks(4).enumerate() {
        let keep = if i + 1 == quads { n - 3 * i } else { 3 };
        let mut v = 0u32;
        for (j, &c) in q.iter().enumerate() {
            let d = if j > keep {
                (c == b'=').then_some(0)?
            } else {
                b64_val(c)?
            };
            v = (v << 6) | d;
        }
        // canonical encoding: the unused low bits must be zero
        if v & (0xff_ffff >> (8 * keep)) != 0 {
            return None;
        }
        out.extend_from_slice(&[(v >> 16) as u8, (v >> 8) as u8, v as u8][..keep]);
    }
    Some(out)
}

#[cfg(test)]
pub(crate) fn test_keys(n: u8) -> PublicKeys {
    Identity::from_seeds(Zeroizing::new([n; X_LEN]), Zeroizing::new([n; SEED_LEN]))
        .unwrap()
        .public
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let mut r = [0u8; 8];
        getrandom::fill(&mut r).unwrap();
        let d = std::env::temp_dir().join(format!("proj-test-{tag}-{}", hex(&r)));
        crate::sys::private::create_new_dir(&d).unwrap();
        d
    }

    #[cfg(unix)]
    fn entry(n: u8, role: Role, name: &str, added_unix: u64) -> TrustEntry {
        let public = test_keys(n);
        TrustEntry {
            key: public.id(),
            public,
            role,
            name: Name::new(name).unwrap(),
            added_unix,
        }
    }

    #[test]
    fn b64_round_trip_and_rejects_noncanonical() {
        let k = PeerKey([0xa5; 32]);
        let s = k.to_b64();
        assert_eq!(s.len(), 44);
        assert_eq!(PeerKey::from_b64(&s), Some(k));
        let zero = PeerKey([0; 32]).to_b64();
        assert_eq!(&zero[40..], "AAA=");
        let noncanonical = format!("{}AAB=", &zero[..40]);
        assert!(PeerKey::from_b64(&noncanonical).is_none());
        assert!(PeerKey::from_b64("AAAA").is_none());
        assert!(PeerKey::from_b64(&format!("{}AA==", &zero[..40])).is_none());
        for n in [1usize, 2, 3, 4, 5, 1216] {
            let data: Vec<u8> = (0..n).map(|i| (i * 7 + 1) as u8).collect();
            let s = b64_encode(&data);
            assert_eq!(b64_decode(&s, n), Some(data.clone()), "{n}");
            assert!(b64_decode(&s, n + 1).is_none());
        }
        assert!(b64_decode("AB==", 1).is_none());
        assert!(b64_decode("AQ=A", 1).is_none());
        assert_eq!(b64_decode("AQ==", 1), Some(vec![1]));
    }

    #[test]
    fn key_id_and_fingerprint_cover_both_public_keys() {
        let p = test_keys(1);
        let id = p.id();
        assert_eq!(id.0, kem::key_id(&p.x, &p.kem));
        assert_eq!(id.fpr(), id.0[..8]);
        assert_eq!(p.fpr_hex().len(), 16);
        let mut other = p.clone();
        other.x[0] ^= 1;
        assert_ne!(other.id(), id);
        assert_ne!(test_keys(2).id(), id);
    }

    #[test]
    fn export_round_trips_and_refuses_bare_or_invalid_keys() {
        let p = test_keys(3);
        let line = p.export();
        assert!(line.starts_with("proj-pub3:"));
        assert_eq!(line.len(), "proj-pub3:".len() + PUB_LEN.div_ceil(3) * 4);
        assert_eq!(
            PublicKeys::from_export(&format!(" {line}\n")),
            Some(p.clone())
        );
        assert_eq!(PublicKeys::from_b64(&p.to_b64()), Some(p.clone()));
        assert!(PublicKeys::from_export(&p.to_b64()).is_none());
        assert!(PublicKeys::from_export(&PeerKey(p.x).to_b64()).is_none());
        assert!(PublicKeys::from_export(&format!("proj-pub3:{}", PeerKey(p.x).to_b64())).is_none());
        assert!(PublicKeys::from_export(&format!("proj-pub2:{}", p.to_b64())).is_none());
        let mut raw = p.to_bytes();
        raw[X_LEN] = 0xff;
        raw[X_LEN + 1] |= 0x0f;
        assert!(PublicKeys::from_bytes(&raw).is_none());
        assert!(PublicKeys::from_export(&format!("proj-pub3:{}", b64_encode(&raw))).is_none());
        assert!(PublicKeys::from_bytes(&p.to_bytes()[1..]).is_none());
    }

    #[test]
    fn dh_is_symmetric_and_refuses_bad_peers() {
        let a = Identity::from_seeds(Zeroizing::new([1u8; 32]), Zeroizing::new([1u8; 64])).unwrap();
        let b = Identity::from_seeds(Zeroizing::new([2u8; 32]), Zeroizing::new([2u8; 64])).unwrap();
        let ab = a.dh(&b.public.x).unwrap();
        assert_eq!(ab, b.dh(&a.public.x).unwrap());
        assert_ne!(ab, a.dh(&a.public.x).unwrap());
        assert!(a.dh(&[0u8; 32]).is_none());
        assert!(a.dh(&[9u8; 5]).is_none());
        assert!(a.dh(&[]).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn identity_persists_and_refuses_loose_permissions() {
        let d = tmpdir("id");
        let a = Identity::load_or_create(&d).unwrap();
        let b = Identity::load(&d).unwrap();
        assert_eq!(a.public, b.public);
        let p = d.join(IDENTITY_FILE);
        let raw = fs::read(&p).unwrap();
        assert_eq!(raw.len(), 104);
        assert_eq!(&raw[..8], b"projid3\0");
        assert!(crate::sys::private::is_private(&p));
        crate::sys::chmod(&p, 0o644).unwrap();
        let e = Identity::load(&d).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        crate::sys::chmod(&p, 0o600).unwrap();
        crate::sys::chmod(&d, 0o755).unwrap();
        assert_eq!(
            Identity::load(&d).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            Trust::load(&d).err().map(|e| e.kind()),
            Some(io::ErrorKind::PermissionDenied)
        );
        fs::remove_dir_all(&d).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn identity_load_rejects_wrong_lengths_and_formats() {
        let d = tmpdir("idlen");
        let good = Identity::load_or_create(&d).unwrap().encode();
        let p = d.join(IDENTITY_FILE);
        let put = |b: &[u8]| {
            fs::remove_file(&p).unwrap();
            let mut f = create_private(&p).unwrap();
            f.write_all(b).unwrap();
        };
        for bad in [&good[..103], &[good.as_slice(), &[0]].concat()[..], &[][..]] {
            put(bad);
            assert_eq!(
                Identity::load(&d).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
        let mut wrong = good.to_vec();
        wrong[6] = b'2';
        put(&wrong);
        assert_eq!(
            Identity::load(&d).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        put(&good);
        assert_eq!(
            Identity::load(&d).unwrap().public,
            Identity::load(&d).unwrap().public
        );
        fs::remove_dir_all(&d).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_v2_identity_and_its_peers_are_kept_aside_for_a_fresh_v3_identity() {
        let d = tmpdir("migrate");
        let old_id = [7u8; 32];
        let old_peers = b"guest AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA= laptop 5\n";
        let mut f = create_private(&d.join(IDENTITY_FILE)).unwrap();
        f.write_all(&old_id).unwrap();
        let mut f = create_private(&d.join(PEERS_FILE)).unwrap();
        f.write_all(old_peers).unwrap();
        drop(f);
        assert_eq!(
            Identity::load(&d).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let id = Identity::load_or_create(&d).unwrap();
        assert_eq!(fs::read(d.join(IDENTITY_V2_FILE)).unwrap(), old_id);
        assert_eq!(fs::read(d.join(PEERS_V2_FILE)).unwrap(), old_peers);
        assert!(crate::sys::private::is_private(&d.join(IDENTITY_V2_FILE)));
        assert!(!d.join(PEERS_FILE).exists());
        assert_eq!(fs::read(d.join(IDENTITY_FILE)).unwrap().len(), 104);
        assert_eq!(Identity::load(&d).unwrap().public, id.public);
        assert!(Trust::load(&d).unwrap().entries().is_empty());
        assert!(!migrate_v2(&d).unwrap());

        // a second v2 identity never overwrites a different kept one
        fs::remove_file(d.join(IDENTITY_FILE)).unwrap();
        let mut f = create_private(&d.join(IDENTITY_FILE)).unwrap();
        f.write_all(&[8u8; 32]).unwrap();
        drop(f);
        assert_eq!(
            migrate_v2(&d).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(d.join(IDENTITY_V2_FILE)).unwrap(), old_id);
        fs::remove_dir_all(&d).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn trust_file_add_forget_and_loose_refusal() {
        let d = tmpdir("trust");
        let t = Trust::load(&d).unwrap();
        let e = entry(7, Role::Guest, "dev vm", 5);
        let k = e.key;
        t.add(e).unwrap();
        let bad = entry(8, Role::Guest, "a\nhost x", 1);
        assert!(t.add(bad).is_err());
        let mut forged = entry(9, Role::Guest, "forged", 1);
        forged.key = k;
        assert_eq!(
            t.add(forged).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        let t2 = Trust::load(&d).unwrap();
        let e = t2.get(&k).unwrap();
        assert_eq!(e.name.as_str(), "dev vm");
        assert_eq!(e.added_unix, 5);
        assert_eq!(e.public, test_keys(7));
        let p = d.join(PEERS_FILE);
        assert!(crate::sys::private::is_private(&p));
        crate::sys::chmod(&p, 0o640).unwrap();
        assert_eq!(
            Trust::load(&d).err().map(|e| e.kind()),
            Some(io::ErrorKind::PermissionDenied)
        );
        crate::sys::chmod(&p, 0o600).unwrap();
        let gone = t2.forget(&k.fpr_hex()[..6]).unwrap();
        assert_eq!(gone.len(), 1);
        assert!(Trust::load(&d).unwrap().get(&k).is_none());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn peers_lines_need_a_key_id_matching_the_public_keys() {
        let (a, b) = (test_keys(1), test_keys(2));
        let line = |id: &PeerKey, p: &PublicKeys| {
            format!("host {} {} my host 9\n", id.to_b64(), p.to_b64())
        };
        let ok = parse_peers(&line(&a.id(), &a)).unwrap();
        assert_eq!(ok[0].name.as_str(), "my host");
        assert_eq!(ok[0].public, a);
        assert!(parse_peers(&line(&b.id(), &a)).is_err());
        assert!(parse_peers(&format!("host {} my host 9\n", a.id().to_b64())).is_err());
        assert!(parse_peers(&[line(&a.id(), &a), line(&a.id(), &a)].concat()).is_err());
    }

    #[test]
    fn write_atomic_never_writes_through_a_planted_temp_and_leaves_no_temp_behind() {
        let d = tmpdir("atomic");
        let victim = d.join("victim");
        fs::write(&victim, b"untouched").unwrap();
        // the old fixed temp name, planted as a symlink to another file
        crate::sys::symlink(&victim, d.join(".peers.tmp")).unwrap();
        write_atomic(&d, "peers", b"new").unwrap();
        assert_eq!(fs::read(&victim).unwrap(), b"untouched");
        assert_eq!(fs::read(d.join("peers")).unwrap(), b"new");
        assert!(crate::sys::private::is_private(&d.join("peers")));
        let temps: Vec<_> = fs::read_dir(&d)
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|n| n.starts_with(".peers.") && n != ".peers.tmp")
            .collect();
        assert!(temps.is_empty(), "{temps:?}");
        let (a, _) = create_temp(&d, "peers").unwrap();
        let (b, _) = create_temp(&d, "peers").unwrap();
        assert_ne!(a, b);
        fs::remove_dir_all(&d).unwrap();
    }
}
