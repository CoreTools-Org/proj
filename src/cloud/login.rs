// device authorization (RFC 8628) against Better Auth, then machine registration

use crate::{
    cloud::{
        Account, CloudCfg,
        api::{Api, ApiError, MachineSpec, Me, agent},
        require_account,
    },
    config::{self, Dirs},
    crypto::{kem::CT_LEN, trust::Identity},
    settings::Source,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use hmac::{Hmac, KeyInit, Mac};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Sha256;
use std::{env, fmt, io, thread, time::Duration};
use zeroize::Zeroizing;

pub const CLIENT_ID: &str = "proj-cli";
const SLOW_DOWN_STEP: Duration = Duration::from_secs(5);
const POLL_RETRIES: u32 = 3;

fn default_interval() -> u64 {
    5
}

fn default_expiry() -> u64 {
    900
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    #[serde(default)]
    pub verification_uri_complete: Option<String>,
    #[serde(default = "default_expiry")]
    pub expires_in: u64,
    #[serde(default = "default_interval")]
    pub interval: u64,
}

impl DeviceCode {
    // the link to open: pre-filled with the code when the server provides it
    pub fn open_url(&self) -> &str {
        self.verification_uri_complete
            .as_deref()
            .unwrap_or(&self.verification_uri)
    }
}

#[derive(Debug)]
pub enum LoginError {
    Api(ApiError),
    Denied,
    Expired,
    Network(String),
    // the server answered, but not like proj Cloud: a missing sign-in route
    NoEndpoint { path: &'static str, status: u16 },
    // the connection failed (refused, DNS, TLS); carries the transport error
    Unreachable(String),
    // the server refused the credential it was given
    Rejected(String),
    Local(String),
}

impl fmt::Display for LoginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoginError::Api(e) => fmt::Display::fmt(e, f),
            LoginError::Denied => f.write_str("the login was denied in the browser"),
            LoginError::Expired => f.write_str("the login code expired; run `proj login` again"),
            LoginError::NoEndpoint { path, status } => {
                write!(
                    f,
                    "no proj Cloud sign-in endpoint (HTTP {status} from {path})"
                )
            }
            LoginError::Unreachable(m) => write!(f, "cannot reach the server: {m}"),
            LoginError::Network(m) | LoginError::Rejected(m) | LoginError::Local(m) => {
                f.write_str(m)
            }
        }
    }
}

const LOCAL_URL: &str = "http://localhost:3000";

fn source_phrase(s: Source) -> &'static str {
    match s {
        Source::Flag => "the --url flag",
        Source::Env => "the PROJ_CLOUD_URL environment variable",
        Source::Config => "the `server` key of the config file",
        Source::Proj => "a .proj file",
        Source::Default => "the built-in default",
    }
}

// names the url that was used and where it came from; other errors pass through unchanged
pub fn with_origin(e: LoginError, cfg: &CloudCfg, source: Source) -> LoginError {
    let advice = format!(
        "For local development use --url {LOCAL_URL} or set it once with `proj config set server {LOCAL_URL}`"
    );
    let from = source_phrase(source);
    match e {
        LoginError::NoEndpoint { path, status } => LoginError::Network(format!(
            "{} has no proj Cloud sign-in endpoint (HTTP {status} from {path}); the url came from {from}. {advice}",
            cfg.url
        )),
        LoginError::Unreachable(m) => LoginError::Network(format!(
            "cannot reach {} ({m}); the url came from {from}. {advice}",
            cfg.url
        )),
        other => other,
    }
}

impl std::error::Error for LoginError {}

