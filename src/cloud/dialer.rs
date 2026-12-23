// guest side of cloud and relay projects: opens the guest websocket and runs the path driver over it

use crate::cloud::{
    Account,
    api::{Api, ApiError, ConnectInfo},
    direct::{self, Params, Signals},
    driver::{self, PathHandle, WsError, WsPorts, ws_connect},
    path::{CarrierId, PathRole},
    rt,
    session::project_ref,
};
use crate::config::Dirs;
use crate::crypto::trust::{
    Identity, PublicKeys, check_private_dir, ensure_private_dir, hex, open_private, write_atomic,
};
use crate::loops::Here;
use crate::net::conn::{CloseReason, Dial, Dialer, NetError, Session, dial_stream};
use crate::peer::seat::host_since;
use crate::proto::{Name, hs::HsHello};
use crate::sys::ipc::PairStream;
use crate::tui::UiBus;
use serde::Deserialize;
use serde_json::Value;
use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};
use tokio::{
    sync::{mpsc, watch},
    time::{sleep, timeout},
};

// how long a 421 (another api instance owns the project) is retried before the dial gives up
const SHARD_WAIT: Duration = Duration::from_secs(20);
const TOLD_FRESH: Duration = Duration::from_secs(10);
// a host that just came online may not have said so in its record yet; within the host's wait for the handshake
const OWN_WAIT: Duration = if cfg!(test) {
    Duration::from_millis(1500)
} else {
    Duration::from_secs(5)
};
const OWN_LOOK: Duration = Duration::from_millis(100);
const SHARD_MIN: Duration = Duration::from_millis(500);
const SHARD_MAX: Duration = Duration::from_secs(5);
const READY_WAIT: Duration = Duration::from_secs(10);
const RECONNECT_MIN: Duration = Duration::from_millis(500);
const RECONNECT_MAX: Duration = Duration::from_secs(5);
// a deploy drops every client at once, so even the immediate reconnect is spread a little
const RECONNECT_JITTER: Duration = Duration::from_millis(100);

const PINS_DIR: &str = "cloud-pins";
// pins of the post-quantum keys; the x25519-only pins beside it are never read again
const PINS_V3: &str = "v3";
const PIN_MAX_BYTES: u64 = 2_048;
const ACCOUNT_TAG_LEN: usize = 16;
const ACCOUNT_TAG_CONTEXT: &str = "proj cloud pins account tag v3";
// which host machine each relay project was verified with; the dot keeps it apart from project ids
const BOUND_DIR: &str = ".hosts";

const MSG_NOT_SIGNED_IN: &str = "not signed in; run `proj login`";
const MSG_PLAN: &str =
    "a paid plan is required for cloud projects; subscribe on the proj pricing page";
const MSG_NO_PROJECT: &str = "no such cloud project, or it is not shared with this account";
const MSG_FULL: &str = "the proj server refused one more session (too_many_sessions): this device or account has as many open as \
     it admits; quit one of them (`proj status` lists the ones here)";
const MSG_NOT_YET: &str = "no host session of this project was found on this device yet";
const MSG_LED_ASTRAY: &str = "the server led this join to another project of this device";
const MSG_HOST_KEY: &str = "the server sent an unusable host key";
const MSG_KEY_CHANGED: &str = "the host key changed between the api and the connection";
const MSG_NO_USER: &str = "the account has no user id; run `proj login` again";
const MSG_REVOKED: &str = "this machine was revoked; run `proj login`";
const MSG_PLAN_ENDED: &str = "the plan for this project ended";
const MSG_DELETED: &str = "the project was deleted";
const MSG_HOST_MOVED: &str = "the server no longer names the host machine this relay project was verified with; refusing to connect. \
     If the project really moved, run `proj trust reset-cloud PROJECT`, then join again and compare the code";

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
    // the machine hosting a relay project; None when proj cloud hosts it
    #[serde(default)]
    pub host_machine: Option<String>,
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
        "revoked" => NetError::Ended(MSG_REVOKED),
        "plan" => NetError::Handshake(MSG_PLAN_ENDED),
        "deleted" => NetError::Ended(MSG_DELETED),
        _ => NetError::Io(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "the server is shutting down",
        )),
    }
}

pub(crate) fn api_error(e: ApiError) -> NetError {
    match e {
        ApiError::NotSignedIn => NetError::Ended(MSG_NOT_SIGNED_IN),
        ApiError::PlanRequired { .. } => NetError::Handshake(MSG_PLAN),
        ApiError::NotFound(_) => NetError::Ended(MSG_NO_PROJECT),
        e => NetError::Io(io::Error::other(e.to_string())),
    }
}

