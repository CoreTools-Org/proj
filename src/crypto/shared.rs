// client-side envelope for cloud shared storage: the server stores only these ciphertexts
use crate::crypto::kem::{CT_LEN, EncapKey, X_LEN};
use crate::crypto::trust::{Identity, PeerKey, PublicKeys, hex, x25519, x25519_public};
use crate::proto::Name;
use chacha20poly1305::{AeadInOut, KeyInit, XChaCha20Poly1305};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    io::{self, Read, Write},
    ops::Range,
};
use zeroize::{Zeroize, Zeroizing};

pub const VERSION: u8 = 1;
pub const OBJ_LEN: usize = 16;
pub const KEY_LEN: usize = 32;
pub const NONCE_LEN: usize = 24;
pub const TAG_LEN: usize = 16;
pub const WRAP_LEN: usize = 1 + 4 + 32 + X_LEN + CT_LEN + NONCE_LEN + KEY_LEN + TAG_LEN;
pub const FK_WRAP_LEN: usize = 1 + 4 + NONCE_LEN + KEY_LEN + TAG_LEN;
pub const META_MAX: usize = 1024;
pub const MAGIC: &[u8; 4] = b"PSH1";
pub const HEADER_LEN: usize = MAGIC.len() + 1 + PREFIX_LEN;
pub const CHUNK: usize = 1 << 20;
pub const CHUNK_CT: usize = CHUNK + TAG_LEN;
pub const MAX_PLAIN: u64 = 4 << 30;
const MAX_CHUNKS: u64 = MAX_PLAIN / CHUNK as u64;
pub const PREFIX_LEN: usize = 16;

pub const CTX_WRAP: &str = "proj 2027 shared wrap v1";
pub const CTX_META: &str = "proj shared meta v1";
pub const CTX_CONTENT: &str = "proj shared content v1";
const AAD_WRAP: &[u8] = b"proj shared wrap v1";
const AAD_FK: &[u8] = b"proj shared fk v1";
const AAD_CHUNK: &[u8] = b"proj shared chunk v1";

macro_rules! secret_key {
    ($t:ident) => {
        pub struct $t(Zeroizing<[u8; KEY_LEN]>);

        impl $t {
            pub fn generate() -> io::Result<Self> {
                random_key().map(Self)
            }

            pub fn from_bytes(k: Zeroizing<[u8; KEY_LEN]>) -> Self {
                Self(k)
            }

            pub fn expose(&self) -> &[u8; KEY_LEN] {
                &self.0
            }
        }

        impl fmt::Debug for $t {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(concat!(stringify!($t), "(..)"))
            }
        }
    };
}

secret_key!(ProjectKey);
secret_key!(FileKey);

// decrypted per-file metadata; the server never sees any of it
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Meta {
    pub name: Name,
    pub plain_size: u64,
    pub blake3_plain: [u8; 32],
    pub mode: u32,
    pub created: u64,
    pub publisher: [u8; 32],
}

// a new project key and its wraps for every recipient, the wrapper included
pub struct Rotation {
    pub epoch: u32,
    pub key: ProjectKey,
    pub wraps: Vec<(PeerKey, Vec<u8>)>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Summary {
    pub plain_len: u64,
    pub ciphertext_len: u64,
    pub ciphertext_blake3: [u8; 32],
    pub plaintext_blake3: [u8; 32],
}

fn bad(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_owned())
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, what.to_owned())
}

fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).map_err(|_| io::Error::other("system random source failed"))?;
    Ok(b)
}

fn random_key() -> io::Result<Zeroizing<[u8; KEY_LEN]>> {
    let mut k = Zeroizing::new([0u8; KEY_LEN]);
    getrandom::fill(&mut k[..]).map_err(|_| io::Error::other("system random source failed"))?;
    Ok(k)
}

pub fn new_obj_id() -> io::Result<[u8; OBJ_LEN]> {
    random()
}

pub fn obj_hex(obj: &[u8; OBJ_LEN]) -> String {
    hex(obj)
}

// exactly 32 lowercase hex digits
pub fn parse_obj_hex(s: &str) -> Option<[u8; OBJ_LEN]> {
    let b = s.as_bytes();
    if b.len() != 2 * OBJ_LEN {
        return None;
    }
    let digit = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let mut out = [0u8; OBJ_LEN];
    for (o, pair) in out.iter_mut().zip(b.as_chunks::<2>().0) {
        *o = (digit(pair[0])? << 4) | digit(pair[1])?;
    }
    Some(out)
}

fn check_project(project_id: &str) -> io::Result<()> {
    if project_id.is_empty() || project_id.len() > usize::from(u16::MAX) {
        return Err(invalid("project id must be 1 to 65535 bytes"));
    }
    Ok(())
}

fn aead(key: &[u8; KEY_LEN]) -> XChaCha20Poly1305 {
    XChaCha20Poly1305::new(key.into())
}

fn seal_with(
    c: &XChaCha20Poly1305,
    nonce: &[u8; NONCE_LEN],
    aad: &[u8],
    buf: &mut [u8],
) -> io::Result<[u8; TAG_LEN]> {
    c.encrypt_inout_detached(nonce.into(), aad, buf.into())
        .map(Into::into)
        .map_err(|_| io::Error::other("aead seal failed"))
}

// the buffer is left untouched when the tag does not verify
fn open_with(
    c: &XChaCha20Poly1305,
    nonce: &[u8; NONCE_LEN],
    aad: &[u8],
    buf: &mut [u8],
    tag: &[u8; TAG_LEN],
) -> bool {
    c.decrypt_inout_detached(nonce.into(), aad, buf.into(), tag.into())
        .is_ok()
}

fn take<'a, const N: usize>(b: &mut &'a [u8]) -> Option<&'a [u8; N]> {
    let (a, rest) = b.split_first_chunk::<N>()?;
    *b = rest;
    Some(a)
}

struct KekInput<'a> {
    dh_e: &'a [u8; 32],
    dh_s: &'a [u8; 32],
    ss: &'a [u8; 32],
    ct: &'a [u8; CT_LEN],
    ex_pub: &'a [u8; 32],
    id_w: &'a [u8; 32],
    id_r: &'a [u8; 32],
    project_id: &'a [u8],
    epoch: u32,
}

fn kek(i: &KekInput) -> Zeroizing<[u8; KEY_LEN]> {
    let len = u16::try_from(i.project_id.len()).unwrap_or(u16::MAX);
    let mut h = blake3::Hasher::new_derive_key(CTX_WRAP);
    h.update(i.dh_e)
        .update(i.dh_s)
        .update(i.ss)
        .update(blake3::hash(i.ct).as_bytes())
        .update(i.ex_pub)
        .update(i.id_w)
        .update(i.id_r)
        .update(&len.to_le_bytes())
        .update(i.project_id)
        .update(&i.epoch.to_le_bytes());
    Zeroizing::new(*h.finalize().as_bytes())
}

fn wrap_aad(project_id: &str, epoch: u32, id_w: &[u8; 32], id_r: &[u8; 32]) -> Vec<u8> {
    [
        AAD_WRAP,
        project_id.as_bytes(),
        &epoch.to_le_bytes(),
        id_w,
        id_r,
    ]
    .concat()
}

struct WrapParts<'a> {
    epoch: u32,
    id_w: &'a [u8; 32],
    ex_pub: &'a [u8; X_LEN],
    ct: &'a [u8; CT_LEN],
    nonce: &'a [u8; NONCE_LEN],
    body: &'a [u8; KEY_LEN],
    tag: &'a [u8; TAG_LEN],
}

impl<'a> WrapParts<'a> {
    fn parse(mut b: &'a [u8]) -> Option<Self> {
        if b.len() != WRAP_LEN || take::<1>(&mut b)? != &[VERSION] {
            return None;
        }
        Some(Self {
            epoch: u32::from_le_bytes(*take(&mut b)?),
            id_w: take(&mut b)?,
            ex_pub: take(&mut b)?,
            ct: take(&mut b)?,
            nonce: take(&mut b)?,
            body: take(&mut b)?,
            tag: take(&mut b)?,
        })
    }
}