impl From<ApiError> for LoginError {
    fn from(e: ApiError) -> Self {
        LoginError::Api(e)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Poll {
    Token(String),
    Pending,
    SlowDown,
    Denied,
    Expired,
    Failed(String),
}

fn describe(status: u16, v: &Value) -> String {
    let text = ["error_description", "message", "error"]
        .iter()
        .find_map(|k| v.get(*k).and_then(Value::as_str));
    match text {
        Some(t) => format!("login failed (HTTP {status}): {t}"),
        None => format!("login failed (HTTP {status})"),
    }
}

// maps a token endpoint response onto the RFC 8628 poll outcomes
pub fn classify(status: u16, body: &str) -> Poll {
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    if (200..300).contains(&status) {
        return match v.get("access_token").and_then(Value::as_str) {
            Some(t) if !t.is_empty() => Poll::Token(t.to_owned()),
            _ => Poll::Failed("the server returned no access token".into()),
        };
    }
    match v.get("error").and_then(Value::as_str) {
        Some("authorization_pending") => Poll::Pending,
        Some("slow_down") => Poll::SlowDown,
        Some("access_denied") => Poll::Denied,
        Some("expired_token") => Poll::Expired,
        _ => Poll::Failed(describe(status, &v)),
    }
}

// adds 5 s on slow_down, gives up at expires_in; a few transport errors in a row are tolerated
pub fn poll_until(
    dc: &DeviceCode,
    poll: &mut dyn FnMut() -> Result<Poll, LoginError>,
    sleep: &mut dyn FnMut(Duration),
) -> Result<String, LoginError> {
    let mut wait = Duration::from_secs(dc.interval.max(1));
    let limit = Duration::from_secs(dc.expires_in);
    let mut waited = Duration::ZERO;
    let mut failures = 0;
    loop {
        if waited >= limit {
            return Err(LoginError::Expired);
        }
        sleep(wait);
        waited += wait;
        match poll() {
            Err(e) => {
                failures += 1;
                if failures > POLL_RETRIES {
                    return Err(e);
                }
            }
            Ok(p) => {
                failures = 0;
                match p {
                    Poll::Token(t) => return Ok(t),
                    Poll::Pending => {}
                    Poll::SlowDown => wait += SLOW_DOWN_STEP,
                    Poll::Denied => return Err(LoginError::Denied),
                    Poll::Expired => return Err(LoginError::Expired),
                    Poll::Failed(m) => return Err(LoginError::Network(m)),
                }
            }
        }
    }
}

fn post(cfg: &CloudCfg, path: &str, body: &Value) -> Result<(u16, String), LoginError> {
    let url = cfg.endpoint(path);
    let mut resp = agent()
        .post(&url)
        .header("Origin", &cfg.url)
        .send_json(body)
        .map_err(|e| LoginError::Unreachable(e.to_string()))?;
    let status = resp.status().as_u16();
    let text = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| LoginError::Network(format!("reading the response failed: {e}")))?;
    Ok((status, text))
}

pub fn request_code(cfg: &CloudCfg) -> Result<DeviceCode, LoginError> {
    const PATH: &str = "/api/auth/device/code";
    let (status, body) = post(cfg, PATH, &json!({ "client_id": CLIENT_ID }))?;
    if matches!(status, 404 | 405) {
        return Err(LoginError::NoEndpoint { path: PATH, status });
    }
    if !(200..300).contains(&status) {
        let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        return Err(LoginError::Network(describe(status, &v)));
    }
    serde_json::from_str(&body)
        .map_err(|e| LoginError::Network(format!("unexpected device code response: {e}")))
}

fn poll_token(cfg: &CloudCfg, dc: &DeviceCode) -> Result<Poll, LoginError> {
    let (status, body) = post(
        cfg,
        "/api/auth/device/token",
        &json!({
            "grant_type": "urn:ietf:params:oauth:grant-type:device_code",
            "device_code": dc.device_code,
            "client_id": CLIENT_ID,
        }),
    )?;
    Ok(classify(status, &body))
}

// runs the whole flow and returns the short-lived Better Auth session token
pub fn device_login(
    cfg: &CloudCfg,
    show: &mut dyn FnMut(&DeviceCode),
) -> Result<String, LoginError> {
    let dc = request_code(cfg)?;
    show(&dc);
    poll_until(&dc, &mut || poll_token(cfg, &dc), &mut thread::sleep)
}

pub fn machine_spec(id: &Identity, name: Option<&str>) -> Result<MachineSpec, LoginError> {
    let n = config::machine_name(name).map_err(LoginError::Local)?;
    Ok(MachineSpec {
        name: n.as_str().to_owned(),
        os: env::consts::OS.to_owned(),
        arch: env::consts::ARCH.to_owned(),
        noise_key: STANDARD.encode(id.public.x),
        kem_key: STANDARD.encode(&id.public.kem[..]),
        challenge: None,
        proof: None,
    })
}

const PROOF_DOMAIN: &[u8] = b"proj machine registration v2";
const PROOF_KEY_CTX: &str = "proj machine proof key v2";
const CHALLENGE_LEN: usize = 24;

// hmac keyed by both x25519(own secret, server key) and the ml-kem secret the server sent to our kem key,
// over the domain, the challenge and both public keys
pub fn registration_proof(
    id: &Identity,
    challenge_b64: &str,
    server_key_b64: &str,
    kem_ct_b64: &str,
) -> Option<String> {
    let challenge: [u8; CHALLENGE_LEN] = STANDARD
        .decode(challenge_b64.trim())
        .ok()?
        .try_into()
        .ok()?;
    let server = STANDARD.decode(server_key_b64.trim()).ok()?;
    let ct: [u8; CT_LEN] = STANDARD.decode(kem_ct_b64.trim()).ok()?.try_into().ok()?;
    let shared = Zeroizing::new(id.dh(&server)?);
    let k = id.kem().decap(&ct);
    let mut material = Zeroizing::new([0u8; 64]);
    material[..32].copy_from_slice(&shared[..]);
    material[32..].copy_from_slice(&k[..]);
    let mk = Zeroizing::new(blake3::derive_key(PROOF_KEY_CTX, &material[..]));
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(&mk[..]).ok()?;
    mac.update(PROOF_DOMAIN);
    mac.update(&challenge);
    mac.update(&id.public.x);
    mac.update(blake3::hash(&id.public.kem[..]).as_bytes());
    Some(STANDARD.encode(mac.finalize().into_bytes()))
}

fn load_identity(dirs: &Dirs) -> Result<Identity, LoginError> {
    Identity::load_or_create(dirs.trust_dir())
        .map_err(|e| LoginError::Local(format!("cannot load this machine's identity: {e}")))
}

// device flow, machine registration with this machine's noise key, then cloud.json
pub fn login(
    dirs: &Dirs,
    cfg: &CloudCfg,
    source: Source,
    name: Option<&str>,
    show: &mut dyn FnMut(&DeviceCode),
) -> Result<Account, LoginError> {
    let id = load_identity(dirs)?;
    let spec = machine_spec(&id, name)?;
    let session = device_login(cfg, show).map_err(|e| with_origin(e, cfg, source))?;
    register(dirs, cfg, &id, spec, session).map(|(account, _)| account)
}

pub const ENROLL_ENV: &str = "PROJ_ENROLL_TOKEN";
const ENROLL_PREFIX: &str = "pje_";
const ENROLL_MAX: usize = 512;

// the shape of an enrollment key; the error never repeats the input
pub fn check_enroll_token(raw: &str) -> Result<String, String> {
    let t = raw.trim();
    if !t.starts_with(ENROLL_PREFIX)
        || t.len() > ENROLL_MAX
        || !t.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err(format!(
            "that is not an enrollment key; it starts with {ENROLL_PREFIX}"
        ));
    }
    Ok(t.to_owned())
}