pub(crate) fn ws_error(e: WsError) -> NetError {
    match e {
        WsError::Status(401) => NetError::Ended(MSG_NOT_SIGNED_IN),
        WsError::Status(402) => NetError::Handshake(MSG_PLAN),
        WsError::Status(403 | 404) => NetError::Ended(MSG_NO_PROJECT),
        WsError::Full => NetError::Full(MSG_FULL),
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

// the waits before each attempt to replace a socket that lasted `lived`
fn reconnect_delays(lived: Duration) -> impl Iterator<Item = Duration> {
    // one that dropped young gets no immediate retry, or a server closing each upgrade would be hammered
    let now = (lived >= RECONNECT_MAX).then(|| {
        // without a random source the retry is only less spread
        let mut r = [0u8; 8];
        let _ = getrandom::fill(&mut r);
        Duration::from_micros(u64::from_le_bytes(r) % (RECONNECT_JITTER.as_micros() as u64 + 1))
    });
    now.into_iter()
        .chain(std::iter::successors(Some(RECONNECT_MIN), |d| {
            Some((*d * 2).min(RECONNECT_MAX))
        }))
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
    let mut opened = Instant::now();
    loop {
        if let Some((tx, mut rx)) = leg.take() {
            tokio::select! {
                () = direct::pump(&tx, &mut rx, &mut out_rx, &in_tx) => {}
                () = direct::ended(&k.handle) => return,
            }
        }
        for delay in reconnect_delays(opened.elapsed()) {
            tokio::select! {
                () = sleep(delay) => {}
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
                    opened = Instant::now();
                    break;
                }
                Err(WsError::Status(401..=404)) => return,
                Err(_) => {}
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
    Mismatch(PublicKeys),
}

// whose key a pin holds: a project proj cloud hosts, or a relay host machine of one account, whatever project it hosts now
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PinSlot {
    Project(String),
    Host { account: String, machine: String },
}

// one account on one server, as the first 16 hex digits of a keyed blake3 over the length-prefixed url and user id
pub fn account_tag(server_url: &str, user_id: &str) -> String {
    let url = server_url.trim().trim_end_matches('/');
    let mut h = blake3::Hasher::new_derive_key(ACCOUNT_TAG_CONTEXT);
    for field in [url, user_id] {
        h.update(&(field.len() as u64).to_le_bytes());
        h.update(field.as_bytes());
    }
    let mut t = hex(h.finalize().as_bytes());
    t.truncate(ACCOUNT_TAG_LEN);
    t
}

// a relay host met for the first time is verified by a code, and this machine itself unless it hosts that very project
fn needs_code(slot: &PinSlot, host: &PublicKeys, me: &PublicKeys, hosted: bool) -> bool {
    if host == me {
        !hosted
    } else {
        matches!(slot, PinSlot::Host { .. })
    }
}

// how the host of a running path session is known
struct Opened {
    app: PairStream,
    pin: PublicKeys,
    slot: PinSlot,
    // the code must be compared
    verify: bool,
    // this machine hosts the project itself, under this name
    own: Option<Name>,
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, what.to_owned())
}

// the host key each cloud project was first seen with, one 0600 file per project id in the state dir;
// relay host machines are pinned once verified by code, under cloud-pins/v3/<account tag>/<machine id>
pub struct Pins {
    dir: PathBuf,
}

impl Pins {
    pub fn new(state: &Path) -> Self {
        Self {
            dir: state.join(PINS_DIR).join(PINS_V3),
        }
    }

    pub fn discover() -> io::Result<Self> {
        Ok(Self::new(&Dirs::discover()?.state))
    }

    // the directory and file of a slot; every part is checked before it touches the disk
    fn place(&self, slot: &PinSlot) -> io::Result<(PathBuf, String)> {
        match slot {
            PinSlot::Project(project) => {
                check_id(project).map_err(|_| invalid("invalid project id"))?;
                Ok((self.dir.clone(), project.clone()))
            }
            PinSlot::Host { account, machine } => {
                let tag_ok = account.len() == ACCOUNT_TAG_LEN
                    && account
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
                if !tag_ok {
                    return Err(invalid("invalid account tag"));
                }
                check_id(machine).map_err(|_| invalid("invalid host machine id"))?;
                Ok((self.dir.join(account), machine.clone()))
            }
        }
    }

    // None when the project was never pinned; a damaged or loose pin is an error, never a fresh start
    pub fn pinned(&self, project: &str) -> io::Result<Option<PublicKeys>> {
        self.pinned_at(&PinSlot::Project(project.to_owned()))
    }

    pub fn pinned_at(&self, slot: &PinSlot) -> io::Result<Option<PublicKeys>> {
        let (dir, name) = self.place(slot)?;
        let path = dir.join(&name);
        for d in [&self.dir, &dir] {
            match check_private_dir(d) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e),
                Ok(()) => {}
            }
        }
        let f = match open_private(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let mut text = String::new();
        f.take(PIN_MAX_BYTES).read_to_string(&mut text)?;
        PublicKeys::from_export(&text).map(Some).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{} does not hold a pinned key; `proj trust reset-cloud PROJECT` clears it",
                    path.display()
                ),
            )
        })
    }

    pub fn check(&self, project: &str, key: &PublicKeys) -> io::Result<PinCheck> {
        self.check_at(&PinSlot::Project(project.to_owned()), key)
    }

    pub fn check_at(&self, slot: &PinSlot, key: &PublicKeys) -> io::Result<PinCheck> {
        Ok(match self.pinned_at(slot)? {
            None => PinCheck::New,
            Some(p) if p == *key => PinCheck::Match,
            Some(p) => PinCheck::Mismatch(p),
        })
    }

    pub fn pin(&self, project: &str, key: &PublicKeys) -> io::Result<()> {
        self.pin_at(&PinSlot::Project(project.to_owned()), key)
    }

    // writes a pin whatever was there; callers check first, so a mismatch is never overwritten
    pub fn pin_at(&self, slot: &PinSlot, key: &PublicKeys) -> io::Result<()> {
        let (dir, name) = self.place(slot)?;
        ensure_private_dir(&self.dir)?;
        ensure_private_dir(&dir)?;
        write_atomic(&dir, &name, key.export().as_bytes())
    }

    // true when a pin was removed
    pub fn reset(&self, project: &str) -> io::Result<bool> {
        self.reset_at(&PinSlot::Project(project.to_owned()))
    }

    // the host machine a relay project was verified with, if any
    pub fn bound(&self, project: &str) -> io::Result<Option<String>> {
        check_id(project).map_err(|_| invalid("invalid project id"))?;
        let dir = self.dir.join(BOUND_DIR);
        for d in [&self.dir, &dir] {
            match check_private_dir(d) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e),
                Ok(()) => {}
            }
        }
        let f = match open_private(&dir.join(project)) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let mut text = String::new();
        f.take(PIN_MAX_BYTES).read_to_string(&mut text)?;
        let machine = text.trim();
        check_id(machine).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the host binding of {project} is damaged; `proj trust reset-cloud {project}` clears it"),
            )
        })?;
        Ok(Some(machine.to_owned()))
    }

    // ties a relay project to the host machine it was verified with, so the server cannot swap it later
    pub fn bind(&self, project: &str, machine: &str) -> io::Result<()> {
        check_id(project).map_err(|_| invalid("invalid project id"))?;
        check_id(machine).map_err(|_| invalid("invalid host machine id"))?;
        if self.bound(project)?.as_deref() == Some(machine) {
            return Ok(());
        }
        let dir = self.dir.join(BOUND_DIR);
        ensure_private_dir(&self.dir)?;
        ensure_private_dir(&dir)?;
        write_atomic(&dir, project, format!("{machine}\n").as_bytes())
    }

    // true when a binding was removed
    pub fn unbind(&self, project: &str) -> io::Result<bool> {
        check_id(project).map_err(|_| invalid("invalid project id"))?;
        let dir = self.dir.join(BOUND_DIR);
        for d in [&self.dir, &dir] {
            match check_private_dir(d) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(e) => return Err(e),
                Ok(()) => {}
            }
        }
        match fs::remove_file(dir.join(project)) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub fn reset_at(&self, slot: &PinSlot) -> io::Result<bool> {
        let (dir, name) = self.place(slot)?;
        for d in [&self.dir, &dir] {
            match check_private_dir(d) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(e) => return Err(e),
                Ok(()) => {}
            }
        }
        match fs::remove_file(dir.join(name)) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }
}

