use ml_kem::{
    DecapsulationKey768, EncapsulationKey768, Key, KeyExport, Seed,
    kem::{Decapsulate, Encapsulate},
    ml_kem_768::Ciphertext,
};
use std::io;
use zeroize::{Zeroize, Zeroizing};

pub const X_LEN: usize = 32;
pub const EK_LEN: usize = 1184;
pub const CT_LEN: usize = 1088;
pub const SEED_LEN: usize = 64;
pub const NONCE_LEN: usize = 32;
pub const COMMIT_LEN: usize = 32;
pub const PUB_LEN: usize = X_LEN + EK_LEN;
pub const HELLO_MAX: usize = 512;
pub const CONFIRM_LEN: usize = NONCE_LEN;

pub const CTX_KEY_ID: &str = "proj 2027 machine key id v3";
pub const CTX_COMMIT: &str = "proj 2027 sas commit v3";
pub const CTX_TRANSCRIPT: &str = "proj 2027 kem transcript v3";
pub const CTX_PSK: &str = "proj 2027 hybrid psk v3";
pub const CTX_SAS: &str = "proj 2027 pairing sas v3";

const MODE_XX: u8 = 3;
const MODE_IK: u8 = 4;
const SAS_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

pub type Secret = Zeroizing<[u8; 32]>;

// an ml-kem-768 decapsulation key; the crate wipes its secret parts on drop
pub struct DecapKey(DecapsulationKey768);

impl DecapKey {
    pub fn from_seed(seed: &[u8; SEED_LEN]) -> Self {
        let mut s = Seed::default();
        s.copy_from_slice(seed);
        let k = DecapsulationKey768::from_seed(s);
        s.as_mut_slice().zeroize();
        Self(k)
    }

    pub fn generate() -> io::Result<(Self, Zeroizing<[u8; SEED_LEN]>)> {
        let mut seed = Zeroizing::new([0u8; SEED_LEN]);
        getrandom::fill(&mut seed[..])
            .map_err(|_| io::Error::other("system random source failed"))?;
        Ok((Self::from_seed(&seed), seed))
    }

    pub fn public(&self) -> Box<[u8; EK_LEN]> {
        let ek = self.0.encapsulation_key().to_bytes();
        let mut out = Box::new([0u8; EK_LEN]);
        out.copy_from_slice(ek.as_slice());
        out
    }

    // implicit rejection: a tampered ciphertext yields an unrelated key, never an error
    pub fn decap(&self, ct: &[u8; CT_LEN]) -> Secret {
        let ct = Ciphertext::from(*ct);
        let mut k = self.0.decapsulate(&ct);
        let mut out = Zeroizing::new([0u8; 32]);
        out.copy_from_slice(k.as_slice());
        k.as_mut_slice().zeroize();
        out
    }
}

// an encapsulation key that passed the fips 203 type and modulus checks
pub struct EncapKey(EncapsulationKey768);

impl EncapKey {
    pub fn parse(b: &[u8]) -> Option<Self> {
        if b.len() != EK_LEN {
            return None;
        }
        let k = Key::<EncapsulationKey768>::try_from(b).ok()?;
        EncapsulationKey768::new(&k).ok().map(Self)
    }

    pub fn encap(&self) -> (Box<[u8; CT_LEN]>, Secret) {
        let (ct, mut k) = self.0.encapsulate();
        let mut c = Box::new([0u8; CT_LEN]);
        c.copy_from_slice(ct.as_slice());
        let mut out = Zeroizing::new([0u8; 32]);
        out.copy_from_slice(k.as_slice());
        k.as_mut_slice().zeroize();
        (c, out)
    }
}

fn derive(ctx: &str, parts: &[&[u8]]) -> blake3::Hash {
    let mut h = blake3::Hasher::new_derive_key(ctx);
    for p in parts {
        h.update(p);
    }
    h.finalize()
}

fn h(b: &[u8]) -> [u8; 32] {
    *blake3::hash(b).as_bytes()
}

pub fn key_id(x: &[u8; X_LEN], kem: &[u8; EK_LEN]) -> [u8; 32] {
    *derive(CTX_KEY_ID, &[x, kem]).as_bytes()
}

