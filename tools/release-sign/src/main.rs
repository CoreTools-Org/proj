// keygen prints a new secret to stdout and its public line to stderr; sign reads the secret from PROJ_RELEASE_SIGNING_KEY
#[path = "../../../src/release_sig.rs"]
mod release_sig;

use base64::{Engine, engine::general_purpose::STANDARD};
use ml_dsa::{Keypair, MlDsa65, Seed, SigningKey};
use ring::signature::{Ed25519KeyPair, KeyPair};
use std::{env, fs, process::ExitCode};

const SECRET_ENV: &str = "PROJ_RELEASE_SIGNING_KEY";

struct Secret {
    ed: Ed25519KeyPair,
    pq: SigningKey<MlDsa65>,
}

fn secret_from(text: &str) -> Result<Secret, String> {
    let raw = STANDARD
        .decode(text.trim())
        .map_err(|_| "the signing key is not base64".to_owned())?;
    if raw.len() != 64 {
        return Err("the signing key must be 64 bytes".to_owned());
    }
    let (ed, pq) = raw.split_at(32);
    let ed = Ed25519KeyPair::from_seed_unchecked(ed).map_err(|e| e.to_string())?;
    let seed: [u8; 32] = pq.try_into().map_err(|_| "bad seed".to_owned())?;
    Ok(Secret {
        ed,
        pq: SigningKey::<MlDsa65>::from_seed(&Seed::from(seed)),
    })
}

fn secret() -> Result<Secret, String> {
    let text = env::var(SECRET_ENV).map_err(|_| format!("{SECRET_ENV} is not set"))?;
    secret_from(&text)
}

fn public_line(s: &Secret) -> String {
    format!(
        "ed25519:{} mldsa65:{}",
        STANDARD.encode(s.ed.public_key().as_ref()),
        STANDARD.encode(s.pq.verifying_key().encode())
    )
}

fn sign(s: &Secret, tag: &str, manifest: &[u8]) -> Result<String, String> {
    let msg = release_sig::message(tag, manifest);
    let pq =
        s.pq.expanded_key()
            .sign_deterministic(&msg, release_sig::context())
            .map_err(|e| format!("signing failed: {e}"))?;
    Ok(release_sig::encode(&release_sig::Parts {
        ed: s.ed.sign(&msg).as_ref().to_vec(),
        pq: pq.encode().to_vec(),
    }))
}

fn run(args: &[String]) -> Result<(), String> {
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["keygen"] => {
            let mut raw = [0u8; 64];
            getrandom::fill(&mut raw).map_err(|e| e.to_string())?;
            let text = STANDARD.encode(raw);
            eprintln!("{}", public_line(&secret_from(&text)?));
            println!("{text}");
            Ok(())
        }
        ["public"] => {
            println!("{}", public_line(&secret()?));
            Ok(())
        }
        ["sign", tag, manifest] => {
            let manifest = fs::read(manifest).map_err(|e| format!("{manifest}: {e}"))?;
            print!("{}", sign(&secret()?, tag, &manifest)?);
            Ok(())
        }
        ["verify", tag, manifest, signature] => {
            let manifest = fs::read(manifest).map_err(|e| format!("{manifest}: {e}"))?;
            let signature = fs::read_to_string(signature).map_err(|e| format!("{signature}: {e}"))?;
            release_sig::verify(tag, &manifest, &signature)
        }
        _ => Err("usage: release-sign keygen | public | sign <tag> <manifest> | verify <tag> <manifest> <signature>".to_owned()),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("release-sign: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_signature_made_here_verifies_against_the_public_line() {
        let mut raw = [0u8; 64];
        getrandom::fill(&mut raw).unwrap();
        let s = secret_from(&STANDARD.encode(raw)).unwrap();
        let manifest = b"aa  proj-x.tar.gz\n";
        let signature = sign(&s, "v9.9.9", manifest).unwrap();
        let signers = release_sig::parse_signers(&public_line(&s)).unwrap();
        assert!(release_sig::verify_with(&signers, "v9.9.9", manifest, &signature).is_ok());
        assert!(release_sig::verify_with(&signers, "v9.9.8", manifest, &signature).is_err());
    }

    #[test]
    fn a_short_secret_is_refused() {
        assert!(secret_from(&STANDARD.encode([0u8; 63])).is_err());
    }
}