pub(crate) fn mismatch_message(
    label: &str,
    project: &str,
    pinned: &PublicKeys,
    now: &PublicKeys,
) -> String {
    let label: String = label.chars().filter(|c| !c.is_control()).collect();
    format!(
        "warning: the host key of cloud project {label} ({project}) changed: pinned {}, the server now reports {}; \
         refusing to connect. If the change is expected, run `proj trust reset-cloud {project}`",
        pinned.fpr_hex(),
        now.fpr_hex()
    )
}

// a relay host machine is pinned for every project it hosts, so its key changing is about the machine
pub(crate) fn host_mismatch_message(
    label: &str,
    project: &str,
    machine: &str,
    pinned: &PublicKeys,
    now: &PublicKeys,
) -> String {
    let label: String = label.chars().filter(|c| !c.is_control()).collect();
    format!(
        "warning: the key of host machine {machine} of relay project {label} changed: pinned {}, the server now reports {}; \
         refusing to connect and keeping the pin. If the host machine was set up again, run `proj trust reset-cloud {project}`, \
         then join again and compare the code shown on the host",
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
    // the account's user id, looked up once when the stored account has none
    user: OnceLock<String>,
    // a relay host key seen on a dial that asked for the code; pinned only once both sides confirmed it
    tentative: Mutex<Option<(PinSlot, PublicKeys)>>,
    // what `connect_info` was just told, so the dial right after it need not ask again
    told: Mutex<Option<(Instant, ConnectInfo)>>,
    // where a redial that finds no room on the server says so
    bus: Option<Arc<UiBus>>,
    // where the sessions of this device are found
    dirs: Option<Dirs>,
    // a session of this dialer was hosted by this machine itself, which no other host may stand in for
    proven: AtomicBool,
    host_seen: Mutex<Option<SystemTime>>,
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
            user: OnceLock::new(),
            tentative: Mutex::new(None),
            told: Mutex::new(None),
            bus: None,
            dirs: Dirs::discover().ok(),
            proven: AtomicBool::new(false),
            host_seen: Mutex::new(None),
        }
    }

    pub fn with_bus(mut self, bus: Arc<UiBus>) -> Self {
        self.bus = Some(bus);
        self
    }

    pub fn with_pins(mut self, pins: Pins) -> Self {
        self.pins = Ok(pins);
        self
    }

    #[cfg(all(test, unix))]
    pub(crate) fn with_dirs(mut self, dirs: Dirs) -> Self {
        self.dirs = Some(dirs);
        self
    }

    // lets a front end watch which carrier each session runs on
    pub fn on_path(mut self, hook: PathHook) -> Self {
        self.paths = Some(hook);
        self
    }

    // the name this very project is hosted under by a session on this device. its keys prove the machine alone, and
    // a server could lead a join of another project to one it hosts
    fn own_host(&self) -> Option<Name> {
        let project = project_ref(&self.account.url, &self.project);
        let dirs = self.dirs.as_ref()?;
        let until = Instant::now() + OWN_WAIT;
        loop {
            if let Some(name) = Here::look(dirs).serves(&project) {
                return Some(name);
            }
            if Instant::now() >= until {
                return None;
            }
            thread::sleep(OWN_LOOK);
        }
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

    fn verdict(&self, key: &PublicKeys) -> Result<PinCheck, NetError> {
        self.verdict_at(&PinSlot::Project(self.project.clone()), key)
    }

    fn verdict_at(&self, slot: &PinSlot, key: &PublicKeys) -> Result<PinCheck, NetError> {
        self.pins()?.check_at(slot, key).map_err(NetError::Io)
    }

    // pins the key on the first successful connect; a pinned project, or one bound to a relay host, is left as it is
    fn remember(&self, key: &PublicKeys) -> Result<(), NetError> {
        if self.binding()?.is_some() {
            return Err(NetError::Ended(MSG_HOST_MOVED));
        }
        match self.verdict(key)? {
            PinCheck::New => self.pins()?.pin(&self.project, key).map_err(NetError::Io),
            PinCheck::Match | PinCheck::Mismatch(_) => Ok(()),
        }
    }

    fn user_id(&self) -> Result<String, NetError> {
        if !self.account.user_id.is_empty() {
            return Ok(self.account.user_id.clone());
        }
        if let Some(u) = self.user.get() {
            return Ok(u.clone());
        }
        let me = shard_retry(|| self.api().me()).map_err(api_error)?;
        if me.user.id.is_empty() {
            return Err(NetError::Ended(MSG_NO_USER));
        }
        Ok(self.user.get_or_init(|| me.user.id).clone())
    }

    // where the host key of this project is pinned: per project for proj cloud, per account and machine for a relay host
    pub fn slot(&self, host_machine: Option<&str>) -> Result<PinSlot, NetError> {
        match host_machine {
            None => Ok(PinSlot::Project(self.project.clone())),
            Some(m) => {
                check_id(m)?;
                Ok(PinSlot::Host {
                    account: account_tag(&self.account.url, &self.user_id()?),
                    machine: m.to_owned(),
                })
            }
        }
    }

    fn binding(&self) -> Result<Option<String>, NetError> {
        self.pins()?.bound(&self.project).map_err(NetError::Io)
    }

    // the slot the server's answer points at, refused when it is not the host machine this project was verified with
    pub fn checked_slot(&self, host_machine: Option<&str>) -> Result<PinSlot, NetError> {
        let slot = self.slot(host_machine)?;
        match (self.binding()?, &slot) {
            (None, _) => Ok(slot),
            (Some(bound), PinSlot::Host { machine, .. }) if *machine == bound => Ok(slot),
            (Some(_), _) => Err(NetError::Ended(MSG_HOST_MOVED)),
        }
    }

    fn bind(&self, slot: &PinSlot) -> Result<(), NetError> {
        match slot {
            PinSlot::Host { machine, .. } => self
                .pins()?
                .bind(&self.project, machine)
                .map_err(NetError::Io),
            PinSlot::Project(_) => Ok(()),
        }
    }

    fn refusal(&self, slot: &PinSlot, pinned: &PublicKeys, now: &PublicKeys) -> NetError {
        let m = match slot {
            PinSlot::Project(_) => mismatch_message(&self.label, &self.project, pinned, now),
            PinSlot::Host { machine, .. } => {
                host_mismatch_message(&self.label, &self.project, machine, pinned, now)
            }
        };
        NetError::Io(io::Error::new(io::ErrorKind::PermissionDenied, m))
    }

    fn told(&self) -> std::sync::MutexGuard<'_, Option<(Instant, ConnectInfo)>> {
        self.told.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn fetch_info(&self) -> Result<ConnectInfo, NetError> {
        check_id(&self.project)?;
        shard_retry(|| self.api().connect(&self.project)).map_err(api_error)
    }

    // the host key and role the server reports now; a key differing from the pinned one is refused
    pub fn connect_info(&self) -> Result<ConnectInfo, NetError> {
        let info = self.fetch_info()?;
        let slot = self.checked_slot(info.host_machine.as_deref())?;
        if let Some(key) = PublicKeys::from_export(&info.host_key)
            && let PinCheck::Mismatch(pinned) = self.verdict_at(&slot, &key)?
        {
            return Err(self.refusal(&slot, &pinned, &key));
        }
        *self.told() = Some((Instant::now(), info.clone()));
        Ok(info)
    }

    fn open(&self, me: &PublicKeys) -> Result<Opened, NetError> {
        // the relay names the host key and machine again below, which shows whether this went stale
        let told = self
            .told()
            .take()
            .filter(|(at, _)| at.elapsed() < TOLD_FRESH);
        let remembered = told.is_some();
        let info = match told {
            Some((_, info)) => info,
            None => self.fetch_info()?,
        };
        let pin =
            PublicKeys::from_export(&info.host_key).ok_or(NetError::Handshake(MSG_HOST_KEY))?;
        let slot = self.checked_slot(info.host_machine.as_deref())?;
        let proven = self.proven.load(Relaxed);
        let new = match self.verdict_at(&slot, &pin)? {
            PinCheck::Mismatch(_) => return Err(NetError::KeyMismatch),
            _ if proven && pin != *me => return Err(NetError::KeyMismatch),
            PinCheck::New => true,
            PinCheck::Match => false,
        };
        let url = self
            .account
            .cfg()
            .ws_url(&format!("/ws/projects/{}/guest", self.project));
        let token = self.account.token.clone();
        let (ports, ready) =
            rt::block_on(open_guest(url.clone(), token.clone())).map_err(NetError::Io)??;
        if PublicKeys::from_export(&ready.host_key).as_ref() != Some(&pin)
            || ready.host_machine != info.host_machine
        {
            if remembered {
                return self.open(me);
            }
            return Err(NetError::Handshake(MSG_KEY_CHANGED));
        }
        // looked for only now: the server answers once the host is online, which may be long after the dial began
        let own = (new && pin == *me).then(|| self.own_host()).flatten();
        let verify = new && needs_code(&slot, &pin, me, own.is_some());
        if verify && proven {
            return Err(NetError::Io(io::Error::new(
                io::ErrorKind::NotFound,
                MSG_NOT_YET,
            )));
        }
        self.embedded_host.store(ready.mode == "cloud", Relaxed);
        let WsPorts {
            link,
            text_tx,
            text_rx,
        } = ports;
        let (app, drv) = crate::sys::ipc::pair().map_err(NetError::Io)?;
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
        Ok(Opened {
            app,
            pin,
            slot,
            verify,
            own,
        })
    }

    fn tentative(&self) -> std::sync::MutexGuard<'_, Option<(PinSlot, PublicKeys)>> {
        self.tentative.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn host_seen(&self) -> std::sync::MutexGuard<'_, Option<SystemTime>> {
        self.host_seen.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn host_now(&self) -> Option<SystemTime> {
        let dirs = self.dirs.as_ref()?;
        host_since(dirs, &project_ref(&self.account.url, &self.project))
    }
}

