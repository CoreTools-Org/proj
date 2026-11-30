// guest side of cloud and relay projects: opens the guest websocket and runs the path driver over it

use crate::cloud::{
    Account,
    api::{Api, ApiError},
    direct::{self, Params, Signals},
    driver::{self, PathHandle, WsError, WsPorts, ws_connect},
    path::{CarrierId, PathRole},
    rt,
};
use crate::config::Dirs;
use crate::crypto::trust::{
    Identity, PeerKey, check_private_dir, ensure_private_dir, open_private, write_atomic,
};
use crate::net::conn::{Dial, Dialer, NetError, Session, dial_stream};
use crate::proto::hs::HsHello;
use serde::Deserialize;
use serde_json::Value;
use std::{
    fs,
    io::{self, Read},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering::Relaxed},
    thread,
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, watch},
    time::{sleep, timeout},
};

// how long a 421 (another api instance owns the project) is retried before the dial gives up
const SHARD_WAIT: Duration = Duration::from_secs(20);
const SHARD_MIN: Duration = Duration::from_millis(500);
const SHARD_MAX: Duration = Duration::from_secs(5);
const READY_WAIT: Duration = Duration::from_secs(10);
const RECONNECT_MIN: Duration = Duration::from_millis(500);
const RECONNECT_MAX: Duration = Duration::from_secs(5);

const PINS_DIR: &str = "cloud-pins";
const PIN_MAX_BYTES: u64 = 256;

const MSG_NOT_SIGNED_IN: &str = "not signed in; run `proj login`";
const MSG_PLAN: &str =
    "a paid plan is required for cloud projects; subscribe on the proj pricing page";
const MSG_NO_PROJECT: &str = "no such cloud project, or it is not shared with this account";
const MSG_HOST_KEY: &str = "the server sent an unusable host key";
const MSG_KEY_CHANGED: &str = "the host key changed between the api and the connection";
const MSG_REVOKED: &str = "this machine was revoked; run `proj login`";
const MSG_PLAN_ENDED: &str = "the plan for this project ended";
const MSG_DELETED: &str = "the project was deleted";

// the first text frame after the upgrade, and whatever else the server may say before the session starts
#[derive(Debug, Deserialize, PartialEq, Eq)]
pub(crate) struct Ready {
    pub session: String,
    #[serde(default)]
    pub mode: String,
    pub host_key: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub path_secret: String,
    #[serde(default)]
    pub stun: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Frame {
    Ready(Ready),
    Wait,
    Bye(String),
    Other,
}

pub(crate) fn parse_frame(text: &str) -> Frame {
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return Frame::Other;
    };
    match v.get("t").and_then(Value::as_str) {
        Some("ready") => serde_json::from_value(v).map_or(Frame::Other, Frame::Ready),
        Some("wait") => Frame::Wait,
        Some("bye") => Frame::Bye(
            v.get("reason")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        ),
        _ => Frame::Other,
    }
}

fn bye_error(reason: &str) -> NetError {
    match reason {
        "revoked" => NetError::Handshake(MSG_REVOKED),
        "plan" => NetError::Handshake(MSG_PLAN_ENDED),
        "deleted" => NetError::Handshake(MSG_DELETED),
        _ => NetError::Io(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "the server is shutting down",
        )),
    }
}

pub(crate) fn api_error(e: ApiError) -> NetError {
    match e {
        ApiError::NotSignedIn => NetError::Handshake(MSG_NOT_SIGNED_IN),
        ApiError::PlanRequired { .. } => NetError::Handshake(MSG_PLAN),
        ApiError::NotFound(_) => NetError::Handshake(MSG_NO_PROJECT),
        e => NetError::Io(io::Error::other(e.to_string())),
    }
}

pub(crate) fn ws_error(e: WsError) -> NetError {
    match e {
        WsError::Status(401) => NetError::Handshake(MSG_NOT_SIGNED_IN),
        WsError::Status(402) => NetError::Handshake(MSG_PLAN),
        WsError::Status(403 | 404) => NetError::Handshake(MSG_NO_PROJECT),
        WsError::Timeout => NetError::Io(io::ErrorKind::TimedOut.into()),
        e => NetError::Io(io::Error::other(e.to_string())),
    }
}