// the epoch and claimed wrapper of a wrap, unauthenticated: only to pick the approved wrapper keys for unwrap_key
pub fn wrap_header(wrap: &[u8]) -> Option<(u32, PeerKey)> {
    WrapParts::parse(wrap).map(|w| (w.epoch, PeerKey(*w.id_w)))
}

// hybrid: x25519 ephemeral-static and static-static plus ml-kem-768 to the recipient
pub fn wrap_key(
    wrapper: &Identity,
    recipient: &PublicKeys,
    project_id: &str,
    epoch: u32,
    pk: &ProjectKey,
) -> io::Result<Vec<u8>> {
    check_project(project_id)?;
    let kem_r = EncapKey::parse(&recipient.kem[..])
        .ok_or_else(|| invalid("recipient ml-kem key is invalid"))?;
    let bad_x = || invalid("recipient x25519 key is invalid");
    let ex = random_key()?;
    let ex_pub = x25519_public(&ex)?;
    let dh_e = x25519(&ex, &recipient.x).ok_or_else(bad_x)?;
    drop(ex);
    let dh_s = x25519(wrapper.secret(), &recipient.x).ok_or_else(bad_x)?;
    let (ct, ss) = kem_r.encap();
    let (id_w, id_r) = (wrapper.id().0, recipient.id().0);
    let key = kek(&KekInput {
        dh_e: &dh_e,
        dh_s: &dh_s,
        ss: &ss,
        ct: &ct,
        ex_pub: &ex_pub,
        id_w: &id_w,
        id_r: &id_r,
        project_id: project_id.as_bytes(),
        epoch,
    });
    let nonce = random::<NONCE_LEN>()?;
    let mut out = Vec::with_capacity(WRAP_LEN);
    out.push(VERSION);
    out.extend_from_slice(&epoch.to_le_bytes());
    out.extend_from_slice(&id_w);
    out.extend_from_slice(&ex_pub);
    out.extend_from_slice(&ct[..]);
    out.extend_from_slice(&nonce);
    let at = out.len();
    out.extend_from_slice(pk.expose());
    let aad = wrap_aad(project_id, epoch, &id_w, &id_r);
    // until sealed the buffer holds the project key in the clear
    let tag = match seal_with(&aead(&key), &nonce, &aad, &mut out[at..]) {
        Ok(t) => t,
        Err(e) => {
            out.zeroize();
            return Err(e);
        }
    };
    out.extend_from_slice(&tag);
    Ok(out)
}

// `wrapper` must come from the local approvals (or be this machine), never from the wrap itself
pub fn unwrap_key(
    recipient: &Identity,
    wrapper: &PublicKeys,
    project_id: &str,
    wrap: &[u8],
) -> io::Result<(u32, ProjectKey)> {
    check_project(project_id)?;
    let w = WrapParts::parse(wrap).ok_or_else(|| bad("shared key wrap is malformed"))?;
    let id_w = wrapper.id().0;
    // blake3::Hash equality is constant time
    if blake3::Hash::from_bytes(*w.id_w) != blake3::Hash::from_bytes(id_w) {
        return Err(bad("shared key wrap is not from the approved wrapper"));
    }
    let fail = || bad("shared key wrap does not open");
    let dh_e = x25519(recipient.secret(), w.ex_pub).ok_or_else(fail)?;
    let dh_s = x25519(recipient.secret(), &wrapper.x).ok_or_else(fail)?;
    let ss = recipient.kem().decap(w.ct);
    let id_r = recipient.id().0;
    let key = kek(&KekInput {
        dh_e: &dh_e,
        dh_s: &dh_s,
        ss: &ss,
        ct: w.ct,
        ex_pub: w.ex_pub,
        id_w: &id_w,
        id_r: &id_r,
        project_id: project_id.as_bytes(),
        epoch: w.epoch,
    });
    let mut body = Zeroizing::new(*w.body);
    let aad = wrap_aad(project_id, w.epoch, &id_w, &id_r);
    if !open_with(&aead(&key), w.nonce, &aad, &mut body[..], w.tag) {
        return Err(fail());
    }
    Ok((w.epoch, ProjectKey(body)))
}

// one wrap per distinct recipient key
pub fn wrap_for(
    wrapper: &Identity,
    recipients: &[PublicKeys],
    project_id: &str,
    epoch: u32,
    pk: &ProjectKey,
) -> io::Result<Vec<(PeerKey, Vec<u8>)>> {
    let mut out: Vec<(PeerKey, Vec<u8>)> = Vec::with_capacity(recipients.len());
    for r in recipients {
        let id = r.id();
        if out.iter().any(|(k, _)| *k == id) {
            continue;
        }
        out.push((id, wrap_key(wrapper, r, project_id, epoch, pk)?));
    }
    Ok(out)
}

// a fresh key for the epoch after `current`, wrapped for the still-approved recipients and the wrapper
pub fn rotate(
    wrapper: &Identity,
    recipients: &[PublicKeys],
    project_id: &str,
    current: u32,
) -> io::Result<Rotation> {
    let epoch = current
        .checked_add(1)
        .ok_or_else(|| invalid("shared key epoch exhausted"))?;
    let key = ProjectKey::generate()?;
    let mut all = Vec::with_capacity(recipients.len() + 1);
    all.push(wrapper.public.clone());
    all.extend_from_slice(recipients);
    let wraps = wrap_for(wrapper, &all, project_id, epoch, &key)?;
    Ok(Rotation { epoch, key, wraps })
}

fn fk_aad(project_id: &str, obj: &[u8; OBJ_LEN], epoch: u32) -> Vec<u8> {
    [AAD_FK, project_id.as_bytes(), obj, &epoch.to_le_bytes()].concat()
}

fn wrap_file_key_with(
    pk: &ProjectKey,
    epoch: u32,
    project_id: &str,
    obj: &[u8; OBJ_LEN],
    fk: &FileKey,
    nonce: &[u8; NONCE_LEN],
) -> io::Result<Vec<u8>> {
    check_project(project_id)?;
    let mut out = Vec::with_capacity(FK_WRAP_LEN);
    out.push(VERSION);
    out.extend_from_slice(&epoch.to_le_bytes());
    out.extend_from_slice(nonce);
    let at = out.len();
    out.extend_from_slice(fk.expose());
    let tag = seal_with(
        &aead(pk.expose()),
        nonce,
        &fk_aad(project_id, obj, epoch),
        &mut out[at..],
    )?;
    out.extend_from_slice(&tag);
    Ok(out)
}

pub fn wrap_file_key(
    pk: &ProjectKey,
    epoch: u32,
    project_id: &str,
    obj: &[u8; OBJ_LEN],
    fk: &FileKey,
) -> io::Result<Vec<u8>> {
    wrap_file_key_with(pk, epoch, project_id, obj, fk, &random()?)
}

// the epoch an fk wrap claims, unauthenticated: only to pick the project key for unwrap_file_key
pub fn fk_wrap_epoch(fk_wrap: &[u8]) -> Option<u32> {
    if fk_wrap.len() != FK_WRAP_LEN || fk_wrap[0] != VERSION {
        return None;
    }
    let mut b = &fk_wrap[1..];
    take(&mut b).map(|e| u32::from_le_bytes(*e))
}

pub fn unwrap_file_key(
    pk: &ProjectKey,
    epoch: u32,
    project_id: &str,
    obj: &[u8; OBJ_LEN],
    fk_wrap: &[u8],
) -> io::Result<FileKey> {
    check_project(project_id)?;
    let fail = || bad("shared file key does not open");
    if fk_wrap_epoch(fk_wrap) != Some(epoch) {
        return Err(fail());
    }
    let mut b = &fk_wrap[5..];
    let (nonce, body, tag) = (
        take::<NONCE_LEN>(&mut b).ok_or_else(fail)?,
        take::<KEY_LEN>(&mut b).ok_or_else(fail)?,
        take::<TAG_LEN>(&mut b).ok_or_else(fail)?,
    );
    let mut fk = Zeroizing::new(*body);
    let aad = fk_aad(project_id, obj, epoch);
    if !open_with(&aead(pk.expose()), nonce, &aad, &mut fk[..], tag) {
        return Err(fail());
    }
    Ok(FileKey(fk))
}