impl Dialer for CloudDialer {
    fn dial(&self, id: &Identity, _how: Dial, me: &HsHello) -> Result<Session, NetError> {
        let opened = self.open(&id.public);
        if let Some(bus) = &self.bus {
            let full = matches!(opened, Err(NetError::Full(_)));
            bus.update(|s| {
                s.hints.retain(|h| *h != MSG_FULL);
                if full {
                    s.hint(MSG_FULL);
                }
            });
        }
        let Opened {
            app,
            pin,
            slot,
            verify,
            own,
        } = opened?;
        let me = HsHello {
            verify,
            ..me.clone()
        };
        let mut sess = dial_stream(app, id, Dial::Resume(pin.clone()), &me)?;
        sess.own &= !verify;
        if let Some(name) = own {
            if !sess.own || sess.hello.name != name {
                sess.link.close(CloseReason::Local);
                return Err(NetError::Handshake(MSG_LED_ASTRAY));
            }
            self.proven.store(true, Relaxed);
            *self.host_seen() = self.host_now();
        }
        if verify {
            *self.tentative() = Some((slot, pin));
        } else {
            *self.tentative() = None;
            if sess.own {
                return Ok(sess);
            }
            match slot {
                PinSlot::Project(_) => self.remember(&pin)?,
                PinSlot::Host { .. } => self.bind(&slot)?,
            }
        }
        Ok(sess)
    }