pub(crate) fn shard_backoff(attempt: u32) -> Duration {
    SHARD_MIN
        .saturating_mul(1u32 << attempt.min(8))
        .min(SHARD_MAX)
}

// ids come from the server but end up in a url path, so anything outside the id alphabet is refused
pub(crate) fn check_id(id: &str) -> Result<(), NetError> {
    let ok = !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if ok {
        Ok(())
    } else {
        Err(NetError::Handshake(MSG_NO_PROJECT))
    }
}

fn shard_retry<T>(mut f: impl FnMut() -> Result<T, ApiError>) -> Result<T, ApiError> {
    let start = Instant::now();
    let mut n = 0;
    loop {
        match f() {
            Err(ApiError::Status { status: 421, .. }) if start.elapsed() < SHARD_WAIT => {
                thread::sleep(shard_backoff(n));
                n += 1;
            }
            r => return r,
        }
    }
}

async fn open_ws(url: &str, token: &str) -> Result<WsPorts, NetError> {
    let start = Instant::now();
    let mut n = 0;
    loop {
        match ws_connect(url, token).await {
            Ok(p) => return Ok(p),
            Err(WsError::Status(421)) if start.elapsed() < SHARD_WAIT => {
                sleep(shard_backoff(n)).await;
                n += 1;
            }
            Err(e) => return Err(ws_error(e)),
        }
    }
}

// the host may be offline for a relay project: `wait` frames are skipped until `ready` or the deadline
async fn read_ready(ports: &mut WsPorts) -> Result<Ready, NetError> {
    let wait = async {
        while let Some(t) = ports.text_rx.recv().await {
            match parse_frame(&t) {
                Frame::Ready(r) => return Ok(r),
                Frame::Bye(reason) => return Err(bye_error(&reason)),
                Frame::Wait | Frame::Other => {}
            }
        }
        Err(NetError::Io(io::ErrorKind::UnexpectedEof.into()))
    };
    timeout(READY_WAIT, wait)
        .await
        .unwrap_or_else(|_| Err(NetError::Io(io::ErrorKind::TimedOut.into())))
}

async fn open_guest(url: String, token: String) -> Result<(WsPorts, Ready), NetError> {
    let mut ports = open_ws(&url, &token).await?;
    let ready = read_ready(&mut ports).await?;
    Ok((ports, ready))
}

struct Keeper {
    url: String,
    token: String,
    handle: PathHandle,
}