// moves a file key to a new project key; the content stays as it is
pub fn rewrap_file_key(
    old: (&ProjectKey, u32),
    new: (&ProjectKey, u32),
    project_id: &str,
    obj: &[u8; OBJ_LEN],
    fk_wrap: &[u8],
) -> io::Result<Vec<u8>> {
    let fk = unwrap_file_key(old.0, old.1, project_id, obj, fk_wrap)?;
    wrap_file_key(new.0, new.1, project_id, obj, &fk)
}

fn meta_key(fk: &FileKey) -> Zeroizing<[u8; KEY_LEN]> {
    Zeroizing::new(blake3::derive_key(CTX_META, fk.expose()))
}

fn meta_aad(project_id: &str, obj: &[u8; OBJ_LEN]) -> Vec<u8> {
    [CTX_META.as_bytes(), project_id.as_bytes(), obj].concat()
}

fn seal_meta_with(
    fk: &FileKey,
    project_id: &str,
    obj: &[u8; OBJ_LEN],
    meta: &Meta,
    nonce: &[u8; NONCE_LEN],
) -> io::Result<Vec<u8>> {
    check_project(project_id)?;
    if meta.plain_size > MAX_PLAIN {
        return Err(invalid("shared files are limited to 4 GiB"));
    }
    let plain = Zeroizing::new(
        postcard::to_allocvec(meta).map_err(|_| invalid("shared file metadata does not encode"))?,
    );
    if NONCE_LEN + plain.len() + TAG_LEN > META_MAX {
        return Err(invalid("shared file metadata too large"));
    }
    let mut out = Vec::with_capacity(NONCE_LEN + plain.len() + TAG_LEN);
    out.extend_from_slice(nonce);
    out.extend_from_slice(&plain);
    let tag = seal_with(
        &aead(&meta_key(fk)),
        nonce,
        &meta_aad(project_id, obj),
        &mut out[NONCE_LEN..],
    )?;
    out.extend_from_slice(&tag);
    Ok(out)
}

pub fn seal_meta(
    fk: &FileKey,
    project_id: &str,
    obj: &[u8; OBJ_LEN],
    meta: &Meta,
) -> io::Result<Vec<u8>> {
    seal_meta_with(fk, project_id, obj, meta, &random()?)
}

pub fn open_meta(
    fk: &FileKey,
    project_id: &str,
    obj: &[u8; OBJ_LEN],
    blob: &[u8],
) -> io::Result<Meta> {
    check_project(project_id)?;
    let fail = || bad("shared file metadata does not open");
    if blob.len() < NONCE_LEN + TAG_LEN || blob.len() > META_MAX {
        return Err(fail());
    }
    let (nonce, rest) = blob.split_first_chunk::<NONCE_LEN>().ok_or_else(fail)?;
    let (body, tag) = rest.split_last_chunk::<TAG_LEN>().ok_or_else(fail)?;
    let mut plain = Zeroizing::new(body.to_vec());
    if !open_with(
        &aead(&meta_key(fk)),
        nonce,
        &meta_aad(project_id, obj),
        &mut plain,
        tag,
    ) {
        return Err(fail());
    }
    let (meta, extra) = postcard::take_from_bytes::<Meta>(&plain)
        .map_err(|_| bad("shared file metadata is malformed"))?;
    if !extra.is_empty() || meta.plain_size > MAX_PLAIN {
        return Err(bad("shared file metadata is malformed"));
    }
    Ok(meta)
}

pub fn chunk_count(plain_len: u64) -> u64 {
    plain_len.div_ceil(CHUNK as u64).max(1)
}

// None above MAX_PLAIN
pub fn ciphertext_len(plain_len: u64) -> Option<u64> {
    (plain_len <= MAX_PLAIN)
        .then(|| HEADER_LEN as u64 + plain_len + chunk_count(plain_len) * TAG_LEN as u64)
}

// ciphertext byte range of chunk i, tag included, in an object of plain_len bytes
pub fn chunk_span(plain_len: u64, i: u64) -> Option<Range<u64>> {
    let n = chunk_count(plain_len);
    if plain_len > MAX_PLAIN || i >= n {
        return None;
    }
    let start = HEADER_LEN as u64 + i * CHUNK_CT as u64;
    let plain = if i + 1 == n {
        plain_len - i * CHUNK as u64
    } else {
        CHUNK as u64
    };
    Some(start..start + plain + TAG_LEN as u64)
}

// the chunk holding a plaintext offset, and the ciphertext offset of that byte
pub fn locate(plain_off: u64) -> Option<(u64, u64)> {
    if plain_off >= MAX_PLAIN {
        return None;
    }
    let i = plain_off / CHUNK as u64;
    Some((
        i,
        HEADER_LEN as u64 + i * CHUNK_CT as u64 + plain_off % CHUNK as u64,
    ))
}

fn chunk_nonce(prefix: &[u8; PREFIX_LEN], i: u64) -> [u8; NONCE_LEN] {
    let mut n = [0u8; NONCE_LEN];
    n[..PREFIX_LEN].copy_from_slice(prefix);
    n[PREFIX_LEN..].copy_from_slice(&i.to_be_bytes());
    n
}

fn chunk_aad(obj: &[u8; OBJ_LEN], i: u64, last: bool) -> Vec<u8> {
    [AAD_CHUNK, obj, &i.to_be_bytes(), &[u8::from(last)]].concat()
}

fn content_key(fk: &FileKey) -> Zeroizing<[u8; KEY_LEN]> {
    Zeroizing::new(blake3::derive_key(CTX_CONTENT, fk.expose()))
}

fn header(prefix: &[u8; PREFIX_LEN]) -> [u8; HEADER_LEN] {
    let mut h = [0u8; HEADER_LEN];
    h[..MAGIC.len()].copy_from_slice(MAGIC);
    h[MAGIC.len()] = VERSION;
    h[MAGIC.len() + 1..].copy_from_slice(prefix);
    h
}

// opens single chunks, for a reader that fetched ciphertext ranges from chunk_span
pub struct ChunkOpener {
    aead: XChaCha20Poly1305,
    obj: [u8; OBJ_LEN],
    prefix: [u8; PREFIX_LEN],
}

impl ChunkOpener {
    pub fn new(fk: &FileKey, obj: &[u8; OBJ_LEN], header: &[u8]) -> io::Result<Self> {
        let mut b = header;
        if b.len() != HEADER_LEN
            || take::<4>(&mut b) != Some(MAGIC)
            || take::<1>(&mut b) != Some(&[VERSION])
        {
            return Err(bad("shared content header is malformed"));
        }
        let prefix =
            *take::<PREFIX_LEN>(&mut b).ok_or_else(|| bad("shared content header is malformed"))?;
        Ok(Self {
            aead: aead(&content_key(fk)),
            obj: *obj,
            prefix,
        })
    }

    // decrypts chunk i (ciphertext and tag) in place; returns the plaintext length at the front
    pub fn open(&self, i: u64, last: bool, chunk: &mut [u8]) -> io::Result<usize> {
        let fail = || bad("shared content chunk does not open");
        let len = chunk.len();
        let shape = if last {
            (TAG_LEN..=CHUNK_CT).contains(&len)
        } else {
            len == CHUNK_CT
        };
        if !shape || i >= MAX_CHUNKS {
            return Err(fail());
        }
        let (body, tag) = chunk.split_at_mut(len - TAG_LEN);
        let tag: &[u8; TAG_LEN] = (&*tag).try_into().map_err(|_| fail())?;
        let ok = open_with(
            &self.aead,
            &chunk_nonce(&self.prefix, i),
            &chunk_aad(&self.obj, i, last),
            body,
            tag,
        );
        if !ok {
            return Err(fail());
        }
        Ok(len - TAG_LEN)
    }
}

fn read_full(r: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

// chunks a batched writer or reader seals or opens at once, on all cores
pub const BATCH: usize = 8;

// what one chunk of a batch was: its index in the object, whether it ends it, and its plaintext length
fn shapes(first: u64, lens: &[usize], ends: bool) -> impl Iterator<Item = (u64, bool, usize)> + '_ {
    let n = lens.len();
    lens.iter()
        .enumerate()
        .map(move |(i, &len)| (first + i as u64, ends && i + 1 == n, len))
}