    fn host_came(&self) -> bool {
        if !self.proven.load(Relaxed) {
            return false;
        }
        let now = self.host_now();
        let seen = std::mem::replace(&mut *self.host_seen(), now);
        now.is_some() && now != seen
    }

    fn verifying(&self) -> bool {
        self.tentative().is_some()
    }

    fn verified(&self, host: &PublicKeys) -> Result<(), NetError> {
        let Some((slot, key)) = self.tentative().take() else {
            return Ok(());
        };
        if key != *host {
            return Err(NetError::KeyMismatch);
        }
        match self.verdict_at(&slot, &key)? {
            PinCheck::New => self.pins()?.pin_at(&slot, &key).map_err(NetError::Io)?,
            PinCheck::Match => {}
            PinCheck::Mismatch(_) => return Err(NetError::KeyMismatch),
        }
        self.bind(&slot)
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
    use crate::crypto::trust::test_keys;
    use serde_json::json;

    #[test]
    fn ready_frames_parse_with_optional_fields() {
        let key = test_keys(2).export();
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
            matches!(ws_error(WsError::Status(401)), NetError::Ended(m) if m.contains("proj login"))
        );
        assert!(
            matches!(ws_error(WsError::Status(402)), NetError::Handshake(m) if m.contains("paid plan"))
        );
        assert!(matches!(ws_error(WsError::Status(404)), NetError::Ended(_)));
        assert!(matches!(ws_error(WsError::Status(403)), NetError::Ended(_)));
        assert!(matches!(ws_error(WsError::Status(502)), NetError::Io(_)));
        assert!(matches!(ws_error(WsError::Timeout), NetError::Io(_)));
        assert!(matches!(
            api_error(ApiError::NotSignedIn),
            NetError::Ended(_)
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
        assert!(matches!(bye_error("revoked"), NetError::Ended(_)));
        assert!(matches!(bye_error("deleted"), NetError::Ended(_)));
        assert!(matches!(bye_error("plan"), NetError::Handshake(_)));
        assert!(matches!(bye_error("shutdown"), NetError::Io(_)));
    }

    #[test]
    fn a_full_project_is_refused_with_what_to_do_and_not_as_a_lost_connection() {
        let NetError::Full(m) = ws_error(WsError::Full) else {
            panic!("a full project is not told apart");
        };
        assert!(
            m.contains("too_many_sessions") && m.contains("proj status"),
            "{m}"
        );
    }

    #[test]
    fn only_this_machines_exact_keys_need_no_code_on_a_relay_host_met_first() {
        let (me, other) = (test_keys(3), test_keys(4));
        let slot = PinSlot::Host {
            account: "0123456789abcdef".into(),
            machine: "m1".into(),
        };
        assert!(!needs_code(&slot, &me, &me, true));
        assert!(needs_code(&slot, &other, &me, true));
        // the same x25519 key beside another kem key is another machine
        let half = PublicKeys::new(me.x, &other.kem[..]).unwrap();
        assert!(needs_code(&slot, &half, &me, true));
        assert!(!needs_code(
            &PinSlot::Project("p1".into()),
            &other,
            &me,
            true
        ));
        assert!(needs_code(&slot, &me, &me, false));
        assert!(needs_code(&PinSlot::Project("p1".into()), &me, &me, false));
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
    fn a_dropped_socket_is_reopened_at_once_and_then_backs_off() {
        let firsts: Vec<Duration> = (0..64)
            .map(|_| reconnect_delays(RECONNECT_MAX).next().unwrap())
            .collect();
        assert!(firsts.iter().all(|d| *d <= RECONNECT_JITTER), "{firsts:?}");
        assert!(firsts.iter().any(|d| *d != firsts[0]), "no jitter");
        let rest: Vec<u64> = reconnect_delays(Duration::from_secs(60))
            .skip(1)
            .take(6)
            .map(|d| d.as_millis() as u64)
            .collect();
        assert_eq!(rest, vec![500, 1000, 2000, 4000, 5000, 5000]);
    }

    #[test]
    fn a_socket_that_dropped_young_is_not_retried_at_once() {
        assert_eq!(
            reconnect_delays(Duration::from_millis(20)).next(),
            Some(RECONNECT_MIN)
        );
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
            let mut r = [0u8; 8];
            getrandom::fill(&mut r).unwrap();
            let d =
                std::env::temp_dir().join(format!("proj-pins-{}", crate::crypto::trust::hex(&r)));
            crate::sys::private::create_new_dir(&d).unwrap();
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

    #[cfg(unix)]
    #[test]
    fn the_first_key_is_pinned_privately_and_a_matching_key_passes() {
        let t = TmpState::new();
        let pins = Pins::new(&t.0);
        let key = test_keys(3);
        assert_eq!(pins.check("p1", &key).unwrap(), PinCheck::New);
        assert_eq!(pins.pinned("p1").unwrap(), None);
        pins.pin("p1", &key).unwrap();
        assert_eq!(pins.pinned("p1").unwrap(), Some(key.clone()));
        assert_eq!(pins.check("p1", &key).unwrap(), PinCheck::Match);
        let file = t.0.join(PINS_DIR).join(PINS_V3).join("p1");
        assert_eq!(crate::sys::mode_of(&file) & 0o777, 0o600);
        assert!(fs::read_to_string(&file).unwrap().starts_with("proj-pub3:"));
        assert_eq!(crate::sys::mode_of(t.0.join(PINS_DIR)) & 0o777, 0o700);
        assert_eq!(
            crate::sys::mode_of(t.0.join(PINS_DIR).join(PINS_V3)) & 0o777,
            0o700
        );
        assert_eq!(pins.check("p2", &key).unwrap(), PinCheck::New);
    }

    #[test]
    fn a_different_key_is_refused_with_both_fingerprints_and_the_reset_hint() {
        let t = TmpState::new();
        let (old, new) = (test_keys(3), test_keys(4));
        let d = CloudDialer::new(account(), "p1".into(), "proj.sh/web".into())
            .with_pins(Pins::new(&t.0));
        d.remember(&old).unwrap();
        assert_eq!(d.verdict(&old).unwrap(), PinCheck::Match);
        assert_eq!(d.verdict(&new).unwrap(), PinCheck::Mismatch(old.clone()));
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
        let (old, new) = (test_keys(3), test_keys(4));
        assert!(!pins.reset("p1").unwrap());
        pins.pin("p1", &old).unwrap();
        pins.pin("p2", &old).unwrap();
        assert_eq!(
            pins.check("p1", &new).unwrap(),
            PinCheck::Mismatch(old.clone())
        );
        assert!(pins.reset("p1").unwrap());
        assert!(!pins.reset("p1").unwrap());
        assert_eq!(pins.check("p1", &new).unwrap(), PinCheck::New);
        pins.pin("p1", &new).unwrap();
        assert_eq!(pins.check("p1", &new).unwrap(), PinCheck::Match);
        assert_eq!(pins.check("p2", &old).unwrap(), PinCheck::Match);
    }

    #[cfg(unix)]
    #[test]
    fn a_damaged_or_loose_pin_is_an_error_and_bad_ids_never_reach_the_disk() {
        let t = TmpState::new();
        let pins = Pins::new(&t.0);
        pins.pin("p1", &test_keys(3)).unwrap();
        let file = t.0.join(PINS_DIR).join(PINS_V3).join("p1");
        fs::write(&file, b"garbage").unwrap();
        crate::sys::chmod(&file, 0o600).unwrap();
        assert_eq!(
            pins.pinned("p1").unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        // a bare x25519 key from before protocol 3 is not a pin
        fs::write(&file, crate::crypto::trust::PeerKey([3; 32]).to_b64()).unwrap();
        assert_eq!(
            pins.pinned("p1").unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        fs::write(
            t.0.join(PINS_DIR).join("p2"),
            crate::crypto::trust::PeerKey([3; 32]).to_b64(),
        )
        .unwrap();
        assert_eq!(pins.pinned("p2").unwrap(), None);
        crate::sys::chmod(&file, 0o644).unwrap();
        assert_eq!(
            pins.pinned("p1").unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        for bad in ["", "../x", "a/b"] {
            assert!(pins.pin(bad, &test_keys(3)).is_err());
            assert!(pins.pinned(bad).is_err());
            assert!(pins.reset(bad).is_err());
        }
    }

    fn relay_account(user: &str) -> Account {
        Account {
            user_id: user.into(),
            ..account()
        }
    }

    fn relay_dialer(t: &TmpState, user: &str, project: &str) -> CloudDialer {
        CloudDialer::new(relay_account(user), project.into(), "proj.sh/web".into())
            .with_pins(Pins::new(&t.0))
    }

    #[test]
    fn ready_frames_name_the_relay_host_machine() {
        let key = test_keys(2).export();
        let relay = json!({"t": "ready", "session": "s1", "mode": "relay", "host_key": key,
            "host_machine": "m-1"})
        .to_string();
        match parse_frame(&relay) {
            Frame::Ready(r) => assert_eq!(r.host_machine.as_deref(), Some("m-1")),
            other => panic!("{other:?}"),
        }
        let cloud = json!({"t": "ready", "session": "s1", "mode": "cloud", "host_key": key,
            "host_machine": null})
        .to_string();
        match parse_frame(&cloud) {
            Frame::Ready(r) => assert_eq!(r.host_machine, None),
            other => panic!("{other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_relay_host_pin_belongs_to_the_account_and_machine_not_the_project() {
        let t = TmpState::new();
        let host = test_keys(3);
        let a = relay_dialer(&t, "u1", "p1");
        let slot = a.slot(Some("m1")).unwrap();
        assert_eq!(a.slot(None).unwrap(), PinSlot::Project("p1".into()));
        *a.tentative() = Some((slot.clone(), host.clone()));
        a.verified(&host).unwrap();

        // a relay session gets a new project id each time; its host machine stays pinned
        let b = relay_dialer(&t, "u1", "p2");
        assert_eq!(b.slot(Some("m1")).unwrap(), slot);
        assert_eq!(b.verdict_at(&slot, &host).unwrap(), PinCheck::Match);
        assert_eq!(Pins::new(&t.0).pinned("p2").unwrap(), None);
        // another account, server or machine is pinned on its own
        let other_user = relay_dialer(&t, "u2", "p2").slot(Some("m1")).unwrap();
        assert_ne!(other_user, slot);
        assert_eq!(b.verdict_at(&other_user, &host).unwrap(), PinCheck::New);
        assert_eq!(
            b.verdict_at(&b.slot(Some("m2")).unwrap(), &host).unwrap(),
            PinCheck::New
        );
        assert_ne!(
            account_tag("https://proj.sh", "u1"),
            account_tag("https://proj.example.com", "u1")
        );
        assert_eq!(
            account_tag("https://proj.sh/", "u1"),
            account_tag("https://proj.sh", "u1")
        );

        let PinSlot::Host { account: tag, .. } = &slot else {
            panic!("{slot:?}");
        };
        assert_eq!(tag.len(), ACCOUNT_TAG_LEN);
        let file = t.0.join(PINS_DIR).join(PINS_V3).join(tag).join("m1");
        assert_eq!(crate::sys::mode_of(&file) & 0o777, 0o600);
        assert_eq!(
            crate::sys::mode_of(t.0.join(PINS_DIR).join(PINS_V3).join(tag)) & 0o777,
            0o700
        );
        assert!(b.slot(Some("../m")).is_err());
        assert!(
            Pins::new(&t.0)
                .pinned_at(&PinSlot::Host {
                    account: "../../etc".into(),
                    machine: "m1".into(),
                })
                .is_err()
        );
    }

    #[test]
    fn the_tentative_pin_is_written_only_once_both_sides_confirmed_the_code() {
        let t = TmpState::new();
        let (host, other) = (test_keys(3), test_keys(4));
        let d = relay_dialer(&t, "u1", "p1");
        let slot = d.slot(Some("m1")).unwrap();
        assert!(!d.verifying());
        d.verified(&host).unwrap();
        assert_eq!(
            Pins::new(&t.0).pinned_at(&slot).unwrap(),
            None,
            "nothing tentative"
        );

        // what a dial that asked for the code leaves behind
        *d.tentative() = Some((slot.clone(), host.clone()));
        assert!(d.verifying());
        assert_eq!(
            Pins::new(&t.0).pinned_at(&slot).unwrap(),
            None,
            "a dial alone pins nothing"
        );
        // the session's key is not the one the dial saw: nothing is pinned and the attempt is spent
        assert!(matches!(d.verified(&other), Err(NetError::KeyMismatch)));
        assert!(!d.verifying());
        assert_eq!(Pins::new(&t.0).pinned_at(&slot).unwrap(), None);

        *d.tentative() = Some((slot.clone(), host.clone()));
        d.verified(&host).unwrap();
        assert!(!d.verifying());
        assert_eq!(Pins::new(&t.0).pinned_at(&slot).unwrap(), Some(host));
    }

    #[test]
    fn a_relay_host_key_that_changed_is_refused_and_the_pin_is_kept() {
        let t = TmpState::new();
        let (old, new) = (test_keys(3), test_keys(4));
        let d = relay_dialer(&t, "u1", "p1");
        let slot = d.slot(Some("m1")).unwrap();
        Pins::new(&t.0).pin_at(&slot, &old).unwrap();
        assert_eq!(
            d.verdict_at(&slot, &new).unwrap(),
            PinCheck::Mismatch(old.clone())
        );
        *d.tentative() = Some((slot.clone(), new.clone()));
        assert!(matches!(d.verified(&new), Err(NetError::KeyMismatch)));
        assert_eq!(Pins::new(&t.0).pinned_at(&slot).unwrap(), Some(old.clone()));
        let NetError::Io(e) = d.refusal(&slot, &old, &new) else {
            panic!("expected an io error");
        };
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        let m = e.to_string();
        assert!(
            m.contains(&old.fpr_hex()) && m.contains(&new.fpr_hex()),
            "{m}"
        );
        assert!(
            m.contains("m1") && m.contains("proj trust reset-cloud p1"),
            "{m}"
        );
        assert!(m.contains("keeping the pin"), "{m}");
        assert!(Pins::new(&t.0).reset_at(&slot).unwrap());
        assert_eq!(d.verdict_at(&slot, &new).unwrap(), PinCheck::New);
    }

    #[test]
    fn a_project_verified_on_a_relay_host_refuses_a_server_that_drops_or_swaps_the_host() {
        let t = TmpState::new();
        let (host, attacker) = (test_keys(3), test_keys(4));
        let d = relay_dialer(&t, "u1", "p1");
        let slot = d.slot(Some("m1")).unwrap();
        assert_eq!(d.checked_slot(None).unwrap(), PinSlot::Project("p1".into()));
        *d.tentative() = Some((slot.clone(), host.clone()));
        d.verified(&host).unwrap();
        assert_eq!(Pins::new(&t.0).bound("p1").unwrap().as_deref(), Some("m1"));

        // the server now says proj cloud hosts it, with its own key: nothing is pinned on first use
        let moved = |r: Result<PinSlot, NetError>| matches!(r, Err(NetError::Ended(m)) if m == MSG_HOST_MOVED);
        assert!(moved(d.checked_slot(None)));
        assert!(matches!(d.remember(&attacker), Err(NetError::Ended(_))));
        assert_eq!(Pins::new(&t.0).pinned("p1").unwrap(), None);
        // or names another machine, unpinned, so a dial would only ask for a code
        assert!(moved(d.checked_slot(Some("m2"))));
        assert_eq!(d.checked_slot(Some("m1")).unwrap(), slot);
        assert!(MSG_HOST_MOVED.contains("proj trust reset-cloud PROJECT"));

        // a fresh dialer reads the binding from disk; other projects are not bound
        let again = relay_dialer(&t, "u1", "p1");
        assert!(moved(again.checked_slot(None)));
        assert!(relay_dialer(&t, "u1", "p2").checked_slot(None).is_ok());

        #[cfg(unix)]
        {
            let file = t.0.join(PINS_DIR).join(PINS_V3).join(BOUND_DIR).join("p1");
            assert_eq!(crate::sys::mode_of(&file) & 0o777, 0o600);
        }
        assert!(Pins::new(&t.0).unbind("p1").unwrap());
        assert!(!Pins::new(&t.0).unbind("p1").unwrap());
        assert!(again.checked_slot(None).is_ok());
        assert!(Pins::new(&t.0).bind("../p", "m1").is_err());
        assert!(Pins::new(&t.0).bind("p3", "m/1").is_err());
    }

    #[test]
    fn the_account_tag_separates_its_fields() {
        assert_ne!(
            account_tag("https://a.example", "bc"),
            account_tag("https://a.exampleb", "c")
        );
        assert_ne!(
            account_tag("https://proj.sh", "u1"),
            account_tag("https://proj.sh", "u2")
        );
        let t = account_tag("https://proj.sh", "u1");
        assert_eq!(t.len(), ACCOUNT_TAG_LEN);
        assert!(t.bytes().all(|b| b.is_ascii_hexdigit()));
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