// reopens the relay websocket with ?resume= whenever it drops, so a blip does not end the session
async fn keep_guest(
    k: Keeper,
    first: (mpsc::UnboundedSender<String>, mpsc::Receiver<String>),
    in_tx: watch::Sender<Option<direct::Cand>>,
    mut out_rx: mpsc::Receiver<String>,
    _out_keep: mpsc::Sender<String>,
) {
    let mut leg = Some(first);
    let mut backoff = RECONNECT_MIN;
    loop {
        if let Some((tx, mut rx)) = leg.take() {
            tokio::select! {
                () = direct::pump(&tx, &mut rx, &mut out_rx, &in_tx) => {}
                () = direct::ended(&k.handle) => return,
            }
        }
        loop {
            tokio::select! {
                () = sleep(backoff) => {}
                () = direct::ended(&k.handle) => return,
            }
            match ws_connect(&k.url, &k.token).await {
                Ok(ports) => {
                    let WsPorts {
                        link,
                        text_tx,
                        text_rx,
                    } = ports;
                    if !k.handle.attach(CarrierId::Relay, link) {
                        return;
                    }
                    leg = Some((text_tx, text_rx));
                    backoff = RECONNECT_MIN;
                    break;
                }
                Err(WsError::Status(401..=404)) => return,
                Err(_) => backoff = (backoff * 2).min(RECONNECT_MAX),
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum PinCheck {
    // nothing pinned for the project yet
    New,
    Match,
    // the key pinned on an earlier connect
    Mismatch(PeerKey),
}

// the host key each cloud project was first seen with, one 0600 file per project id in the state dir
pub struct Pins {
    dir: PathBuf,
}

impl Pins {
    pub fn new(state: &Path) -> Self {
        Self {
            dir: state.join(PINS_DIR),
        }
    }

    pub fn discover() -> io::Result<Self> {
        Ok(Self::new(&Dirs::discover()?.state))
    }

    fn file(&self, project: &str) -> io::Result<PathBuf> {
        check_id(project)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid project id"))?;
        Ok(self.dir.join(project))
    }

    // None when the project was never pinned; a damaged or loose pin is an error, never a fresh start
    pub fn pinned(&self, project: &str) -> io::Result<Option<PeerKey>> {
        let path = self.file(project)?;
        match check_private_dir(&self.dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
            Ok(()) => {}
        }
        let f = match open_private(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let mut text = String::new();
        f.take(PIN_MAX_BYTES).read_to_string(&mut text)?;
        PeerKey::from_b64(&text).map(Some).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{} does not hold a pinned key; `proj trust reset-cloud {project}` clears it",
                    path.display()
                ),
            )
        })
    }

    pub fn check(&self, project: &str, key: &PeerKey) -> io::Result<PinCheck> {
        Ok(match self.pinned(project)? {
            None => PinCheck::New,
            Some(p) if p == *key => PinCheck::Match,
            Some(p) => PinCheck::Mismatch(p),
        })
    }

    pub fn pin(&self, project: &str, key: &PeerKey) -> io::Result<()> {
        self.file(project)?;
        ensure_private_dir(&self.dir)?;
        write_atomic(&self.dir, project, key.to_b64().as_bytes())
    }

    // true when a pin was removed
    pub fn reset(&self, project: &str) -> io::Result<bool> {
        let path = self.file(project)?;
        match check_private_dir(&self.dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
            Ok(()) => {}
        }
        match fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }
}

pub(crate) fn mismatch_message(
    label: &str,
    project: &str,
    pinned: &PeerKey,
    now: &PeerKey,
) -> String {
    let label: String = label.chars().filter(|c| !c.is_control()).collect();
    format!(
        "warning: the host key of cloud project {label} ({project}) changed: pinned {}, the server now reports {}; \
         refusing to connect. If the change is expected, run `proj trust reset-cloud {project}`",
        pinned.fpr_hex(),
        now.fpr_hex()
    )
}

// told about every path session a dial opens, with the project mode the server reported ("cloud" or "relay")
pub type PathHook = std::sync::Arc<dyn Fn(PathHandle, &str) + Send + Sync>;

pub struct CloudDialer {
    account: Account,
    project: String,
    label: String,
    pins: Result<Pins, String>,
    paths: Option<PathHook>,
    embedded_host: AtomicBool,
}

impl CloudDialer {
    // `project` is the project id; `label` is what the tui shows where a tcp guest shows the host address
    pub fn new(account: Account, project: String, label: String) -> Self {
        let pins = Pins::discover().map_err(|e| e.to_string());
        Self {
            account,
            project,
            label,
            pins,
            paths: None,
            embedded_host: AtomicBool::new(false),
        }
    }

    pub fn with_pins(mut self, pins: Pins) -> Self {
        self.pins = Ok(pins);
        self
    }

    // lets a front end watch which carrier each session runs on
    pub fn on_path(mut self, hook: PathHook) -> Self {
        self.paths = Some(hook);
        self
    }

    fn api(&self) -> Api {
        self.account.api()
    }

    fn pins(&self) -> Result<&Pins, NetError> {
        self.pins.as_ref().map_err(|m| {
            NetError::Io(io::Error::other(format!(
                "cannot open the cloud key store: {m}"
            )))
        })
    }

    fn verdict(&self, key: &PeerKey) -> Result<PinCheck, NetError> {
        self.pins()?.check(&self.project, key).map_err(NetError::Io)
    }

    // pins the key on the first successful connect; a pinned project is left as it is
    fn remember(&self, key: &PeerKey) -> Result<(), NetError> {
        match self.verdict(key)? {
            PinCheck::New => self.pins()?.pin(&self.project, key).map_err(NetError::Io),
            PinCheck::Match | PinCheck::Mismatch(_) => Ok(()),
        }
    }

    fn fetch_info(&self) -> Result<crate::cloud::api::ConnectInfo, NetError> {
        check_id(&self.project)?;
        shard_retry(|| self.api().connect(&self.project)).map_err(api_error)
    }

    // the host key and role the server reports now; a key differing from the pinned one is refused
    pub fn connect_info(&self) -> Result<crate::cloud::api::ConnectInfo, NetError> {
        let info = self.fetch_info()?;
        if let Some(key) = PeerKey::from_b64(&info.host_key)
            && let PinCheck::Mismatch(pinned) = self.verdict(&key)?
        {
            let m = mismatch_message(&self.label, &self.project, &pinned, &key);
            return Err(NetError::Io(io::Error::new(
                io::ErrorKind::PermissionDenied,
                m,
            )));
        }
        Ok(info)
    }

    // the app end of a running path session, and the host key to pin
    fn open(&self) -> Result<(UnixStream, PeerKey), NetError> {
        let info = self.fetch_info()?;
        let pin = PeerKey::from_b64(&info.host_key).ok_or(NetError::Handshake(MSG_HOST_KEY))?;
        if matches!(self.verdict(&pin)?, PinCheck::Mismatch(_)) {
            return Err(NetError::KeyMismatch);
        }
        let url = self
            .account
            .cfg()
            .ws_url(&format!("/ws/projects/{}/guest", self.project));
        let token = self.account.token.clone();
        let (ports, ready) =
            rt::block_on(open_guest(url.clone(), token.clone())).map_err(NetError::Io)??;
        if PeerKey::from_b64(&ready.host_key) != Some(pin) {
            return Err(NetError::Handshake(MSG_KEY_CHANGED));
        }
        self.embedded_host.store(ready.mode == "cloud", Relaxed);
        let WsPorts {
            link,
            text_tx,
            text_rx,
        } = ports;
        let (app, drv) = UnixStream::pair().map_err(NetError::Io)?;
        let (handle, carriers) = driver::channel();
        let _session =
            driver::spawn_session(drv, carriers, PathRole::Guest).map_err(NetError::Io)?;
        handle.attach(CarrierId::Relay, link);
        if let Some(hook) = &self.paths {
            hook(handle.clone(), &ready.mode);
        }

        let (out_tx, out_rx) = mpsc::channel(direct::OUT_QUEUE);
        let (in_tx, in_rx) = watch::channel(None);
        if ready.mode == "relay"
            && let (Some(session), Some(secret)) = (
                direct::parse_session(&ready.session),
                direct::parse_secret(&ready.path_secret),
            )
        {
            let params = Params {
                role: PathRole::Guest,
                session,
                secret,
                stun: ready.stun.clone(),
            };
            let sig = Signals {
                tx: out_tx.clone(),
                rx: in_rx,
            };
            let _ = rt::spawn(direct::run(params, handle.clone(), sig));
        }
        let keeper = Keeper {
            url: format!("{url}?resume={}", ready.session),
            token,
            handle,
        };
        let _ = rt::spawn(keep_guest(
            keeper,
            (text_tx, text_rx),
            in_tx,
            out_rx,
            out_tx,
        ));
        Ok((app, pin))
    }
}

impl Dialer for CloudDialer {
    fn dial(&self, id: &Identity, _how: Dial, me: &HsHello) -> Result<Session, NetError> {
        let (app, pin) = self.open()?;
        let sess = dial_stream(app, id, Dial::Resume(pin), me)?;
        self.remember(&pin)?;
        Ok(sess)
    }

    fn label(&self) -> String {
        self.label.clone()
    }

    fn fetch_on_demand(&self) -> bool {
        self.embedded_host.load(Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ready_frames_parse_with_optional_fields() {
        let key = PeerKey([2; 32]).to_b64();
        let text = json!({
            "t": "ready", "session": "s1", "mode": "relay", "host_key": key,
            "role": "editor", "path_secret": "x", "stun": ["stun.example:3478"],
        })
        .to_string();
        match parse_frame(&text) {
            Frame::Ready(r) => {
                assert_eq!(r.session, "s1");
                assert_eq!(r.mode, "relay");
                assert_eq!(r.stun, vec!["stun.example:3478".to_string()]);
            }
            other => panic!("{other:?}"),
        }
        let minimal = json!({"t": "ready", "session": "s2", "host_key": key}).to_string();
        match parse_frame(&minimal) {
            Frame::Ready(r) => {
                assert!(r.mode.is_empty() && r.stun.is_empty() && r.path_secret.is_empty())
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(parse_frame(r#"{"t":"ready"}"#), Frame::Other);
    }

    #[test]
    fn wait_bye_and_noise_frames_are_told_apart() {
        assert_eq!(parse_frame(r#"{"t":"wait"}"#), Frame::Wait);
        assert_eq!(
            parse_frame(r#"{"t":"bye","reason":"plan"}"#),
            Frame::Bye("plan".into())
        );
        assert_eq!(parse_frame(r#"{"t":"bye"}"#), Frame::Bye(String::new()));
        assert_eq!(parse_frame(r#"{"t":"cand"}"#), Frame::Other);
        assert_eq!(parse_frame("not json"), Frame::Other);
    }

    #[test]
    fn server_failures_map_to_fatal_or_retryable_errors() {
        assert!(
            matches!(ws_error(WsError::Status(401)), NetError::Handshake(m) if m.contains("proj login"))
        );
        assert!(
            matches!(ws_error(WsError::Status(402)), NetError::Handshake(m) if m.contains("paid plan"))
        );
        assert!(matches!(
            ws_error(WsError::Status(404)),
            NetError::Handshake(_)
        ));
        assert!(matches!(
            ws_error(WsError::Status(403)),
            NetError::Handshake(_)
        ));
        assert!(matches!(ws_error(WsError::Status(502)), NetError::Io(_)));
        assert!(matches!(ws_error(WsError::Timeout), NetError::Io(_)));
        assert!(matches!(
            api_error(ApiError::NotSignedIn),
            NetError::Handshake(_)
        ));
        assert!(matches!(
            api_error(ApiError::PlanRequired {
                pricing: "p".into()
            }),
            NetError::Handshake(_)
        ));
        assert!(matches!(
            api_error(ApiError::Transport("down".into())),
            NetError::Io(_)
        ));
        assert!(matches!(bye_error("revoked"), NetError::Handshake(_)));
        assert!(matches!(bye_error("deleted"), NetError::Handshake(_)));
        assert!(matches!(bye_error("shutdown"), NetError::Io(_)));
    }

    #[test]
    fn shard_retries_back_off_from_half_a_second_to_five() {
        let all: Vec<u64> = (0..6)
            .map(|n| shard_backoff(n).as_millis() as u64)
            .collect();
        assert_eq!(all, vec![500, 1000, 2000, 4000, 5000, 5000]);
        assert_eq!(shard_backoff(u32::MAX), SHARD_MAX);
    }

    #[test]
    fn a_421_is_retried_and_other_errors_are_not() {
        let mut calls = 0;
        let r = shard_retry(|| {
            calls += 1;
            if calls < 2 {
                Err(ApiError::Status {
                    status: 421,
                    code: "wrong_shard".into(),
                    message: String::new(),
                })
            } else {
                Ok(calls)
            }
        });
        assert_eq!(r.unwrap(), 2);
        let mut calls = 0;
        let r: Result<(), ApiError> = shard_retry(|| {
            calls += 1;
            Err(ApiError::NotSignedIn)
        });
        assert!(matches!(r, Err(ApiError::NotSignedIn)));
        assert_eq!(calls, 1);
    }

    #[test]
    fn project_ids_are_restricted_to_the_url_safe_alphabet() {
        assert!(check_id("0194f1a2-b3c4-7d5e-8f60-0123456789ab").is_ok());
        assert!(check_id("proj_1").is_ok());
        assert!(check_id("").is_err());
        assert!(check_id("a/b").is_err());
        assert!(check_id("a?x=1").is_err());
        assert!(check_id(&"a".repeat(65)).is_err());
    }

    struct TmpState(PathBuf);

    impl TmpState {
        fn new() -> Self {
            use std::os::unix::fs::DirBuilderExt;
            let mut r = [0u8; 8];
            getrandom::fill(&mut r).unwrap();
            let d =
                std::env::temp_dir().join(format!("proj-pins-{}", crate::crypto::trust::hex(&r)));
            fs::DirBuilder::new().mode(0o700).create(&d).unwrap();
            Self(d)
        }
    }

    impl Drop for TmpState {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn account() -> Account {
        Account {
            url: "https://proj.sh".into(),
            machine_id: "m".into(),
            token: "pjm_x".into(),
            email: String::new(),
            user_id: String::new(),
        }
    }

    #[test]
    fn the_first_key_is_pinned_privately_and_a_matching_key_passes() {
        use std::os::unix::fs::MetadataExt;
        let t = TmpState::new();
        let pins = Pins::new(&t.0);
        let key = PeerKey([3; 32]);
        assert_eq!(pins.check("p1", &key).unwrap(), PinCheck::New);
        assert_eq!(pins.pinned("p1").unwrap(), None);
        pins.pin("p1", &key).unwrap();
        assert_eq!(pins.pinned("p1").unwrap(), Some(key));
        assert_eq!(pins.check("p1", &key).unwrap(), PinCheck::Match);
        let file = t.0.join(PINS_DIR).join("p1");
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
        assert_eq!(
            fs::metadata(t.0.join(PINS_DIR)).unwrap().mode() & 0o777,
            0o700
        );
        assert_eq!(pins.check("p2", &key).unwrap(), PinCheck::New);
    }

    #[test]
    fn a_different_key_is_refused_with_both_fingerprints_and_the_reset_hint() {
        let t = TmpState::new();
        let (old, new) = (PeerKey([3; 32]), PeerKey([4; 32]));
        let d = CloudDialer::new(account(), "p1".into(), "proj.sh/web".into())
            .with_pins(Pins::new(&t.0));
        d.remember(&old).unwrap();
        assert_eq!(d.verdict(&old).unwrap(), PinCheck::Match);
        assert_eq!(d.verdict(&new).unwrap(), PinCheck::Mismatch(old));
        d.remember(&new).unwrap();
        assert_eq!(
            d.verdict(&old).unwrap(),
            PinCheck::Match,
            "a mismatch must not overwrite the pin"
        );
        let m = mismatch_message("proj.sh/web", "p1", &old, &new);
        assert!(m.contains("proj.sh/web") && m.contains("p1"), "{m}");
        assert!(
            m.contains(&old.fpr_hex()) && m.contains(&new.fpr_hex()),
            "{m}"
        );
        assert!(m.contains("proj trust reset-cloud p1"), "{m}");
    }

    #[test]
    fn resetting_a_project_lets_the_next_connect_pin_the_new_key() {
        let t = TmpState::new();
        let pins = Pins::new(&t.0);
        let (old, new) = (PeerKey([3; 32]), PeerKey([4; 32]));
        assert!(!pins.reset("p1").unwrap());
        pins.pin("p1", &old).unwrap();
        pins.pin("p2", &old).unwrap();
        assert_eq!(pins.check("p1", &new).unwrap(), PinCheck::Mismatch(old));
        assert!(pins.reset("p1").unwrap());
        assert!(!pins.reset("p1").unwrap());
        assert_eq!(pins.check("p1", &new).unwrap(), PinCheck::New);
        pins.pin("p1", &new).unwrap();
        assert_eq!(pins.check("p1", &new).unwrap(), PinCheck::Match);
        assert_eq!(pins.check("p2", &old).unwrap(), PinCheck::Match);
    }

    #[test]
    fn a_damaged_or_loose_pin_is_an_error_and_bad_ids_never_reach_the_disk() {
        use std::os::unix::fs::PermissionsExt;
        let t = TmpState::new();
        let pins = Pins::new(&t.0);
        pins.pin("p1", &PeerKey([3; 32])).unwrap();
        let file = t.0.join(PINS_DIR).join("p1");
        fs::write(&file, b"garbage").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            pins.pinned("p1").unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            pins.pinned("p1").unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        for bad in ["", "../x", "a/b"] {
            assert!(pins.pin(bad, &PeerKey([3; 32])).is_err());
            assert!(pins.pinned(bad).is_err());
            assert!(pins.reset(bad).is_err());
        }
    }

    #[test]
    fn the_dialer_labels_itself_with_the_project() {
        let a = Account {
            url: "https://proj.sh".into(),
            machine_id: "m".into(),
            token: "pjm_x".into(),
            email: String::new(),
            user_id: String::new(),
        };
        let d = CloudDialer::new(a, "p1".into(), "proj.sh/web".into());
        assert_eq!(d.label(), "proj.sh/web");
    }
}
