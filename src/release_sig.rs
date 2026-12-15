// release signatures: the manifest of a release is signed with ed25519 and ml-dsa-65 together, both must verify
use base64::{Engine, engine::general_purpose::STANDARD};
use ml_dsa::{MlDsa65, VerifyingKey};
use ring::signature::{ED25519, UnparsedPublicKey};

pub const MANIFEST: &str = "SHA256SUMS";
pub const SIGNATURE: &str = "SHA256SUMS.sig";

const HEADER: &str = "proj-sig-v1";
const CONTEXT: &[u8] = b"proj-release-v1";
pub const ED_PUBLIC: usize = 32;
pub const ED_SIGNATURE: usize = 64;
pub const PQ_PUBLIC: usize = 1952;
pub const PQ_SIGNATURE: usize = 3309;

// one trusted signer: a line "ed25519:<base64> mldsa65:<base64>" in release-keys.txt, newest first
pub struct Signer {
    ed: [u8; ED_PUBLIC],
    pq: Vec<u8>,
}

pub struct Parts {
    pub ed: Vec<u8>,
    pub pq: Vec<u8>,
}

// the exact bytes both signatures cover: the tag binds the manifest to one release so an old one cannot be replayed
pub fn message(tag: &str, manifest: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(manifest.len() + tag.len() + 2);
    out.extend_from_slice(tag.as_bytes());
    out.push(b'\n');
    out.extend_from_slice(manifest);
    out
}

pub fn context() -> &'static [u8] {
    CONTEXT
}

pub fn encode(parts: &Parts) -> String {
    format!(
        "{HEADER}\ned25519 {}\nmldsa65 {}\n",
        STANDARD.encode(&parts.ed),
        STANDARD.encode(&parts.pq)
    )
}

pub fn decode(text: &str) -> Result<Parts, String> {
    let bad = || "malformed release signature".to_owned();
    let mut lines = text.lines();
    if lines.next() != Some(HEADER) {
        return Err(bad());
    }
    let mut field = |name: &str, len: usize| -> Result<Vec<u8>, String> {
        let line = lines.next().ok_or_else(bad)?;
        let value = line
            .strip_prefix(name)
            .and_then(|r| r.strip_prefix(' '))
            .ok_or_else(bad)?;
        let bytes = STANDARD.decode(value).map_err(|_| bad())?;
        if bytes.len() != len {
            return Err(bad());
        }
        Ok(bytes)
    };
    let ed = field("ed25519", ED_SIGNATURE)?;
    let pq = field("mldsa65", PQ_SIGNATURE)?;
    if lines.next().is_some() {
        return Err(bad());
    }
    Ok(Parts { ed, pq })
}

pub fn parse_signers(text: &str) -> Result<Vec<Signer>, String> {
    let bad = || "malformed release key list".to_owned();
    let mut out = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let mut fields = line.split_whitespace();
        let ed = fields
            .next()
            .and_then(|f| f.strip_prefix("ed25519:"))
            .ok_or_else(bad)?;
        let pq = fields
            .next()
            .and_then(|f| f.strip_prefix("mldsa65:"))
            .ok_or_else(bad)?;
        if fields.next().is_some() {
            return Err(bad());
        }
        let ed: [u8; ED_PUBLIC] = STANDARD
            .decode(ed)
            .map_err(|_| bad())?
            .try_into()
            .map_err(|_| bad())?;
        let pq = STANDARD.decode(pq).map_err(|_| bad())?;
        if pq.len() != PQ_PUBLIC {
            return Err(bad());
        }
        out.push(Signer { ed, pq });
    }
    if out.is_empty() {
        return Err(bad());
    }
    Ok(out)
}

pub fn trusted() -> Vec<Signer> {
    parse_signers(include_str!("../release-keys.txt"))
        .expect("release-keys.txt is checked by a test")
}

impl Signer {
    fn verifies(&self, msg: &[u8], parts: &Parts) -> bool {
        if UnparsedPublicKey::new(&ED25519, &self.ed)
            .verify(msg, &parts.ed)
            .is_err()
        {
            return false;
        }
        let Ok(encoded) = self.pq.as_slice().try_into() else {
            return false;
        };
        let key = VerifyingKey::<MlDsa65>::decode(encoded);
        let Ok(sig) = parts.pq.as_slice().try_into() else {
            return false;
        };
        let Some(sig) = ml_dsa::Signature::<MlDsa65>::decode(sig) else {
            return false;
        };
        key.verify_with_context(msg, CONTEXT, &sig)
    }
}