// a fresh random nonce prefix for one object's content
pub fn content_prefix() -> io::Result<[u8; PREFIX_LEN]> {
    random()
}

// seals plaintext into the chunked format; holds at most `batch` chunks in memory and seals them on all cores
pub struct ContentWriter<W: Write> {
    out: W,
    aead: XChaCha20Poly1305,
    obj: [u8; OBJ_LEN],
    prefix: [u8; PREFIX_LEN],
    // chunk slots of CHUNK_CT bytes: the plaintext of slot i starts at i * CHUNK_CT, its tag follows it
    buf: Zeroizing<Vec<u8>>,
    batch: usize,
    // plaintext bytes in the slots
    filled: usize,
    index: u64,
    plain_len: u64,
    ct_len: u64,
    plain_hash: blake3::Hasher,
    ct_hash: blake3::Hasher,
    broken: bool,
}

impl<W: Write> ContentWriter<W> {
    pub fn new(out: W, fk: &FileKey, obj: &[u8; OBJ_LEN]) -> io::Result<Self> {
        Self::with_prefix(out, fk, obj, random()?)
    }

    pub fn batched(out: W, fk: &FileKey, obj: &[u8; OBJ_LEN]) -> io::Result<Self> {
        Self::build(out, fk, obj, random()?, BATCH)
    }

    fn with_prefix(
        out: W,
        fk: &FileKey,
        obj: &[u8; OBJ_LEN],
        prefix: [u8; PREFIX_LEN],
    ) -> io::Result<Self> {
        Self::build(out, fk, obj, prefix, 1)
    }

    // the same plaintext under the same key, object and prefix seals to the same bytes, so an upload can be
    // sealed again to resend parts; a prefix must never cover two different plaintexts
    pub fn batched_with_prefix(
        out: W,
        fk: &FileKey,
        obj: &[u8; OBJ_LEN],
        prefix: [u8; PREFIX_LEN],
    ) -> io::Result<Self> {
        Self::build(out, fk, obj, prefix, BATCH)
    }

    fn build(
        mut out: W,
        fk: &FileKey,
        obj: &[u8; OBJ_LEN],
        prefix: [u8; PREFIX_LEN],
        batch: usize,
    ) -> io::Result<Self> {
        let batch = batch.clamp(1, BATCH);
        let h = header(&prefix);
        out.write_all(&h)?;
        let mut ct_hash = blake3::Hasher::new();
        ct_hash.update(&h);
        Ok(Self {
            out,
            aead: aead(&content_key(fk)),
            obj: *obj,
            prefix,
            buf: Zeroizing::new(Vec::with_capacity(batch * CHUNK_CT)),
            batch,
            filled: 0,
            index: 0,
            plain_len: 0,
            ct_len: HEADER_LEN as u64,
            plain_hash: blake3::Hasher::new(),
            ct_hash,
            broken: false,
        })
    }

    // seals the chunks in the slots; only the final batch holds a short or empty chunk, and ends the object
    fn seal_batch(&mut self, ends: bool) -> io::Result<()> {
        let n = self.filled.div_ceil(CHUNK).max(1);
        let lens: Vec<usize> = (0..n)
            .map(|i| (self.filled - i * CHUNK).min(CHUNK))
            .collect();
        let used = (n - 1) * CHUNK_CT + lens[n - 1] + TAG_LEN;
        self.buf.resize(n * CHUNK_CT, 0);
        for (i, len) in lens.iter().enumerate() {
            let at = i * CHUNK_CT;
            self.plain_hash.update_rayon(&self.buf[at..at + len]);
        }
        let (aead, obj, prefix) = (&self.aead, &self.obj, &self.prefix);
        let sealed: io::Result<()> = self.buf[..n * CHUNK_CT]
            .par_chunks_mut(CHUNK_CT)
            .zip(shapes(self.index, &lens, ends).collect::<Vec<_>>())
            .try_for_each(|(slot, (i, last, len))| {
                let (body, rest) = slot.split_at_mut(len);
                let tag = seal_with(
                    aead,
                    &chunk_nonce(prefix, i),
                    &chunk_aad(obj, i, last),
                    body,
                )?;
                rest[..TAG_LEN].copy_from_slice(&tag);
                Ok(())
            });
        sealed?;
        self.out.write_all(&self.buf[..used])?;
        self.ct_hash.update_rayon(&self.buf[..used]);
        self.ct_len += used as u64;
        self.index += n as u64;
        self.filled = 0;
        Ok(())
    }

    // seals the last chunks; the hashes are what the server and the meta record
    pub fn finish(self) -> io::Result<Summary> {
        self.finish_into().map(|(s, _)| s)
    }

    // as `finish`, handing back the writer the ciphertext went to
    pub fn finish_into(mut self) -> io::Result<(Summary, W)> {
        if self.broken {
            return Err(io::Error::other("shared content writer failed earlier"));
        }
        self.seal_batch(true)?;
        self.out.flush()?;
        let sum = Summary {
            plain_len: self.plain_len,
            ciphertext_len: self.ct_len,
            ciphertext_blake3: *self.ct_hash.finalize().as_bytes(),
            plaintext_blake3: *self.plain_hash.finalize().as_bytes(),
        };
        Ok((sum, self.out))
    }
}

impl<W: Write> Write for ContentWriter<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.broken {
            return Err(io::Error::other("shared content writer failed earlier"));
        }
        let total = self
            .plain_len
            .checked_add(data.len() as u64)
            .filter(|t| *t <= MAX_PLAIN)
            .ok_or_else(|| invalid("shared files are limited to 4 GiB"))?;
        let mut rest = data;
        while !rest.is_empty() {
            // full chunks are sealed only once more data shows none of them is the last
            if self.filled == self.batch * CHUNK
                && let Err(e) = self.seal_batch(false)
            {
                self.broken = true;
                return Err(e);
            }
            let (slot, off) = (self.filled / CHUNK, self.filled % CHUNK);
            let n = rest.len().min(CHUNK - off);
            let at = slot * CHUNK_CT + off;
            if self.buf.len() < at + n {
                self.buf.resize(at + n, 0);
            }
            self.buf[at..at + n].copy_from_slice(&rest[..n]);
            self.filled += n;
            rest = &rest[n..];
        }
        self.plain_len = total;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

// opens the chunked format as a stream; holds at most `batch` chunks in memory, opens them on all cores and
// fails on any tamper, truncation, reordering or trailing data before it hands out a byte of that batch
pub struct ContentReader<R: Read> {
    inner: R,
    opener: ChunkOpener,
    buf: Zeroizing<Vec<u8>>,
    batch: usize,
    // the plaintext spans of the opened batch in `buf`, the one being read and where in it
    spans: Vec<Range<usize>>,
    span: usize,
    pos: usize,
    peek: Option<u8>,
    index: u64,
    done: bool,
    plain_len: u64,
    ct_len: u64,
    plain_hash: blake3::Hasher,
    ct_hash: blake3::Hasher,
}

impl<R: Read> ContentReader<R> {
    pub fn new(inner: R, fk: &FileKey, obj: &[u8; OBJ_LEN]) -> io::Result<Self> {
        Self::with_batch(inner, fk, obj, 1)
    }

    pub fn batched(inner: R, fk: &FileKey, obj: &[u8; OBJ_LEN]) -> io::Result<Self> {
        Self::with_batch(inner, fk, obj, BATCH)
    }

    fn with_batch(
        mut inner: R,
        fk: &FileKey,
        obj: &[u8; OBJ_LEN],
        batch: usize,
    ) -> io::Result<Self> {
        let batch = batch.clamp(1, BATCH);
        let mut h = [0u8; HEADER_LEN];
        if read_full(&mut inner, &mut h)? != HEADER_LEN {
            return Err(bad("shared content is truncated"));
        }
        let opener = ChunkOpener::new(fk, obj, &h)?;
        let mut ct_hash = blake3::Hasher::new();
        ct_hash.update(&h);
        Ok(Self {
            inner,
            opener,
            buf: Zeroizing::new(vec![0u8; batch * CHUNK_CT]),
            batch,
            spans: Vec::new(),
            span: 0,
            pos: 0,
            peek: None,
            index: 0,
            done: false,
            plain_len: 0,
            ct_len: HEADER_LEN as u64,
            plain_hash: blake3::Hasher::new(),
            ct_hash,
        })
    }