fn commit_hash(
    n_i: &[u8; NONCE_LEN],
    x_i: &[u8; X_LEN],
    kem_i: &[u8; EK_LEN],
    hello_i: &[u8],
) -> blake3::Hash {
    derive(CTX_COMMIT, &[n_i, x_i, kem_i, hello_i])
}

pub fn commit(
    n_i: &[u8; NONCE_LEN],
    x_i: &[u8; X_LEN],
    kem_i: &[u8; EK_LEN],
    hello_i: &[u8],
) -> [u8; COMMIT_LEN] {
    *commit_hash(n_i, x_i, kem_i, hello_i).as_bytes()
}

// blake3::Hash equality is constant time
pub fn commit_ok(
    c: &[u8; COMMIT_LEN],
    n_i: &[u8; NONCE_LEN],
    x_i: &[u8; X_LEN],
    kem_i: &[u8; EK_LEN],
    hello_i: &[u8],
) -> bool {
    blake3::Hash::from_bytes(*c) == commit_hash(n_i, x_i, kem_i, hello_i)
}

pub fn transcript_xx(ek_e: &[u8; EK_LEN], ct_e: &[u8; CT_LEN], kem_r: &[u8; EK_LEN]) -> [u8; 32] {
    *derive(CTX_TRANSCRIPT, &[&[MODE_XX], &h(ek_e), ct_e, &h(kem_r)]).as_bytes()
}

pub fn psk_xx(k_e: &[u8; 32], t: &[u8; 32]) -> Secret {
    Zeroizing::new(*derive(CTX_PSK, &[&[MODE_XX], k_e, t]).as_bytes())
}

pub fn transcript_ik(
    kem_r: &[u8; EK_LEN],
    kem_i: &[u8; EK_LEN],
    ek_e: &[u8; EK_LEN],
    ct_sr: &[u8; CT_LEN],
    ct_e: &[u8; CT_LEN],
    ct_si: &[u8; CT_LEN],
) -> [u8; 32] {
    *derive(
        CTX_TRANSCRIPT,
        &[
            &[MODE_IK],
            &h(kem_r),
            &h(kem_i),
            &h(ek_e),
            ct_sr,
            ct_e,
            ct_si,
        ],
    )
    .as_bytes()
}

pub fn psk_ik(k_e: &[u8; 32], k_sr: &[u8; 32], k_si: &[u8; 32], t: &[u8; 32]) -> Secret {
    Zeroizing::new(*derive(CTX_PSK, &[&[MODE_IK], k_e, k_sr, k_si, t]).as_bytes())
}

// crockford base32 of the first 40 bits
pub fn sas(h_final: &[u8; 32], n_i: &[u8; NONCE_LEN], n_r: &[u8; NONCE_LEN]) -> [u8; 8] {
    let k = derive(CTX_SAS, &[h_final, n_i, n_r]);
    let k = k.as_bytes();
    let mut v = u64::from_be_bytes([0, 0, 0, k[0], k[1], k[2], k[3], k[4]]);
    let mut out = [0u8; 8];
    for c in out.iter_mut().rev() {
        *c = SAS_ALPHABET[(v & 31) as usize];
        v >>= 5;
    }
    out
}

pub fn nonce() -> io::Result<[u8; NONCE_LEN]> {
    let mut n = [0u8; NONCE_LEN];
    getrandom::fill(&mut n).map_err(|_| io::Error::other("system random source failed"))?;
    Ok(n)
}

struct Cut<'a>(&'a [u8]);

impl<'a> Cut<'a> {
    fn take<const N: usize>(&mut self) -> Option<&'a [u8; N]> {
        let (a, rest) = self.0.split_first_chunk::<N>()?;
        self.0 = rest;
        Some(a)
    }

    fn end(self) -> Option<()> {
        self.0.is_empty().then_some(())
    }

    fn hello(self) -> Option<&'a [u8]> {
        (!self.0.is_empty() && self.0.len() <= HELLO_MAX).then_some(self.0)
    }
}