#[derive(Debug)]
pub struct Enrolled {
    pub account: Account,
    pub machine_name: String,
    // the server deletes the machine shortly after its last connection ends
    pub ephemeral: bool,
}

// registers this machine with an enrollment key instead of the browser flow
pub fn enroll(
    dirs: &Dirs,
    cfg: &CloudCfg,
    name: Option<&str>,
    token: &str,
) -> Result<Enrolled, LoginError> {
    let id = load_identity(dirs)?;
    let spec = machine_spec(&id, name)?;
    let machine_name = spec.name.clone();
    let refused = |e| match e {
        LoginError::Api(ApiError::NotSignedIn) => LoginError::Rejected(
            "the enrollment key was refused; it may have expired or been used already".into(),
        ),
        other => other,
    };
    let (account, ephemeral) = register(dirs, cfg, &id, spec, token.to_owned()).map_err(refused)?;
    Ok(Enrolled {
        account,
        machine_name,
        ephemeral,
    })
}

// challenge, proof and registration with `bearer` (a device flow session or an enrollment key), then cloud.json
fn register(
    dirs: &Dirs,
    cfg: &CloudCfg,
    id: &Identity,
    mut spec: MachineSpec,
    bearer: String,
) -> Result<(Account, bool), LoginError> {
    let api = Api::new(cfg, Some(bearer));
    let ch = api.machine_challenge(&spec.kem_key)?;
    spec.proof = Some(
        registration_proof(id, &ch.challenge, &ch.server_key, &ch.kem_ct).ok_or_else(|| {
            LoginError::Network("the server sent a malformed registration challenge".into())
        })?,
    );
    spec.challenge = Some(ch.challenge);
    let reg = api.register_machine(&spec)?;
    let ephemeral = reg.ephemeral;
    let mut account = Account {
        url: cfg.url.clone(),
        machine_id: reg.machine_id,
        token: reg.token,
        email: String::new(),
        user_id: String::new(),
    };
    account
        .save(dirs)
        .map_err(|e| LoginError::Local(format!("cannot store the account: {e}")))?;
    // the machine is registered and stored; a failed profile lookup only leaves the email blank
    if let Ok(me) = account.api().me() {
        account.email = me.user.email;
        account.user_id = me.user.id;
        account
            .save(dirs)
            .map_err(|e| LoginError::Local(format!("cannot store the account: {e}")))?;
    }
    Ok((account, ephemeral))
}