    fn next_batch(&mut self) -> io::Result<()> {
        let mut filled = 0;
        if let Some(b) = self.peek.take() {
            self.buf[0] = b;
            filled = 1;
        }
        let full = self.batch * CHUNK_CT;
        filled += read_full(&mut self.inner, &mut self.buf[filled..full])?;
        // a full batch ends the object only when nothing follows it
        let ends = filled < full || {
            let mut one = [0u8; 1];
            let more = read_full(&mut self.inner, &mut one)? == 1;
            self.peek = more.then_some(one[0]);
            !more
        };
        self.ct_hash.update_rayon(&self.buf[..filled]);
        self.ct_len += filled as u64;
        let n = filled.div_ceil(CHUNK_CT).max(1);
        let lens: Vec<usize> = (0..n)
            .map(|i| (filled - i * CHUNK_CT).min(CHUNK_CT))
            .collect();
        let opener = &self.opener;
        let opened: Vec<usize> = if filled == 0 {
            vec![opener.open(self.index, ends, &mut [])?]
        } else {
            self.buf[..filled]
                .par_chunks_mut(CHUNK_CT)
                .zip(shapes(self.index, &lens, ends).collect::<Vec<_>>())
                .map(|(chunk, (i, last, _))| opener.open(i, last, chunk))
                .collect::<io::Result<_>>()?
        };
        if ends && opened[n - 1] == 0 && self.index + (n as u64) > 1 {
            return Err(bad("shared content has an empty trailing chunk"));
        }
        self.spans.clear();
        for (i, k) in opened.into_iter().enumerate() {
            let at = i * CHUNK_CT;
            self.plain_hash.update_rayon(&self.buf[at..at + k]);
            self.plain_len += k as u64;
            self.spans.push(at..at + k);
        }
        self.span = 0;
        self.pos = 0;
        self.index += n as u64;
        self.done = ends;
        Ok(())
    }

    fn left(&self) -> usize {
        self.spans
            .get(self.span..)
            .map_or(0, |s| s.iter().map(|r| r.len()).sum::<usize>() - self.pos)
    }

    // after the whole stream was read: the hashes to compare with Meta.blake3_plain and the server's content hash
    pub fn finish(self) -> io::Result<Summary> {
        if !self.done || self.left() > 0 {
            return Err(invalid("shared content was not read to the end"));
        }
        Ok(Summary {
            plain_len: self.plain_len,
            ciphertext_len: self.ct_len,
            ciphertext_blake3: *self.ct_hash.finalize().as_bytes(),
            plaintext_blake3: *self.plain_hash.finalize().as_bytes(),
        })
    }
}