fn join(parts: &[&[u8]]) -> Vec<u8> {
    let mut v = Vec::with_capacity(parts.iter().map(|p| p.len()).sum());
    for p in parts {
        v.extend_from_slice(p);
    }
    v
}

// xx message 1, sent before any key exists: ek_e || C
pub struct XxInit<'a> {
    pub ek: &'a [u8; EK_LEN],
    pub commit: &'a [u8; COMMIT_LEN],
}

impl<'a> XxInit<'a> {
    pub const LEN: usize = EK_LEN + COMMIT_LEN;

    pub fn encode(&self) -> Vec<u8> {
        join(&[self.ek, self.commit])
    }

    pub fn decode(b: &'a [u8]) -> Option<Self> {
        let mut c = Cut(b);
        let (ek, commit) = (c.take()?, c.take()?);
        c.end()?;
        Some(Self { ek, commit })
    }
}

// xx message 2: ct_e || kem_R || n_R || hello_R
pub struct XxResp<'a> {
    pub ct: &'a [u8; CT_LEN],
    pub kem: &'a [u8; EK_LEN],
    pub nonce: &'a [u8; NONCE_LEN],
    pub hello: &'a [u8],
}

impl<'a> XxResp<'a> {
    pub fn encode(&self) -> Vec<u8> {
        join(&[self.ct, self.kem, self.nonce, self.hello])
    }

    pub fn decode(b: &'a [u8]) -> Option<Self> {
        let mut c = Cut(b);
        let (ct, kem, nonce) = (c.take()?, c.take()?, c.take()?);
        Some(Self {
            ct,
            kem,
            nonce,
            hello: c.hello()?,
        })
    }
}

// xx message 3: kem_I || n_I || hello_I
pub struct XxFinal<'a> {
    pub kem: &'a [u8; EK_LEN],
    pub nonce: &'a [u8; NONCE_LEN],
    pub hello: &'a [u8],
}

impl<'a> XxFinal<'a> {
    pub fn encode(&self) -> Vec<u8> {
        join(&[self.kem, self.nonce, self.hello])
    }

    pub fn decode(b: &'a [u8]) -> Option<Self> {
        let mut c = Cut(b);
        let (kem, nonce) = (c.take()?, c.take()?);
        Some(Self {
            kem,
            nonce,
            hello: c.hello()?,
        })
    }
}

// ik message 1: kem_I || ek_e || ct_sR || C || hello_I
pub struct IkInit<'a> {
    pub kem: &'a [u8; EK_LEN],
    pub ek: &'a [u8; EK_LEN],
    pub ct_sr: &'a [u8; CT_LEN],
    pub commit: &'a [u8; COMMIT_LEN],
    pub hello: &'a [u8],
}

impl<'a> IkInit<'a> {
    pub fn encode(&self) -> Vec<u8> {
        join(&[self.kem, self.ek, self.ct_sr, self.commit, self.hello])
    }

    pub fn decode(b: &'a [u8]) -> Option<Self> {
        let mut c = Cut(b);
        let (kem, ek, ct_sr, commit) = (c.take()?, c.take()?, c.take()?, c.take()?);
        Some(Self {
            kem,
            ek,
            ct_sr,
            commit,
            hello: c.hello()?,
        })
    }
}

// the cleartext head of ik message 2, needed before the psk token can be processed: ct_e || ct_sI
pub struct IkPrefix<'a> {
    pub ct_e: &'a [u8; CT_LEN],
    pub ct_si: &'a [u8; CT_LEN],
}

impl<'a> IkPrefix<'a> {
    pub const LEN: usize = 2 * CT_LEN;

    pub fn encode(&self) -> Vec<u8> {
        join(&[self.ct_e, self.ct_si])
    }

    // the prefix and the noise message behind it
    pub fn split(b: &'a [u8]) -> Option<(Self, &'a [u8])> {
        let mut c = Cut(b);
        let (ct_e, ct_si) = (c.take()?, c.take()?);
        (!c.0.is_empty()).then_some((Self { ct_e, ct_si }, c.0))
    }
}