pub fn verify_with(
    signers: &[Signer],
    tag: &str,
    manifest: &[u8],
    signature: &str,
) -> Result<(), String> {
    let parts = decode(signature)?;
    let msg = message(tag, manifest);
    if signers.iter().any(|s| s.verifies(&msg, &parts)) {
        Ok(())
    } else {
        Err(format!(
            "the release signature for {tag} does not match a trusted proj release key"
        ))
    }
}

pub fn verify(tag: &str, manifest: &[u8], signature: &str) -> Result<(), String> {
    verify_with(&trusted(), tag, manifest, signature)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ml_dsa::{Keypair, Seed, SigningKey};
    use ring::signature::{Ed25519KeyPair, KeyPair};

    struct Pair {
        ed: Ed25519KeyPair,
        pq: SigningKey<MlDsa65>,
    }

    fn pair(fill: u8) -> Pair {
        Pair {
            ed: Ed25519KeyPair::from_seed_unchecked(&[fill; 32]).unwrap(),
            pq: SigningKey::<MlDsa65>::from_seed(&Seed::from([fill; 32])),
        }
    }

    fn signer(p: &Pair) -> Signer {
        Signer {
            ed: p.ed.public_key().as_ref().try_into().unwrap(),
            pq: p.pq.verifying_key().encode().to_vec(),
        }
    }

    fn sign(p: &Pair, tag: &str, manifest: &[u8]) -> String {
        let msg = message(tag, manifest);
        let pq =
            p.pq.expanded_key()
                .sign_deterministic(&msg, context())
                .unwrap();
        encode(&Parts {
            ed: p.ed.sign(&msg).as_ref().to_vec(),
            pq: pq.encode().to_vec(),
        })
    }

    const MANIFEST: &[u8] = b"aa  proj-x.tar.gz\n";

    #[test]
    fn the_built_in_keys_parse() {
        assert!(!trusted().is_empty());
    }

    #[test]
    fn a_good_signature_verifies() {
        let p = pair(1);
        let sig = sign(&p, "v1.2.3", MANIFEST);
        assert!(verify_with(&[signer(&p)], "v1.2.3", MANIFEST, &sig).is_ok());
    }

    #[test]
    fn a_rotated_key_list_accepts_either_signer() {
        let (old, new) = (pair(1), pair(2));
        let keys = [signer(&new), signer(&old)];
        for p in [&old, &new] {
            let sig = sign(p, "v1", MANIFEST);
            assert!(verify_with(&keys, "v1", MANIFEST, &sig).is_ok());
        }
    }

    #[test]
    fn another_tag_manifest_or_key_is_refused() {
        let p = pair(1);
        let sig = sign(&p, "v1.2.3", MANIFEST);
        let keys = [signer(&p)];
        assert!(verify_with(&keys, "v1.2.4", MANIFEST, &sig).is_err());
        assert!(verify_with(&keys, "v1.2.3", b"bb  proj-x.tar.gz\n", &sig).is_err());
        assert!(verify_with(&[signer(&pair(2))], "v1.2.3", MANIFEST, &sig).is_err());
    }

    #[test]
    fn both_signatures_are_required() {
        let (a, b) = (pair(1), pair(2));
        let keys = [signer(&a)];
        let msg = message("v1", MANIFEST);
        let good = decode(&sign(&a, "v1", MANIFEST)).unwrap();
        let other = decode(&sign(&b, "v1", MANIFEST)).unwrap();
        let mixed_pq = encode(&Parts {
            ed: good.ed.clone(),
            pq: other.pq.clone(),
        });
        let mixed_ed = encode(&Parts {
            ed: other.ed,
            pq: good.pq,
        });
        assert!(verify_with(&keys, "v1", MANIFEST, &mixed_pq).is_err());
        assert!(verify_with(&keys, "v1", MANIFEST, &mixed_ed).is_err());
        assert!(!msg.is_empty());
    }

    #[test]
    fn malformed_signature_files_are_refused() {
        let p = pair(1);
        let good = sign(&p, "v1", MANIFEST);
        let keys = [signer(&p)];
        let mut cases = vec![
            String::new(),
            "proj-sig-v1\n".to_owned(),
            good.replace("proj-sig-v1", "proj-sig-v2"),
            good.replace("ed25519 ", "ed25519 !"),
            format!("{good}extra\n"),
            good.replace("mldsa65", "mldsa44"),
        ];
        cases.push(good.lines().take(2).collect::<Vec<_>>().join("\n"));
        for text in cases {
            assert!(
                verify_with(&keys, "v1", MANIFEST, &text).is_err(),
                "{text:?}"
            );
        }
    }

    #[test]
    fn key_lists_must_be_well_formed() {
        assert!(parse_signers("").is_err());
        assert!(parse_signers("ed25519:AAAA mldsa65:AAAA\n").is_err());
        assert!(parse_signers("junk\n").is_err());
    }
}