impl<R: Read> Read for ContentReader<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        loop {
            if out.is_empty() {
                return Ok(0);
            }
            match self.spans.get(self.span) {
                Some(r) if self.pos < r.len() => {
                    let n = out.len().min(r.len() - self.pos);
                    let at = r.start + self.pos;
                    out[..n].copy_from_slice(&self.buf[at..at + n]);
                    self.pos += n;
                    return Ok(n);
                }
                Some(_) => {
                    self.span += 1;
                    self.pos = 0;
                }
                None if self.done => return Ok(0),
                None => self.next_batch()?,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::kem::SEED_LEN;

    const PROJECT: &str = "prj_9";

    fn ident(n: u8) -> Identity {
        Identity::from_seeds(Zeroizing::new([n; X_LEN]), Zeroizing::new([n; SEED_LEN])).unwrap()
    }

    fn seq<const N: usize>(start: u8) -> [u8; N] {
        let mut a = [0u8; N];
        for (i, b) in a.iter_mut().enumerate() {
            *b = start.wrapping_add(i as u8);
        }
        a
    }

    fn key<T>(make: fn(Zeroizing<[u8; KEY_LEN]>) -> T, start: u8) -> T {
        make(Zeroizing::new(seq::<KEY_LEN>(start)))
    }

    fn meta() -> Meta {
        Meta {
            name: Name::new("build.tar.zst").unwrap(),
            plain_size: 5 << 20,
            blake3_plain: seq::<32>(40),
            mode: 0o644,
            created: 1_800_000_000,
            publisher: seq::<32>(50),
        }
    }

    // deterministic pseudo-random bytes
    fn stream(seed: &[u8], len: u64) -> impl Read {
        let mut h = blake3::Hasher::new();
        h.update(seed);
        h.finalize_xof().take(len)
    }

    fn seal(fk: &FileKey, obj: &[u8; OBJ_LEN], plain: &[u8]) -> (Vec<u8>, Summary) {
        let mut out = Vec::new();
        let mut w = ContentWriter::new(&mut out, fk, obj).unwrap();
        w.write_all(plain).unwrap();
        let s = w.finish().unwrap();
        (out, s)
    }

    fn open(fk: &FileKey, obj: &[u8; OBJ_LEN], ct: &[u8]) -> io::Result<(Vec<u8>, Summary)> {
        let mut r = ContentReader::new(ct, fk, obj)?;
        let mut out = Vec::new();
        r.read_to_end(&mut out)?;
        Ok((out, r.finish()?))
    }

    #[test]
    fn kek_known_answer() {
        let (dh_e, dh_s, ss, ex_pub, id_w, id_r) = (
            seq::<32>(1),
            seq::<32>(2),
            seq::<32>(3),
            seq::<32>(4),
            seq::<32>(5),
            seq::<32>(6),
        );
        let ct = seq::<CT_LEN>(7);
        let k = kek(&KekInput {
            dh_e: &dh_e,
            dh_s: &dh_s,
            ss: &ss,
            ct: &ct,
            ex_pub: &ex_pub,
            id_w: &id_w,
            id_r: &id_r,
            project_id: PROJECT.as_bytes(),
            epoch: 7,
        });
        let flat = [
            &dh_e[..],
            &dh_s,
            &ss,
            blake3::hash(&ct).as_bytes(),
            &ex_pub,
            &id_w,
            &id_r,
            &[5, 0],
            PROJECT.as_bytes(),
            &[7, 0, 0, 0],
        ]
        .concat();
        assert_eq!(*k, blake3::derive_key(CTX_WRAP, &flat));
        assert_eq!(
            hex(&k[..]),
            "98c0dab61ec0e133ed0f9344ce0950924eab05dd5edbfa55305f070bf083ef52"
        );
    }

    #[test]
    fn meta_and_content_keys_known_answer() {
        let fk = key(FileKey::from_bytes, 8);
        assert_eq!(*meta_key(&fk), blake3::derive_key(CTX_META, &seq::<32>(8)));
        assert_eq!(
            *content_key(&fk),
            blake3::derive_key(CTX_CONTENT, &seq::<32>(8))
        );
        assert_ne!(*meta_key(&fk), *content_key(&fk));
        assert_eq!(
            hex(&meta_key(&fk)[..]),
            "645adbeaab000fa4b35289f87bf97973cba46a02fb36e823c3af903115a8b77e"
        );
        assert_eq!(
            hex(&content_key(&fk)[..]),
            "813c85184cee6dcc6193a65bb0c55b6f3894ec34f29282570144175d22ca8b0b"
        );
    }

    #[test]
    fn fk_wrap_and_meta_known_answers() {
        let (pk, fk, obj) = (
            key(ProjectKey::from_bytes, 9),
            key(FileKey::from_bytes, 10),
            seq::<OBJ_LEN>(11),
        );
        let w = wrap_file_key_with(&pk, 3, PROJECT, &obj, &fk, &seq(12)).unwrap();
        assert_eq!(w.len(), FK_WRAP_LEN);
        assert_eq!(&w[..5], &[1, 3, 0, 0, 0]);
        assert_eq!(&w[5..29], &seq::<24>(12));
        assert_eq!(
            hex(blake3::hash(&w).as_bytes()),
            "d01097baea5dc6a7ef051baa7a0f5a756c252ec9b86f2df2b63dbd160d184e69"
        );
        let m = seal_meta_with(&fk, PROJECT, &obj, &meta(), &seq(13)).unwrap();
        assert_eq!(
            hex(blake3::hash(&m).as_bytes()),
            "f5eb98249e0ae503d56580da593cd7372ac6cb59f88e483bee2b913610cdd59d"
        );
        let mut out = Vec::new();
        let mut c = ContentWriter::with_prefix(&mut out, &fk, &obj, seq(14)).unwrap();
        c.write_all(b"hello shared").unwrap();
        let s = c.finish().unwrap();
        assert_eq!(&out[..5], b"PSH1\x01");
        assert_eq!(out.len(), HEADER_LEN + 12 + TAG_LEN);
        assert_eq!(
            hex(&s.ciphertext_blake3),
            "4a421ba98f1ab09c0de52607198d69013ac2dbf6b25908988d6cb72f61d0f280"
        );
        assert_eq!(s.ciphertext_blake3, *blake3::hash(&out).as_bytes());
        assert_eq!(
            s.plaintext_blake3,
            *blake3::hash(b"hello shared").as_bytes()
        );
    }

    #[test]
    fn key_wrap_round_trip_and_length() {
        let (w, r) = (ident(1), ident(2));
        let pk = ProjectKey::generate().unwrap();
        let wrap = wrap_key(&w, &r.public, PROJECT, 4, &pk).unwrap();
        assert_eq!(wrap.len(), WRAP_LEN);
        assert_eq!(WRAP_LEN, 1229);
        assert_eq!(wrap_header(&wrap), Some((4, w.id())));
        let (e, got) = unwrap_key(&r, &w.public, PROJECT, &wrap).unwrap();
        assert_eq!((e, got.expose()), (4, pk.expose()));
        let own = wrap_key(&w, &w.public, PROJECT, 4, &pk).unwrap();
        assert_eq!(
            unwrap_key(&w, &w.public, PROJECT, &own).unwrap().1.expose(),
            pk.expose()
        );
    }

    #[test]
    fn key_wrap_rejects_every_flipped_byte_and_bad_lengths() {
        let (w, r) = (ident(1), ident(2));
        let pk = ProjectKey::generate().unwrap();
        let wrap = wrap_key(&w, &r.public, PROJECT, 4, &pk).unwrap();
        for i in 0..wrap.len() {
            let mut t = wrap.clone();
            t[i] ^= 0x01;
            assert!(unwrap_key(&r, &w.public, PROJECT, &t).is_err(), "byte {i}");
        }
        assert!(unwrap_key(&r, &w.public, PROJECT, &wrap[..WRAP_LEN - 1]).is_err());
        assert!(unwrap_key(&r, &w.public, PROJECT, &[wrap.as_slice(), &[0]].concat()).is_err());
        assert!(unwrap_key(&r, &w.public, PROJECT, &[]).is_err());
        let mut v2 = wrap.clone();
        v2[0] = 2;
        assert!(wrap_header(&v2).is_none());
        assert!(unwrap_key(&r, &w.public, "prj_8", &wrap).is_err());
    }

    #[test]
    fn key_wrap_rejects_wrong_recipient_and_substituted_wrapper() {
        let (w, r, other) = (ident(1), ident(2), ident(3));
        let pk = ProjectKey::generate().unwrap();
        let wrap = wrap_key(&w, &r.public, PROJECT, 1, &pk).unwrap();
        assert!(unwrap_key(&other, &w.public, PROJECT, &wrap).is_err());
        // the recipient names another approved key as the wrapper
        assert!(unwrap_key(&r, &other.public, PROJECT, &wrap).is_err());
        // a wrapper id rewritten to the approved key still fails the static-static dh
        let forged = wrap_key(&other, &r.public, PROJECT, 1, &pk).unwrap();
        let mut f = forged.clone();
        f[5..37].copy_from_slice(&w.id().0);
        assert!(unwrap_key(&r, &w.public, PROJECT, &f).is_err());
    }

    #[test]
    fn a_wrap_authored_by_the_server_key_is_rejected_for_the_approved_machine() {
        let (server, machine, me) = (ident(40), ident(41), ident(42));
        let planted = ProjectKey::generate().unwrap();
        let wrap = wrap_key(&server, &me.public, PROJECT, 2, &planted).unwrap();
        let e = unwrap_key(&me, &machine.public, PROJECT, &wrap).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        let mut claimed = wrap.clone();
        claimed[5..37].copy_from_slice(&machine.id().0);
        assert_eq!(wrap_header(&claimed), Some((2, machine.id())));
        assert!(unwrap_key(&me, &machine.public, PROJECT, &claimed).is_err());
    }

    #[test]
    fn file_key_wrap_round_trip_epochs_and_tamper() {
        let (pk, pk2) = (
            ProjectKey::generate().unwrap(),
            ProjectKey::generate().unwrap(),
        );
        let (fk, obj) = (FileKey::generate().unwrap(), new_obj_id().unwrap());
        let w = wrap_file_key(&pk, 5, PROJECT, &obj, &fk).unwrap();
        assert_eq!(fk_wrap_epoch(&w), Some(5));
        assert_eq!(
            unwrap_file_key(&pk, 5, PROJECT, &obj, &w).unwrap().expose(),
            fk.expose()
        );
        assert!(unwrap_file_key(&pk, 6, PROJECT, &obj, &w).is_err());
        assert!(unwrap_file_key(&pk2, 5, PROJECT, &obj, &w).is_err());
        assert!(unwrap_file_key(&pk, 5, "prj_8", &obj, &w).is_err());
        let mut obj2 = obj;
        obj2[15] ^= 1;
        assert!(unwrap_file_key(&pk, 5, PROJECT, &obj2, &w).is_err());
        for i in 0..w.len() {
            let mut t = w.clone();
            t[i] ^= 0x80;
            assert!(
                unwrap_file_key(&pk, 5, PROJECT, &obj, &t).is_err(),
                "byte {i}"
            );
        }
        assert!(unwrap_file_key(&pk, 5, PROJECT, &obj, &w[..FK_WRAP_LEN - 1]).is_err());
        assert!(unwrap_file_key(&pk, 5, PROJECT, &obj, &[w.as_slice(), &[0]].concat()).is_err());
    }

    #[test]
    fn meta_round_trip_tamper_and_name_rules() {
        let (fk, obj) = (FileKey::generate().unwrap(), new_obj_id().unwrap());
        let m = meta();
        let blob = seal_meta(&fk, PROJECT, &obj, &m).unwrap();
        assert!(!blob.windows(5).any(|w| w == b"build"));
        assert_eq!(open_meta(&fk, PROJECT, &obj, &blob).unwrap(), m);
        for i in 0..blob.len() {
            let mut t = blob.clone();
            t[i] ^= 0x01;
            assert!(open_meta(&fk, PROJECT, &obj, &t).is_err(), "byte {i}");
        }
        assert!(open_meta(&fk, "prj_8", &obj, &blob).is_err());
        assert!(open_meta(&fk, PROJECT, &seq(0), &blob).is_err());
        assert!(open_meta(&FileKey::generate().unwrap(), PROJECT, &obj, &blob).is_err());
        assert!(open_meta(&fk, PROJECT, &obj, &blob[..blob.len() - 1]).is_err());

        // a sealed name that breaks the name rules is refused on open
        let mut raw = postcard::to_allocvec(&m).unwrap();
        let at = raw.windows(5).position(|w| w == b"build").unwrap();
        raw[at + 5] = b'/';
        let n = seq::<NONCE_LEN>(1);
        let mut blob = n.to_vec();
        blob.extend_from_slice(&raw);
        let tag = seal_with(
            &aead(&meta_key(&fk)),
            &n,
            &meta_aad(PROJECT, &obj),
            &mut blob[NONCE_LEN..],
        )
        .unwrap();
        blob.extend_from_slice(&tag);
        assert_eq!(
            open_meta(&fk, PROJECT, &obj, &blob).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let mut big = meta();
        big.plain_size = MAX_PLAIN + 1;
        assert!(seal_meta(&fk, PROJECT, &obj, &big).is_err());
    }

    #[test]
    fn obj_ids_render_as_lowercase_hex() {
        let id = new_obj_id().unwrap();
        let s = obj_hex(&id);
        assert_eq!(s.len(), 32);
        assert_eq!(parse_obj_hex(&s), Some(id));
        assert!(parse_obj_hex(&s.to_uppercase()).is_none() || s == s.to_uppercase());
        assert!(parse_obj_hex("0123456789ABCDEF0123456789abcdef").is_none());
        assert!(parse_obj_hex(&s[..31]).is_none());
        assert!(parse_obj_hex(&format!("{s}0")).is_none());
        assert_ne!(new_obj_id().unwrap(), id);
    }

    #[test]
    fn content_round_trips_empty_and_exact_multiples() {
        let (fk, obj) = (FileKey::generate().unwrap(), new_obj_id().unwrap());
        for len in [0usize, 1, CHUNK - 1, CHUNK, CHUNK + 1, 2 * CHUNK] {
            let plain: Vec<u8> = (0..len).map(|i| (i * 31 + 7) as u8).collect();
            let (ct, s) = seal(&fk, &obj, &plain);
            assert_eq!(Some(ct.len() as u64), ciphertext_len(len as u64), "{len}");
            assert_eq!(s.ciphertext_len, ct.len() as u64);
            assert_eq!(s.plain_len, len as u64);
            assert_eq!(s.ciphertext_blake3, *blake3::hash(&ct).as_bytes());
            assert_eq!(s.plaintext_blake3, *blake3::hash(&plain).as_bytes());
            let (back, rs) = open(&fk, &obj, &ct).unwrap();
            assert_eq!(back, plain, "{len}");
            assert_eq!(rs, s);
        }
        assert_eq!(ciphertext_len(0), Some((HEADER_LEN + TAG_LEN) as u64));
        assert_eq!(chunk_count(CHUNK as u64), 1);
        assert_eq!(chunk_count(2 * CHUNK as u64), 2);
    }

    #[test]
    fn five_mib_stream_round_trips_with_bounded_memory() {
        let (fk, obj) = (FileKey::generate().unwrap(), new_obj_id().unwrap());
        let len = (5 << 20) + 12_345;
        let mut ct = Vec::new();
        let mut w = ContentWriter::new(&mut ct, &fk, &obj).unwrap();
        io::copy(&mut stream(b"five", len), &mut w).unwrap();
        let s = w.finish().unwrap();
        let mut want = blake3::Hasher::new();
        io::copy(&mut stream(b"five", len), &mut want).unwrap();
        assert_eq!(s.plaintext_blake3, *want.finalize().as_bytes());

        let mut r = ContentReader::new(ct.as_slice(), &fk, &obj).unwrap();
        let mut got = blake3::Hasher::new();
        let mut small = [0u8; 7_000];
        loop {
            let n = r.read(&mut small).unwrap();
            if n == 0 {
                break;
            }
            got.update(&small[..n]);
            assert!(r.buf.capacity() <= CHUNK_CT);
        }
        let rs = r.finish().unwrap();
        assert_eq!(rs.plaintext_blake3, *got.finalize().as_bytes());
        assert_eq!(rs, s);
        assert_eq!(rs.plain_len, len);
    }

    // the format as written down, one chunk after another, without the writer
    fn reference_seal(
        fk: &FileKey,
        obj: &[u8; OBJ_LEN],
        prefix: &[u8; PREFIX_LEN],
        plain: &[u8],
    ) -> Vec<u8> {
        let c = aead(&content_key(fk));
        let mut out = header(prefix).to_vec();
        let chunks: Vec<&[u8]> = if plain.is_empty() {
            vec![&[]]
        } else {
            plain.chunks(CHUNK).collect()
        };
        for (i, p) in chunks.iter().enumerate() {
            let last = i + 1 == chunks.len();
            let mut body = p.to_vec();
            let tag = seal_with(
                &c,
                &chunk_nonce(prefix, i as u64),
                &chunk_aad(obj, i as u64, last),
                &mut body,
            )
            .unwrap();
            out.extend_from_slice(&body);
            out.extend_from_slice(&tag);
        }
        out
    }

    fn seal_in(
        batch: usize,
        prefix: [u8; PREFIX_LEN],
        plain: &[u8],
        step: usize,
    ) -> (Vec<u8>, Summary) {
        let (fk, obj) = (key(FileKey::from_bytes, 8), seq::<OBJ_LEN>(60));
        let mut out = Vec::new();
        let mut w = ContentWriter::build(&mut out, &fk, &obj, prefix, batch).unwrap();
        for piece in plain.chunks(step.max(1)) {
            w.write_all(piece).unwrap();
        }
        let s = w.finish().unwrap();
        (out, s)
    }

    #[test]
    fn batched_sealing_writes_the_same_bytes_as_one_chunk_at_a_time_and_both_readers_open_both() {
        let (fk, obj) = (key(FileKey::from_bytes, 8), seq::<OBJ_LEN>(60));
        let prefix = seq::<PREFIX_LEN>(90);
        let sizes = [
            0,
            1,
            CHUNK - 1,
            CHUNK,
            CHUNK + 1,
            BATCH * CHUNK - 1,
            BATCH * CHUNK,
            BATCH * CHUNK + 1,
            2 * BATCH * CHUNK + 5,
        ];
        for len in sizes {
            let mut plain = vec![0u8; len];
            stream(b"batched", len as u64)
                .read_exact(&mut plain)
                .unwrap();
            let want = reference_seal(&fk, &obj, &prefix, &plain);
            let (one, s1) = seal_in(1, prefix, &plain, 8 << 10);
            let (many, sn) = seal_in(BATCH, prefix, &plain, 1 << 20);
            let (odd, so) = seal_in(BATCH, prefix, &plain, 300_007);
            assert!(one == want, "one chunk at a time, {len}");
            assert!(many == want, "a batch at a time, {len}");
            assert!(odd == want, "odd writes, {len}");
            assert_eq!(s1, sn);
            assert_eq!(s1, so);
            assert_eq!(s1.ciphertext_blake3, *blake3::hash(&want).as_bytes());
            assert_eq!(s1.plaintext_blake3, *blake3::hash(&plain).as_bytes());
            for batched in [false, true] {
                let mut r = if batched {
                    ContentReader::batched(want.as_slice(), &fk, &obj).unwrap()
                } else {
                    ContentReader::new(want.as_slice(), &fk, &obj).unwrap()
                };
                let mut back = Vec::new();
                r.read_to_end(&mut back).unwrap();
                assert!(back == plain, "{len} batched={batched}");
                assert_eq!(r.finish().unwrap(), s1);
            }
        }
    }

    #[test]
    fn a_batched_reader_holds_one_batch_and_refuses_tampering_anywhere_in_it() {
        let (fk, obj, ct, spans) = three_chunks();
        let mut r = ContentReader::batched(ct.as_slice(), &fk, &obj).unwrap();
        let mut small = [0u8; 7_000];
        while r.read(&mut small).unwrap() > 0 {
            assert!(r.buf.capacity() <= BATCH * CHUNK_CT);
        }
        r.finish().unwrap();
        for s in &spans {
            for at in [s.start, s.end - TAG_LEN - 1, s.end - 1] {
                let mut t = ct.clone();
                t[at] ^= 0x40;
                let mut r = ContentReader::batched(t.as_slice(), &fk, &obj).unwrap();
                let mut out = Vec::new();
                assert!(r.read_to_end(&mut out).is_err(), "chunk byte {at}");
                assert!(out.is_empty(), "no plaintext of a batch that failed");
            }
        }
        let cut = &ct[..spans[2].start];
        let mut r = ContentReader::batched(cut, &fk, &obj).unwrap();
        assert!(
            r.read_to_end(&mut Vec::new()).is_err(),
            "truncated at a chunk"
        );
        let more = [&ct[..], &[0]].concat();
        let mut r = ContentReader::batched(more.as_slice(), &fk, &obj).unwrap();
        assert!(r.read_to_end(&mut Vec::new()).is_err(), "trailing data");
    }

    #[test]
    fn ranges_open_single_chunks() {
        let (fk, obj) = (FileKey::generate().unwrap(), new_obj_id().unwrap());
        let len = 2 * CHUNK + 100;
        let plain: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        let (ct, _) = seal(&fk, &obj, &plain);
        let o = ChunkOpener::new(&fk, &obj, &ct[..HEADER_LEN]).unwrap();
        let n = chunk_count(len as u64);
        assert_eq!(n, 3);
        for i in 0..n {
            let span = chunk_span(len as u64, i).unwrap();
            let mut c = ct[span.start as usize..span.end as usize].to_vec();
            let k = o.open(i, i + 1 == n, &mut c).unwrap();
            let from = i as usize * CHUNK;
            assert_eq!(&c[..k], &plain[from..from + k]);
        }
        assert_eq!(chunk_span(len as u64, 3), None);
        assert_eq!(chunk_span(len as u64, 2).unwrap().end, ct.len() as u64);
        let off = CHUNK as u64 + 5;
        let (i, at) = locate(off).unwrap();
        assert_eq!(i, 1);
        assert_eq!(at, (HEADER_LEN + CHUNK_CT + 5) as u64);
        assert!(locate(MAX_PLAIN).is_none());
    }

    fn three_chunks() -> (FileKey, [u8; OBJ_LEN], Vec<u8>, Vec<Range<usize>>) {
        let (fk, obj) = (FileKey::generate().unwrap(), new_obj_id().unwrap());
        let len = 2 * CHUNK as u64 + 5;
        let mut ct = Vec::new();
        let mut w = ContentWriter::new(&mut ct, &fk, &obj).unwrap();
        io::copy(&mut stream(b"three", len), &mut w).unwrap();
        w.finish().unwrap();
        let spans = (0..3)
            .map(|i| {
                let s = chunk_span(len, i).unwrap();
                s.start as usize..s.end as usize
            })
            .collect();
        (fk, obj, ct, spans)
    }

    #[test]
    fn content_rejects_flipped_headers_and_tags() {
        let (fk, obj, ct, spans) = three_chunks();
        assert!(open(&fk, &obj, &ct).is_ok());
        for i in 0..HEADER_LEN {
            let mut t = ct.clone();
            t[i] ^= 0x04;
            assert!(open(&fk, &obj, &t).is_err(), "header byte {i}");
        }
        for s in &spans {
            for at in [
                s.start,
                s.start + 1,
                s.end - TAG_LEN - 1,
                s.end - TAG_LEN,
                s.end - 1,
            ] {
                let mut t = ct.clone();
                t[at] ^= 0x40;
                assert!(open(&fk, &obj, &t).is_err(), "chunk byte {at}");
            }
        }
    }

    #[test]
    fn content_detects_truncation_reordering_duplication_and_foreign_chunks() {
        let (fk, obj, ct, s) = three_chunks();
        let h = &ct[..HEADER_LEN];
        let c = |i: usize| &ct[s[i].clone()];
        let build = |parts: &[&[u8]]| [&[h][..], parts].concat().concat();
        // truncation at each chunk boundary, the header alone, and mid-chunk
        assert!(open(&fk, &obj, &build(&[c(0), c(1)])).is_err());
        assert!(open(&fk, &obj, &build(&[c(0)])).is_err());
        assert!(open(&fk, &obj, h).is_err());
        assert!(open(&fk, &obj, &ct[..HEADER_LEN + 10]).is_err());
        assert!(open(&fk, &obj, &ct[..ct.len() - 1]).is_err());
        assert!(open(&fk, &obj, &[&ct[..], &[0]].concat()).is_err());
        // reordered and duplicated chunks
        assert!(open(&fk, &obj, &build(&[c(1), c(0), c(2)])).is_err());
        assert!(open(&fk, &obj, &build(&[c(0), c(0), c(2)])).is_err());
        assert!(open(&fk, &obj, &build(&[c(0), c(0), c(1), c(2)])).is_err());
        assert!(open(&fk, &obj, &build(&[c(0), c(1), c(2), c(2)])).is_err());
        // a chunk opened as part of another object
        let mut other = obj;
        other[0] ^= 1;
        assert!(open(&fk, &other, &ct).is_err());
        let o = ChunkOpener::new(&fk, &other, h).unwrap();
        assert!(o.open(0, false, &mut c(0).to_vec()).is_err());
        let o = ChunkOpener::new(&fk, &obj, h).unwrap();
        assert!(o.open(0, true, &mut c(0).to_vec()).is_err());
        assert!(o.open(1, false, &mut c(0).to_vec()).is_err());
        assert!(o.open(0, false, &mut c(0).to_vec()).is_ok());
        // a chunk spliced in from another file with its own key
        let (fk2, obj2, ct2, s2) = three_chunks();
        assert!(open(&fk2, &obj2, &ct2).is_ok());
        assert!(open(&fk, &obj, &build(&[c(0), &ct2[s2[1].clone()], c(2)])).is_err());
        assert!(open(&FileKey::generate().unwrap(), &obj, &ct).is_err());
    }

    #[test]
    fn content_refuses_more_than_the_maximum_size() {
        let fk = FileKey::generate().unwrap();
        let mut w = ContentWriter::new(io::sink(), &fk, &seq(1)).unwrap();
        w.plain_len = MAX_PLAIN - 1;
        let e = w.write(&[1, 2]).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(w.write(&[1]).unwrap(), 1);
        assert!(w.write(&[1]).is_err());
        assert_eq!(ciphertext_len(MAX_PLAIN + 1), None);
        assert_eq!(
            ciphertext_len(MAX_PLAIN),
            Some(HEADER_LEN as u64 + MAX_PLAIN + MAX_CHUNKS * TAG_LEN as u64)
        );
        assert_eq!(chunk_span(MAX_PLAIN + 1, 0), None);
        let o = ChunkOpener::new(&fk, &seq(1), &header(&seq(2))).unwrap();
        let mut c = vec![0u8; TAG_LEN];
        assert!(o.open(MAX_CHUNKS, true, &mut c).is_err());
    }

    #[test]
    fn rotation_rewraps_file_keys_without_touching_content() {
        let (me, a, b) = (ident(1), ident(2), ident(3));
        let first = rotate(&me, &[a.public.clone(), b.public.clone()], PROJECT, 0).unwrap();
        assert_eq!(first.epoch, 1);
        assert_eq!(first.wraps.len(), 3);
        let (fk, obj) = (FileKey::generate().unwrap(), new_obj_id().unwrap());
        let (ct, _) = seal(&fk, &obj, b"payload");
        let w1 = wrap_file_key(&first.key, 1, PROJECT, &obj, &fk).unwrap();

        // b was removed: only a stays, duplicates collapse
        let next = rotate(
            &me,
            &[a.public.clone(), a.public.clone()],
            PROJECT,
            first.epoch,
        )
        .unwrap();
        assert_eq!(next.epoch, 2);
        let ids: Vec<PeerKey> = next.wraps.iter().map(|(k, _)| *k).collect();
        assert_eq!(ids, vec![me.id(), a.id()]);
        let wrap_a = &next.wraps[1].1;
        let (e, pk_a) = unwrap_key(&a, &me.public, PROJECT, wrap_a).unwrap();
        assert_eq!((e, pk_a.expose()), (2, next.key.expose()));
        assert!(unwrap_key(&b, &me.public, PROJECT, wrap_a).is_err());

        let w2 = rewrap_file_key((&first.key, 1), (&next.key, 2), PROJECT, &obj, &w1).unwrap();
        assert_eq!(fk_wrap_epoch(&w2), Some(2));
        let fk2 = unwrap_file_key(&pk_a, 2, PROJECT, &obj, &w2).unwrap();
        assert_eq!(open(&fk2, &obj, &ct).unwrap().0, b"payload");
        assert!(unwrap_file_key(&first.key, 1, PROJECT, &obj, &w2).is_err());
        assert!(rewrap_file_key((&next.key, 1), (&next.key, 2), PROJECT, &obj, &w1).is_err());
        assert!(rotate(&me, &[], PROJECT, u32::MAX).is_err());

        // repair: a holder wraps the current key for a machine that lacks it
        let missing = wrap_for(&a, std::slice::from_ref(&b.public), PROJECT, 2, &pk_a).unwrap();
        let (_, pk_b) = unwrap_key(&b, &a.public, PROJECT, &missing[0].1).unwrap();
        assert_eq!(pk_b.expose(), next.key.expose());
    }
}