// ik message 2 payload: n_R || hello_R
pub struct IkResp<'a> {
    pub nonce: &'a [u8; NONCE_LEN],
    pub hello: &'a [u8],
}

impl<'a> IkResp<'a> {
    pub fn encode(&self) -> Vec<u8> {
        join(&[self.nonce, self.hello])
    }

    pub fn decode(b: &'a [u8]) -> Option<Self> {
        let mut c = Cut(b);
        let nonce = c.take()?;
        Some(Self {
            nonce,
            hello: c.hello()?,
        })
    }
}

// ik message 3, sealed at transport nonce 0: n_I
pub fn decode_confirm(b: &[u8]) -> Option<&[u8; CONFIRM_LEN]> {
    let mut c = Cut(b);
    let n = c.take()?;
    c.end()?;
    Some(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::trust::hex;
    use ml_kem::B32;

    fn seq<const N: usize>(start: u8) -> [u8; N] {
        let mut a = [0u8; N];
        for (i, b) in a.iter_mut().enumerate() {
            *b = start.wrapping_add(i as u8);
        }
        a
    }

    fn flat(parts: &[&[u8]]) -> Vec<u8> {
        parts.concat()
    }

    #[test]
    fn mlkem768_known_answer_from_seed_and_fixed_message() {
        let dk = DecapKey::from_seed(&seq::<SEED_LEN>(0));
        let ek = dk.public();
        assert_eq!(
            hex(blake3::hash(&ek[..]).as_bytes()),
            "cc4b207d7b69fc89154fcfc6f0b96f989939873391969bc1fe2eea03e6f389aa"
        );
        let enc = EncapsulationKey768::new(&Key::<EncapsulationKey768>::try_from(&ek[..]).unwrap())
            .unwrap();
        let m = B32::from(seq::<32>(0x80));
        let (ct, k) = enc.encapsulate_deterministic(&m);
        assert_eq!(
            hex(blake3::hash(ct.as_slice()).as_bytes()),
            "dfb09e4ae37e2ed4fd4a63fed8f53765dc6752df73c87ce8d7090226801b41a8"
        );
        assert_eq!(
            hex(k.as_slice()),
            "ef91db44b6cd5b2c50f483481a3d6e2a08cc149764fcb8dc568851332da45ed9"
        );
        let mut c = [0u8; CT_LEN];
        c.copy_from_slice(ct.as_slice());
        assert_eq!(&dk.decap(&c)[..], k.as_slice());
        c[0] ^= 1;
        assert_ne!(&dk.decap(&c)[..], k.as_slice());
    }

    #[test]
    fn encap_decap_round_trip_and_key_validation() {
        let (dk, seed) = DecapKey::generate().unwrap();
        assert_eq!(DecapKey::from_seed(&seed).public(), dk.public());
        let ek = EncapKey::parse(&dk.public()[..]).unwrap();
        let (ct, k) = ek.encap();
        assert_eq!(*dk.decap(&ct), *k);
        assert!(EncapKey::parse(&dk.public()[..EK_LEN - 1]).is_none());
        assert!(EncapKey::parse(&[0u8; EK_LEN + 1]).is_none());
        // a coefficient of 0xfff is above the modulus and fails the fips 203 check
        let mut bad = *dk.public();
        bad[0] = 0xff;
        bad[1] |= 0x0f;
        assert!(EncapKey::parse(&bad).is_none());
    }

    #[test]
    fn key_id_known_answer() {
        let (x, kem) = (seq::<32>(1), seq::<EK_LEN>(2));
        let id = key_id(&x, &kem);
        assert_eq!(
            &id,
            blake3::derive_key(CTX_KEY_ID, &flat(&[&x, &kem])).as_slice()
        );
        assert_eq!(
            hex(&id),
            "6ce090fb23c69553dc918e5e62d841ede8f9684ede40f4e2800aec1cd86e0d72"
        );
        let mut other = kem;
        other[EK_LEN - 1] ^= 1;
        assert_ne!(key_id(&x, &other), id);
    }

    #[test]
    fn commitment_known_answer_and_check() {
        let (n, x, kem) = (seq::<32>(3), seq::<32>(4), seq::<EK_LEN>(5));
        let c = commit(&n, &x, &kem, b"hello");
        assert_eq!(
            &c,
            blake3::derive_key(CTX_COMMIT, &flat(&[&n, &x, &kem, b"hello"])).as_slice()
        );
        assert_eq!(
            hex(&c),
            "af4c5dd1fca232ee742a23c171a60d28c467ffdeed106c46b95ca8b4ae8c9065"
        );
        assert!(commit_ok(&c, &n, &x, &kem, b"hello"));
        assert!(!commit_ok(&c, &n, &x, &kem, b"hellp"));
        let mut n2 = n;
        n2[0] ^= 1;
        assert!(!commit_ok(&c, &n2, &x, &kem, b"hello"));
        let mut c2 = c;
        c2[31] ^= 0x80;
        assert!(!commit_ok(&c2, &n, &x, &kem, b"hello"));
    }

    #[test]
    fn transcript_and_psk_known_answers() {
        let (ek, ct, kem_r, kem_i) = (
            seq::<EK_LEN>(6),
            seq::<CT_LEN>(7),
            seq::<EK_LEN>(8),
            seq::<EK_LEN>(9),
        );
        let (ct_sr, ct_si) = (seq::<CT_LEN>(10), seq::<CT_LEN>(11));
        let (k_e, k_sr, k_si) = (seq::<32>(12), seq::<32>(13), seq::<32>(14));
        let hb = |b: &[u8]| *blake3::hash(b).as_bytes();

        let t = transcript_xx(&ek, &ct, &kem_r);
        assert_eq!(
            &t,
            blake3::derive_key(CTX_TRANSCRIPT, &flat(&[&[3], &hb(&ek), &ct, &hb(&kem_r)]))
                .as_slice()
        );
        assert_eq!(
            hex(&t),
            "e60c06ba3353360e4e088e8f75b893b86cb295111d11fa2dc943707ef142bcee"
        );
        let p = psk_xx(&k_e, &t);
        assert_eq!(
            &p[..],
            blake3::derive_key(CTX_PSK, &flat(&[&[3], &k_e, &t])).as_slice()
        );
        assert_eq!(
            hex(&p[..]),
            "0ce9cf062edaa52d5ab30066cfb5cda4687cbc17e82d96a9f1a076e8e051cd1a"
        );

        let t = transcript_ik(&kem_r, &kem_i, &ek, &ct_sr, &ct, &ct_si);
        assert_eq!(
            &t,
            blake3::derive_key(
                CTX_TRANSCRIPT,
                &flat(&[
                    &[4],
                    &hb(&kem_r),
                    &hb(&kem_i),
                    &hb(&ek),
                    &ct_sr,
                    &ct,
                    &ct_si
                ])
            )
            .as_slice()
        );
        assert_eq!(
            hex(&t),
            "0590d35a190279570749732ef6ac00c6483146ef054c43775c37ac077b3c128f"
        );
        let p = psk_ik(&k_e, &k_sr, &k_si, &t);
        assert_eq!(
            &p[..],
            blake3::derive_key(CTX_PSK, &flat(&[&[4], &k_e, &k_sr, &k_si, &t])).as_slice()
        );
        assert_eq!(
            hex(&p[..]),
            "3930bdb196f9f5ac29c4a9125b68d84f47902daf6b9515048e286800b61ea560"
        );
        assert_ne!(*psk_ik(&k_e, &k_si, &k_sr, &t), *p);
    }

    fn sas_bits(code: &[u8; 8]) -> u64 {
        code.iter().fold(0u64, |acc, c| {
            (acc << 5) | SAS_ALPHABET.iter().position(|a| a == c).unwrap() as u64
        })
    }

    #[test]
    fn sas_known_answer_encodes_first_40_bits() {
        let (hf, ni, nr) = (seq::<32>(15), seq::<32>(16), seq::<32>(17));
        let code = sas(&hf, &ni, &nr);
        assert_eq!(&code, b"CP6JKJA8");
        let k = blake3::derive_key(CTX_SAS, &flat(&[&hf, &ni, &nr]));
        assert_ne!(&k, blake3::hash(&flat(&[&hf, &ni, &nr])).as_bytes());
        let want = u64::from_be_bytes([0, 0, 0, k[0], k[1], k[2], k[3], k[4]]);
        assert_eq!(sas_bits(&code), want);
        for h in [[0u8; 32], [0xa5; 32]] {
            let c = sas(&h, &ni, &nr);
            assert_eq!(c, sas(&h, &ni, &nr));
            assert!(c.iter().all(|b| SAS_ALPHABET.contains(b)));
        }
        assert_ne!(sas(&hf, &nr, &ni), code);
        assert_ne!(sas(&hf, &ni, &ni), code);
    }

    #[test]
    fn payload_codecs_split_in_fixed_order_with_exact_lengths() {
        let (ek, kem, c, n) = (
            seq::<EK_LEN>(1),
            seq::<EK_LEN>(2),
            seq::<32>(3),
            seq::<32>(4),
        );
        let (ct, ct2) = (seq::<CT_LEN>(5), seq::<CT_LEN>(6));

        let m1 = XxInit {
            ek: &ek,
            commit: &c,
        }
        .encode();
        assert_eq!(m1.len(), XxInit::LEN);
        let d = XxInit::decode(&m1).unwrap();
        assert_eq!((d.ek, d.commit), (&ek, &c));
        assert!(XxInit::decode(&m1[..m1.len() - 1]).is_none());
        assert!(XxInit::decode(&[m1.as_slice(), &[0]].concat()).is_none());

        let m2 = XxResp {
            ct: &ct,
            kem: &kem,
            nonce: &n,
            hello: b"hi",
        }
        .encode();
        let d = XxResp::decode(&m2).unwrap();
        assert_eq!((d.ct, d.kem, d.nonce, d.hello), (&ct, &kem, &n, &b"hi"[..]));
        assert!(XxResp::decode(&m2[..CT_LEN + EK_LEN + NONCE_LEN]).is_none());

        let m3 = XxFinal {
            kem: &kem,
            nonce: &n,
            hello: b"g",
        }
        .encode();
        let d = XxFinal::decode(&m3).unwrap();
        assert_eq!((d.kem, d.nonce, d.hello), (&kem, &n, &b"g"[..]));
        assert!(XxFinal::decode(&m3[..EK_LEN + NONCE_LEN]).is_none());
        let long = vec![1u8; HELLO_MAX + 1];
        let m3 = XxFinal {
            kem: &kem,
            nonce: &n,
            hello: &long,
        }
        .encode();
        assert!(XxFinal::decode(&m3).is_none());

        let i1 = IkInit {
            kem: &kem,
            ek: &ek,
            ct_sr: &ct,
            commit: &c,
            hello: b"g",
        }
        .encode();
        let d = IkInit::decode(&i1).unwrap();
        assert_eq!((d.kem, d.ek, d.ct_sr, d.commit), (&kem, &ek, &ct, &c));
        assert!(IkInit::decode(&i1[..i1.len() - 1]).is_none());

        let mut i2 = IkPrefix {
            ct_e: &ct,
            ct_si: &ct2,
        }
        .encode();
        assert_eq!(i2.len(), IkPrefix::LEN);
        assert!(IkPrefix::split(&i2).is_none());
        i2.extend_from_slice(b"noise");
        let (p, rest) = IkPrefix::split(&i2).unwrap();
        assert_eq!((p.ct_e, p.ct_si, rest), (&ct, &ct2, &b"noise"[..]));

        let r = IkResp {
            nonce: &n,
            hello: b"h",
        }
        .encode();
        let d = IkResp::decode(&r).unwrap();
        assert_eq!((d.nonce, d.hello), (&n, &b"h"[..]));
        assert!(IkResp::decode(&n).is_none());

        assert_eq!(decode_confirm(&n), Some(&n));
        assert!(decode_confirm(&n[..31]).is_none());
        assert!(decode_confirm(&[n.as_slice(), &[0]].concat()).is_none());
    }
}