#[derive(Debug)]
pub struct Logout {
    // None when nobody was signed in
    pub account: Option<Account>,
    // set when the server could not be told; the local account is removed regardless
    pub revoke_error: Option<String>,
}

pub fn logout(dirs: &Dirs) -> io::Result<Logout> {
    let Some(account) = Account::load(dirs)? else {
        return Ok(Logout {
            account: None,
            revoke_error: None,
        });
    };
    let revoke_error = account
        .api()
        .revoke_machine("self")
        .err()
        .map(|e| e.to_string());
    Account::remove(dirs)?;
    Ok(Logout {
        account: Some(account),
        revoke_error,
    })
}

pub fn whoami(dirs: &Dirs) -> Result<(Account, Me), ApiError> {
    let account = require_account(dirs)?;
    let me = account.api().me()?;
    Ok((account, me))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dc(interval: u64, expires_in: u64) -> DeviceCode {
        DeviceCode {
            device_code: "dev".into(),
            user_code: "ABCD-EFGH".into(),
            verification_uri: "https://proj.sh/device".into(),
            verification_uri_complete: None,
            expires_in,
            interval,
        }
    }

    fn run(
        dc: &DeviceCode,
        script: Vec<Result<Poll, LoginError>>,
    ) -> (Result<String, LoginError>, Vec<u64>) {
        let mut script = script.into_iter();
        let mut sleeps = Vec::new();
        let r = poll_until(
            dc,
            &mut || script.next().expect("polled past the script"),
            &mut |d| sleeps.push(d.as_secs()),
        );
        (r, sleeps)
    }

    #[test]
    fn classify_maps_rfc8628_errors() {
        assert_eq!(
            classify(200, r#"{"access_token":"tok","token_type":"Bearer"}"#),
            Poll::Token("tok".into())
        );
        assert_eq!(
            classify(400, r#"{"error":"authorization_pending"}"#),
            Poll::Pending
        );
        assert_eq!(classify(400, r#"{"error":"slow_down"}"#), Poll::SlowDown);
        assert_eq!(classify(400, r#"{"error":"access_denied"}"#), Poll::Denied);
        assert_eq!(classify(400, r#"{"error":"expired_token"}"#), Poll::Expired);
        assert!(matches!(classify(200, "{}"), Poll::Failed(_)));
        match classify(
            500,
            r#"{"error":"server_error","error_description":"db down"}"#,
        ) {
            Poll::Failed(m) => assert!(m.contains("db down") && m.contains("500")),
            other => panic!("unexpected {other:?}"),
        }
        assert!(matches!(classify(502, "<html>"), Poll::Failed(_)));
    }

    #[test]
    fn polling_honours_interval_and_slow_down() {
        let (r, sleeps) = run(
            &dc(5, 900),
            vec![
                Ok(Poll::Pending),
                Ok(Poll::SlowDown),
                Ok(Poll::Pending),
                Ok(Poll::Token("t".into())),
            ],
        );
        assert_eq!(r.unwrap(), "t");
        assert_eq!(sleeps, vec![5, 5, 10, 10]);
    }

    #[test]
    fn polling_gives_up_when_the_code_expires() {
        let pending = (0..10).map(|_| Ok(Poll::Pending)).collect();
        let (r, sleeps) = run(&dc(5, 12), pending);
        assert!(matches!(r, Err(LoginError::Expired)));
        assert_eq!(sleeps, vec![5, 5, 5]);
    }

    #[test]
    fn polling_stops_on_denial_and_server_expiry() {
        let (r, _) = run(&dc(1, 900), vec![Ok(Poll::Pending), Ok(Poll::Denied)]);
        assert!(matches!(r, Err(LoginError::Denied)));
        let (r, _) = run(&dc(1, 900), vec![Ok(Poll::Expired)]);
        assert!(matches!(r, Err(LoginError::Expired)));
        let (r, _) = run(&dc(1, 900), vec![Ok(Poll::Failed("nope".into()))]);
        assert!(matches!(r, Err(LoginError::Network(m)) if m == "nope"));
    }

    #[test]
    fn polling_survives_a_few_transport_errors_but_not_many() {
        let blip = || Err(LoginError::Network("offline".into()));
        let (r, _) = run(
            &dc(1, 900),
            vec![
                blip(),
                blip(),
                Ok(Poll::Pending),
                blip(),
                Ok(Poll::Token("t".into())),
            ],
        );
        assert_eq!(r.unwrap(), "t");
        let (r, _) = run(&dc(1, 900), vec![blip(), blip(), blip(), blip()]);
        assert!(matches!(r, Err(LoginError::Network(_))));
    }

    #[test]
    fn a_missing_endpoint_names_the_url_its_source_and_the_local_fix() {
        let cfg = CloudCfg::new("https://proj.sh").unwrap();
        let e = with_origin(
            LoginError::NoEndpoint {
                path: "/api/auth/device/code",
                status: 404,
            },
            &cfg,
            Source::Default,
        );
        let m = e.to_string();
        assert!(
            m.contains("https://proj.sh has no proj Cloud sign-in endpoint"),
            "{m}"
        );
        assert!(
            m.contains("HTTP 404 from /api/auth/device/code") && m.contains("built-in default"),
            "{m}"
        );
        assert!(
            m.contains("--url http://localhost:3000")
                && m.contains("proj config set server http://localhost:3000"),
            "{m}"
        );
    }

    #[test]
    fn an_unreachable_server_names_the_url_and_where_it_came_from() {
        let cfg = CloudCfg::new("http://localhost:3000").unwrap();
        for (src, word) in [
            (Source::Flag, "--url flag"),
            (Source::Env, "PROJ_CLOUD_URL"),
            (Source::Config, "config file"),
        ] {
            let m = with_origin(
                LoginError::Unreachable("Connection refused".into()),
                &cfg,
                src,
            )
            .to_string();
            assert!(
                m.contains("cannot reach http://localhost:3000")
                    && m.contains("Connection refused"),
                "{m}"
            );
            assert!(m.contains(word), "{m}");
        }
        assert!(matches!(
            with_origin(LoginError::Denied, &cfg, Source::Flag),
            LoginError::Denied
        ));
    }

    #[test]
    fn zero_interval_is_clamped_to_one_second() {
        let (_, sleeps) = run(&dc(0, 900), vec![Ok(Poll::Token("t".into()))]);
        assert_eq!(sleeps, vec![1]);
    }

    #[test]
    fn device_code_uses_defaults_and_prefers_the_complete_uri() {
        let d: DeviceCode = serde_json::from_str(
            r#"{"device_code":"d","user_code":"u","verification_uri":"https://x/device","verification_uri_complete":"https://x/device?user_code=u"}"#,
        )
        .unwrap();
        assert_eq!(d.interval, 5);
        assert_eq!(d.expires_in, 900);
        assert_eq!(d.open_url(), "https://x/device?user_code=u");
        assert_eq!(dc(5, 900).open_url(), "https://proj.sh/device");
    }

    fn sha256(data: &[u8]) -> [u8; 32] {
        use sha2::Digest;
        let mut out = [0u8; 32];
        out.copy_from_slice(&Sha256::digest(data));
        out
    }

    // the server's check from server/src/auth/proof.rs, written out with a plain hmac
    fn server_expected(mk: &[u8; 32], challenge: &[u8], x: &[u8], kem: &[u8]) -> [u8; 32] {
        let mut ipad = [0x36u8; 64];
        let mut opad = [0x5cu8; 64];
        for i in 0..32 {
            ipad[i] ^= mk[i];
            opad[i] ^= mk[i];
        }
        let mut msg = Vec::new();
        msg.extend_from_slice(b"proj machine registration v2");
        msg.extend_from_slice(challenge);
        msg.extend_from_slice(x);
        msg.extend_from_slice(blake3::hash(kem).as_bytes());
        let mut inner = ipad.to_vec();
        inner.extend_from_slice(&msg);
        let mut outer = opad.to_vec();
        outer.extend_from_slice(&sha256(&inner));
        sha256(&outer)
    }

    // the server encapsulates deterministically to the client's kem key
    fn server_encap(kem: &[u8], m: [u8; 32]) -> (Vec<u8>, [u8; 32]) {
        use ml_kem::{B32, EncapsulationKey768, Key};
        let ek =
            EncapsulationKey768::new(&Key::<EncapsulationKey768>::try_from(kem).unwrap()).unwrap();
        let (ct, k) = ek.encapsulate_deterministic(&B32::from(m));
        let mut out = [0u8; 32];
        out.copy_from_slice(k.as_slice());
        (ct.as_slice().to_vec(), out)
    }

    #[test]
    fn registration_proof_matches_the_server_check() {
        let client =
            Identity::from_seeds(Zeroizing::new([9u8; 32]), Zeroizing::new([9u8; 64])).unwrap();
        let server =
            Identity::from_seeds(Zeroizing::new([5u8; 32]), Zeroizing::new([5u8; 64])).unwrap();
        let challenge = [0x42u8; 24];
        let (ct, k) = server_encap(&client.public.kem[..], [0x17u8; 32]);
        let proof = registration_proof(
            &client,
            &STANDARD.encode(challenge),
            &STANDARD.encode(server.public.x),
            &STANDARD.encode(&ct),
        )
        .unwrap();
        let shared = server.dh(&client.public.x).unwrap();
        let mk = blake3::derive_key("proj machine proof key v2", &[shared, k].concat());
        let want = server_expected(&mk, &challenge, &client.public.x, &client.public.kem[..]);
        assert_eq!(STANDARD.decode(&proof).unwrap(), want);

        // a ciphertext to another kem key decapsulates to an unrelated secret
        let other = Identity::generate().unwrap();
        let (ct2, _) = server_encap(&other.public.kem[..], [0x17u8; 32]);
        let stolen = registration_proof(
            &client,
            &STANDARD.encode(challenge),
            &STANDARD.encode(server.public.x),
            &STANDARD.encode(&ct2),
        )
        .unwrap();
        assert_ne!(STANDARD.decode(stolen).unwrap(), want);
    }

    #[test]
    fn registration_proof_rejects_malformed_input() {
        let client = Identity::generate().unwrap();
        let server = Identity::generate().unwrap();
        let good = STANDARD.encode([1u8; 24]);
        let server_key = STANDARD.encode(server.public.x);
        let ct = STANDARD.encode(server_encap(&client.public.kem[..], [3u8; 32]).0);
        assert!(registration_proof(&client, &good, &server_key, &ct).is_some());
        assert!(registration_proof(&client, "x", &server_key, &ct).is_none());
        assert!(
            registration_proof(&client, &STANDARD.encode([1u8; 16]), &server_key, &ct).is_none()
        );
        assert!(registration_proof(&client, &good, &STANDARD.encode([1u8; 5]), &ct).is_none());
        assert!(registration_proof(&client, &good, &STANDARD.encode([0u8; 32]), &ct).is_none());
        assert!(
            registration_proof(&client, &good, &server_key, &STANDARD.encode([1u8; 1087]))
                .is_none()
        );
        assert!(registration_proof(&client, &good, &server_key, "!").is_none());
    }

    #[test]
    fn enrollment_keys_are_checked_without_echoing_them() {
        assert_eq!(check_enroll_token(" pje_abc123\n").unwrap(), "pje_abc123");
        let long = format!("pje_{}", "x".repeat(600));
        for bad in ["", "ibk_abc", "pje_a b", "pje_\u{e9}", long.as_str()] {
            let e = check_enroll_token(bad).unwrap_err();
            assert!(e.contains("starts with pje_"), "{e}");
            assert!(bad.len() < 6 || !e.contains(bad), "{e}");
        }
    }

    #[test]
    fn a_refused_enrollment_key_is_named_as_such() {
        let e = LoginError::Rejected("the enrollment key was refused".into());
        assert!(e.to_string().contains("enrollment key"));
    }

    #[test]
    fn registered_reads_the_ephemeral_flag() {
        use crate::cloud::api::Registered;
        let r: Registered =
            serde_json::from_str(r#"{"machine_id":"m","token":"t","ephemeral":true}"#).unwrap();
        assert!(r.ephemeral);
        let r: Registered = serde_json::from_str(r#"{"machine_id":"m","token":"t"}"#).unwrap();
        assert!(!r.ephemeral);
    }

    #[test]
    fn machine_spec_carries_the_noise_public_key() {
        let id = Identity::generate().unwrap();
        let s = machine_spec(&id, Some("laptop")).unwrap();
        assert_eq!(s.name, "laptop");
        assert_eq!(s.noise_key, STANDARD.encode(id.public.x));
        assert_eq!(STANDARD.decode(&s.kem_key).unwrap(), id.public.kem.to_vec());
        assert!(!s.os.is_empty() && !s.arch.is_empty());
        assert!(machine_spec(&id, Some("bad/name")).is_err());
    }
}
