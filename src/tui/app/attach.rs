use super::route::Started;
use crate::{
    cli::{
        ApproveFn, ForgetFn, ctl_handler, guest_approvals, host_approve, host_forget, node_spec,
        transport_of,
    },
    cloud::{
        self,
        dialer::CloudDialer,
        driver::PathHandle,
        path::CarrierId,
        relay_host::{self, RelayCfg},
        rt,
    },
    config::{self, Dirs, GuestCfg},
    crypto::{
        approvals::Approvals,
        trust::{Identity, PeerKey, PublicKeys, Trust},
    },
    ctl, doctor, links,
    loops::{Here, Joining},
    net::conn::NetError,
    peer::{Transport, live::NodeSpec},
    proto::{Name, hs::Role},
    settings,
    tui::{ConnState, GitUi, PeerPath, PeerView, UiBus, UiCmd, UiSnapshot, Via, unescape},
};
use crossbeam_channel::{Receiver, Sender, bounded, never};
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::fs;
use std::{
    collections::{HashMap, HashSet},
    io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    thread,
};

const RECENT_FILE: &str = "consoles.json";
const RECENT_MAX: usize = 12;
const RECENT_BYTES: u64 = 256 << 10;
const CMD_QUEUE: usize = 16;
const CMD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

static PATH_IDS: AtomicU64 = AtomicU64::new(1);

fn fields(line: &str) -> (&str, HashMap<&str, String>) {
    let mut it = line.split_whitespace();
    let kind = it.next().unwrap_or("");
    let map = it
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k, unescape(v)))
        .collect();
    (kind, map)
}

fn num(m: &HashMap<&str, String>, k: &str) -> u64 {
    m.get(k).and_then(|v| v.parse().ok()).unwrap_or(0)
}

fn fpr(hex: &str) -> [u8; 8] {
    let mut out = [0u8; 8];
    for (i, b) in out.iter_mut().enumerate() {
        *b = hex
            .get(i * 2..i * 2 + 2)
            .and_then(|h| u8::from_str_radix(h, 16).ok())
            .unwrap_or(0);
    }
    out
}

fn sas(text: &str) -> [u8; 8] {
    let mut out = [b'?'; 8];
    for (i, b) in text.bytes().filter(|b| *b != b'-').take(8).enumerate() {
        out[i] = b;
    }
    out
}

fn state(m: &HashMap<&str, String>) -> ConnState {
    match m.get("state").map(String::as_str) {
        Some("discovering") => ConnState::Discovering,
        Some("handshaking") => ConnState::Handshaking,
        Some("pairing") => ConnState::Pairing {
            sas: sas(m.get("sas").map_or("", String::as_str)),
        },
        Some("syncing") => ConnState::Syncing {
            done: num(m, "done"),
            total: num(m, "total"),
        },
        Some("live") => ConnState::Live,
        Some("disconnected") => ConnState::Disconnected {
            since_ms: num(m, "since_ms"),
            reason: m.get("reason").cloned(),
        },
        _ => ConnState::Waiting,
    }
}

// the inverse of `tui::report`: builds a read-only snapshot from a status reply; feed rows and notices are not in the report
pub fn parse_report(text: &str) -> Option<UiSnapshot> {
    let mut snap: Option<UiSnapshot> = None;
    for line in text.lines() {
        let (kind, m) = fields(line);
        if kind == "session" {
            let role = if m.get("role").map(String::as_str) == Some("host") {
                Role::Host
            } else {
                Role::Guest
            };
            let mut s = UiSnapshot::new(role);
            s.project = m.get("project").and_then(|p| Name::new(p).ok());
            s.root = m.get("root").map(PathBuf::from);
            s.listen = m.get("listen").and_then(|a| a.parse().ok());
            s.host_addr = m.get("host").cloned();
            s.serves = m.get("serves").cloned();
            s.mount = m.get("mount").map(PathBuf::from);
            s.mounted = m.get("mounted").is_some_and(|v| v == "true");
            snap = Some(s);
            continue;
        }
        let Some(s) = snap.as_mut() else { continue };
        match kind {
            "peer" => {
                let id = num(&m, "id");
                let name = m.get("name").and_then(|n| Name::new(n).ok());
                if let Some(name) = name {
                    s.peers.push(PeerView {
                        id,
                        name,
                        fpr: fpr(m.get("fpr").map_or("", String::as_str)),
                        state: state(&m),
                        rtt_us: num(&m, "rtt_us") as u32,
                    });
                    if m.contains_key("tx") {
                        let io = s.peer_io(id);
                        io.tx = num(&m, "tx");
                        io.rx = num(&m, "rx");
                        io.pending = num(&m, "pending") as u32;
                    }
                }
            }
            "stats" => {
                let st = &mut s.stats;
                st.files = num(&m, "files");
                st.cached_bytes = num(&m, "cached_bytes");
                st.cache_cap = num(&m, "cache_cap");
                st.fetches = num(&m, "fetches");
                st.commits = num(&m, "commits");
                st.merged = num(&m, "merged");
                st.refused = num(&m, "refused");
                st.tx = num(&m, "tx");
                st.rx = num(&m, "rx");
                st.inject_backlog = num(&m, "inject_backlog") as u32;
                st.skew_ms = m.get("skew_ms").and_then(|v| v.parse().ok()).unwrap_or(0);
            }
            "guest" => {
                let g = &mut s.guest;
                g.hits = num(&m, "hits");
                g.misses = num(&m, "misses");
                g.inflight = num(&m, "inflight") as u32;
                g.prefetch_done = num(&m, "prefetch_done");
                g.prefetch_total = num(&m, "prefetch_total");
                g.passthrough = m.get("passthrough").is_some_and(|v| v == "true");
                g.ram_cap = num(&m, "ram_cap");
                g.ram_bytes = num(&m, "ram_bytes");
                g.ram_hits = num(&m, "ram_hits");
                g.ram_misses = num(&m, "ram_misses");
                g.ram_evictions = num(&m, "ram_evictions");
            }
            "gitclaim" => {
                s.git = match m.get("state").map(String::as_str) {
                    Some("free") => GitUi::Free,
                    Some("held") => GitUi::Held,
                    Some("busy") => GitUi::Busy(m.get("holder").cloned().unwrap_or_default()),
                    _ => GitUi::Off,
                };
            }
            _ => {}
        }
    }
    snap
}

// every live session of this user, by asking each control socket for its status
pub fn scan(dirs: &Dirs) -> Vec<UiSnapshot> {
    ctl::reports(&dirs.ctl_sockets(), &never())
        .iter()
        .filter_map(|(_, t)| parse_report(t))
        .collect()
}

// the session whose root or mount is `root`
pub fn find(list: Vec<UiSnapshot>, root: &Path) -> Option<UiSnapshot> {
    let same = |p: &Option<PathBuf>| p.as_deref().is_some_and(|p| p == root);
    list.into_iter().find(|s| same(&s.root) || same(&s.mount))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LocalIndex {
    // project id -> a directory linked to it on this machine
    pub by_id: HashMap<String, PathBuf>,
    // project name -> the root of a session running here
    pub by_name: HashMap<String, PathBuf>,
    // project names a session hosts or mounts right now
    pub live: HashSet<String>,
}

impl LocalIndex {
    pub fn path_of(&self, id: &str, name: &str) -> Option<&PathBuf> {
        self.by_id.get(id).or_else(|| self.by_name.get(name))
    }
}

pub fn local_index(dirs: &Dirs) -> LocalIndex {
    let mut ix = LocalIndex::default();
    for l in links::list(dirs).unwrap_or_default() {
        ix.by_id.insert(l.project_id, l.path);
    }
    for r in load_recent(dirs) {
        if let Some(id) = r.id {
            ix.by_id.entry(id).or_insert(r.path);
        }
    }
    for s in scan(dirs) {
        let Some(name) = s.project.as_ref().map(|n| n.as_str().to_owned()) else {
            continue;
        };
        // the folder a project is hosted from stands before a mount of it
        if let Some(p) = s.root.clone() {
            ix.by_name.insert(name.clone(), p);
        } else if let Some(p) = s.mount.clone() {
            ix.by_name.entry(name.clone()).or_insert(p);
        }
        ix.live.insert(name);
    }
    ix
}

pub enum AttachReq {
    Session(PathBuf),
    Index,
}

pub enum AttachResp {
    Session(Option<Box<UiSnapshot>>),
    Index(Box<LocalIndex>),
}

// socket reads can block for seconds on a dead peer, so they never run on the interface thread
pub struct AttachWorker {
    tx: Sender<AttachReq>,
    pub rx: Receiver<AttachResp>,
}

impl AttachWorker {
    pub fn spawn(dirs: Dirs) -> io::Result<Self> {
        let (tx, req_rx) = bounded::<AttachReq>(4);
        let (out, rx) = bounded::<AttachResp>(4);
        thread::Builder::new()
            .name("proj-attach".into())
            .spawn(move || {
                while let Ok(r) = req_rx.recv() {
                    let resp = match r {
                        AttachReq::Session(root) => {
                            AttachResp::Session(find(scan(&dirs), &root).map(Box::new))
                        }
                        AttachReq::Index => AttachResp::Index(Box::new(local_index(&dirs))),
                    };
                    if out.send(resp).is_err() {
                        return;
                    }
                }
            })?;
        Ok(Self { tx, rx })
    }

    // a full queue means a read is already running
    pub fn ask(&self, r: AttachReq) -> bool {
        self.tx.try_send(r).is_ok()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recent {
    pub path: PathBuf,
    pub name: String,
    #[serde(default)]
    pub id: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct RecentFile {
    #[serde(default)]
    recent: Vec<Recent>,
}

pub fn load_recent(dirs: &Dirs) -> Vec<Recent> {
    let raw = config::read_private(&dirs.state.join(RECENT_FILE), RECENT_BYTES).unwrap_or_default();
    serde_json::from_slice::<RecentFile>(&raw)
        .map(|f| f.recent)
        .unwrap_or_default()
}

// newest first, one entry per directory
pub fn remember(dirs: &Dirs, r: Recent) -> io::Result<()> {
    let mut list = load_recent(dirs);
    list.retain(|x| x.path != r.path);
    list.insert(0, r);
    list.truncate(RECENT_MAX);
    let json = serde_json::to_vec_pretty(&RecentFile { recent: list }).map_err(io::Error::other)?;
    config::write_private(&dirs.state, RECENT_FILE, &json)
}

// ---- cloud and relay sessions started from the console ----

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CloudStart {
    // `proj host --cloud`: serve this folder through the cloud relay; an empty name uses the folder's
    Host {
        root: PathBuf,
        name: String,
    },
    // `proj join --cloud`: mount a cloud or relay project by name or id
    Join {
        project: String,
        mount: Option<PathBuf>,
    },
}

impl CloudStart {
    pub fn label(&self) -> String {
        match self {
            CloudStart::Host { root, name } if name.is_empty() => format!(
                "hosting {} on proj cloud",
                config::project_name(root).as_str()
            ),
            CloudStart::Host { name, .. } => format!("hosting {name} on proj cloud"),
            CloudStart::Join { project, .. } => format!("joining {project} from proj cloud"),
        }
    }
}

// scheme and trailing slash stripped, for labels
fn url_host(url: &str) -> &str {
    url.split("://").nth(1).unwrap_or(url).trim_end_matches('/')
}

fn net_text(e: NetError) -> String {
    match e {
        NetError::Handshake(m) | NetError::Ended(m) | NetError::Full(m) => m.to_owned(),
        NetError::Io(e) => e.to_string(),
        NetError::KeyMismatch => "the project host's key does not match".to_owned(),
        other => format!("{other:?}"),
    }
}

// mirrors the carrier a path session runs on into the snapshot, for as long as the session lives
fn watch_path(bus: Arc<UiBus>, peer: Option<[u8; 8]>, h: PathHandle, cloud_mode: bool) {
    let id = PATH_IDS.fetch_add(1, Ordering::Relaxed);
    let _ = rt::spawn(async move {
        let mut w = h.watch();
        let mut last: Option<Option<Via>> = None;
        loop {
            let st = *w.borrow();
            let via = st.via.map(|c| match c {
                CarrierId::Direct => Via::Direct,
                CarrierId::Relay if cloud_mode => Via::Cloud,
                CarrierId::Relay => Via::Relay,
            });
            let moved = last != Some(via);
            last = Some(via);
            let now = crate::tui::now_ms();
            bus.update(|s| {
                let since = s
                    .paths
                    .iter()
                    .find(|p| p.id == id)
                    .filter(|_| !moved)
                    .map_or(now, |p| p.since_ms);
                let p = PeerPath {
                    id,
                    peer,
                    via,
                    rtt_us: st.rtt_us.unwrap_or(0),
                    relay_up: st.relay_up,
                    direct_up: st.direct_up,
                    upgradable: !cloud_mode,
                    since_ms: since,
                };
                match s.paths.iter_mut().find(|x| x.id == id) {
                    Some(x) => *x = p,
                    None => s.paths.push(p),
                }
            });
            if w.changed().await.is_err() {
                break;
            }
        }
        bus.update(|s| s.paths.retain(|p| p.id != id));
    });
}

// the mounting checks of `proj doctor` that fail or warn, each with its fix, for a join that could not mount
pub fn mount_help(dirs: &Dirs, mount: Option<&Path>) -> Vec<String> {
    let checks = doctor::run(
        dirs,
        &doctor::Opts {
            mount: mount.map(Path::to_path_buf),
            allow_other: false,
        },
    );
    mount_lines(&checks)
}

pub fn mount_lines(checks: &[doctor::Check]) -> Vec<String> {
    let mut out = Vec::new();
    for c in checks.iter().filter(|c| {
        doctor::group(c.name) == "Mounting"
            && matches!(c.level, doctor::Level::Warn | doctor::Level::Fail)
    }) {
        out.push(format!(
            "{}: {}",
            c.name,
            crate::tui::view::clean(&c.detail, 200)
        ));
        if let Some(f) = &c.fix {
            out.push(format!("  fix: {}", crate::tui::view::clean(f, 200)));
        }
    }
    out
}

fn with_help(msg: String, help: Vec<String>) -> String {
    if help.is_empty() {
        msg
    } else {
        format!("{msg}\n{}", help.join("\n"))
    }
}

// sends an error when the session thread ends without a result, also on a panic
struct DoneGuard(Option<Sender<io::Result<()>>>);

impl DoneGuard {
    fn finish(mut self, r: io::Result<()>) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(r);
        }
    }
}

impl Drop for DoneGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(Err(io::Error::other("the session stopped unexpectedly")));
        }
    }
}

fn spawn_work(
    work: impl FnOnce() -> io::Result<()> + Send + 'static,
) -> Result<(Receiver<io::Result<()>>, thread::JoinHandle<()>), String> {
    let (tx, rx) = bounded(1);
    let h = thread::Builder::new()
        .name("proj-session".into())
        .spawn(move || {
            let g = DoneGuard(Some(tx));
            g.finish(work());
        })
        .map_err(|e| format!("cannot start the session thread: {e}"))?;
    Ok((rx, h))
}

fn serve_ctl(
    dirs: &Dirs,
    role: &str,
    id: &str,
    bus: &Arc<UiBus>,
    forget: ForgetFn,
    approve: Option<ApproveFn>,
    cmds: Option<Sender<UiCmd>>,
) -> io::Result<ctl::CtlServer> {
    let paths = dirs.ctl_socket_candidates(role, id)?;
    ctl::serve_first(
        &paths,
        ctl_handler(bus.clone(), forget, approve, None, cmds),
    )
}

fn host_cloud(dirs: &Dirs, root: &Path, name: &str) -> Result<Started, String> {
    let root = crate::sys::paths::canonicalize(root)
        .map_err(|e| format!("project root {}: {e}", root.display()))?;
    if !root.is_dir() {
        return Err(format!(
            "project root {} is not a directory",
            root.display()
        ));
    }
    let identity = Arc::new(
        Identity::load_or_create(dirs.trust_dir()).map_err(|e| format!("identity key: {e}"))?,
    );
    let approvals =
        Arc::new(Approvals::load(dirs.trust_dir()).map_err(|e| format!("approvals store: {e}"))?);
    let vouch = settings::load_default()
        .map(|(s, _)| s.relay_vouch())
        .unwrap_or_default();
    let acct = cloud::require_account(dirs).map_err(|e| e.to_string())?;
    let pname = if name.trim().is_empty() {
        config::project_name(&root).as_str().to_owned()
    } else {
        name.trim().to_owned()
    };
    Here::look(dirs).refuse_host(&root, &pname)?;
    let proj_name = Name::new(&pname).unwrap_or_else(|_| config::project_name(&root));
    let (bus, wake) = UiBus::new(Role::Host);
    bus.update(|s| {
        s.project = Some(proj_name.clone());
        s.root = Some(root.clone());
    });
    let (cmd_tx, cmd_rx) = bounded(CMD_QUEUE);
    let (hctl_tx, hctl_rx) = bounded(4);
    // the root's control socket is held before anything is registered: a second host of it fails here, so
    // it never gets far enough to end the first one's project
    let ctl = serve_ctl(
        dirs,
        "host",
        &config::path_id(&root),
        &bus,
        host_forget(hctl_tx.clone()),
        Some(host_approve(hctl_tx)),
        Some(cmd_tx.clone()),
    )
    .map_err(|e| format!("control socket: {e}"))?;
    let project =
        cloud::session::register_relay_project(&acct, &pname).map_err(|e| e.to_string())?;
    let approvals = relay_host::host_approvals(&approvals, &acct, &pname);
    let label = format!("{}/{}", url_host(&acct.url), project.name);
    bus.update(|s| {
        s.host_addr = Some(label);
        s.serves = Some(cloud::session::project_ref(&acct.url, &project.id));
    });
    // dropped on every way out, including the early errors below
    let end = cloud::session::EndGuard::new(dirs, &acct, &root, &project.id);
    let _ = links::record(dirs, &root, &project.id, &project.name, &acct.url);
    let state_dir = dirs.project_dir(&root);
    config::ensure_private_dir(&state_dir).map_err(|e| format!("project state directory: {e}"))?;
    let spec = node_spec(
        dirs,
        &bus,
        identity.clone(),
        approvals.clone(),
        config::machine_name(None)?,
        root.clone(),
        project.id.clone(),
        Transport::Relay,
        Some(acct.clone()),
    );
    let (end_dirs, end_project, end_key) = (
        dirs.clone(),
        project.id.clone(),
        cloud::sandbox::project_key(&project),
    );
    let (front, relay) = relay_host::start(RelayCfg {
        account: acct,
        project_id: project.id,
        project: proj_name.clone(),
        identity,
        approvals,
        vouch,
        bus: bus.clone(),
        quit: cmd_tx.clone(),
    })
    .map_err(|e| format!("cloud connection: {e}"))?;
    let hb = bus.clone();
    relay.watch_paths(Arc::new(move |k: PeerKey, h: PathHandle| {
        watch_path(hb.clone(), Some(k.fpr()), h, false)
    }));
    let mut cfg = crate::host::HostCfg::new(root, dirs.config.clone(), state_dir);
    cfg.project = Some(proj_name);
    cfg.front = front;
    cfg.ctl = Some(hctl_rx);
    cfg.peer = Some(spec);
    let (b, r) = (bus.clone(), relay.clone());
    let (done, handle) = spawn_work(move || {
        let out = crate::host::run(cfg, b.clone(), cmd_rx);
        r.stop();
        // a relay project exists only while its host does; one that went to another host, or that `proj stop
        // --keep` lets go of, is not deleted
        end.finish(
            r.deposed() || b.read().keep_relay,
            out.is_err() || r.fatal().is_some(),
        );
        if !cloud::sandbox::boxes_for_project(&end_dirs, &end_project, &end_key).is_empty() {
            b.update(|s| {
                s.hint("sandbox boxes still use this project; list them with `proj sandbox ls`")
            });
        }
        match r.fatal() {
            Some(why) => Err(io::Error::other(why)),
            None => out,
        }
    })?;
    Ok(Started {
        bus,
        wake,
        cmds: cmd_tx,
        done,
        keep: Box::new((ctl, relay, handle)),
    })
}

#[cfg(unix)]
fn force_unmount(at: &Path) {
    let mut cmd = if cfg!(target_os = "macos") {
        let mut c = std::process::Command::new("diskutil");
        c.args(["unmount", "force"]);
        c
    } else {
        let mut c = std::process::Command::new("fusermount3");
        c.arg("-uz");
        c
    };
    let _ = cmd
        .arg(at)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

#[cfg(windows)]
fn prepare_mount(p: &Path) -> io::Result<PathBuf> {
    crate::cli::prepare_mount(p)
}

// an existing or new empty directory to mount on, with a stale mount cleared first
#[cfg(unix)]
fn prepare_mount(p: &Path) -> io::Result<PathBuf> {
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()?.join(p)
    };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    crate::guest::fs::clear_stale(&abs);
    if let Err(e) = fs::symlink_metadata(&abs)
        && doctor::is_dead_mount(&e)
    {
        force_unmount(&abs);
    }
    if let Some((_, why, fix)) = doctor::mount_point_problem(&abs) {
        let fix = fix.map(|f| format!(" (fix: {f})")).unwrap_or_default();
        return Err(io::Error::other(format!(
            "mount point {} {why}{fix}",
            abs.display()
        )));
    }
    doctor::remove_finder_litter(&abs);
    if !abs.exists() {
        fs::create_dir_all(&abs)?;
    }
    crate::sys::paths::canonicalize(&abs)
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn run_guest(
    cfg: GuestCfg,
    bus: Arc<UiBus>,
    cmds: Receiver<UiCmd>,
    peer: Option<NodeSpec>,
) -> io::Result<()> {
    crate::guest::run_with(cfg, bus, cmds, peer)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn run_guest(
    cfg: GuestCfg,
    bus: Arc<UiBus>,
    cmds: Receiver<UiCmd>,
    peer: Option<NodeSpec>,
) -> io::Result<()> {
    let _ = (cfg, bus, cmds, peer);
    Err(io::Error::other(
        "proj join mounts with FUSE and runs on Linux, macOS or Windows only",
    ))
}

// the memory read tier the way `proj join` sizes it: `.proj` of the current folder, then the central config
fn ram_cap(central: &settings::Settings) -> Result<Option<u64>, String> {
    let file = std::env::current_dir()
        .ok()
        .and_then(|d| cloud::buildcache::load_config(&d).ok());
    crate::cli::resolve_ram_layered(
        None,
        file.as_ref(),
        (central.cache_ram(), central.cache_ram_max()),
    )
    .and_then(|r| r.cap())
    .map_err(|m| format!("ram tier: {m}"))
}

fn join_cloud(dirs: &Dirs, spec: &str, mount: Option<&Path>) -> Result<Started, String> {
    if !cfg!(any(target_os = "linux", target_os = "macos", windows)) {
        return Err("proj join mounts with FUSE and runs on Linux, macOS or Windows only".into());
    }
    #[cfg(target_os = "macos")]
    crate::sys::macos::fskit::probe()
        .map_err(|e| with_help(e.to_string(), mount_help(dirs, mount)))?;
    #[cfg(windows)]
    crate::sys::windows::fsp::probe()
        .map_err(|e| with_help(e.to_string(), mount_help(dirs, mount)))?;
    let central = settings::load_default().map(|(s, _)| s).unwrap_or_default();
    let name = config::machine_name(None)?;
    let ready = |m: &Path| {
        prepare_mount(m).map_err(|e| with_help(e.to_string(), mount_help(dirs, Some(m))))
    };
    // a mount point beside a hosted folder is not even made before it is known which project goes there
    let here = Here::look(dirs);
    let late = mount.filter(|m| here.near(m));
    let mount = mount.filter(|_| late.is_none()).map(ready).transpose()?;
    let identity = Arc::new(
        Identity::load_or_create(dirs.trust_dir()).map_err(|e| format!("identity key: {e}"))?,
    );
    let trust = Arc::new(Trust::load(dirs.trust_dir()).map_err(|e| format!("trust store: {e}"))?);
    let approvals =
        Arc::new(Approvals::load(dirs.trust_dir()).map_err(|e| format!("approvals store: {e}"))?);
    let acct = cloud::require_account(dirs).map_err(|e| e.to_string())?;
    let project = acct
        .api()
        .resolve_project(spec)
        .map_err(|e| e.to_string())?;
    let node_acct = acct.clone();
    let transport = transport_of(&project.mode);
    let label = format!("{}/{}", url_host(&acct.url), project.name);
    let mount = match late {
        Some(m) => {
            let joining = Joining::Cloud {
                id: &project.id,
                label: &label,
            };
            here.refuse_join(m, joining)?;
            Some(ready(m)?)
        }
        None => mount,
    };
    let acct_url = acct.url.clone();
    let cache_cap = match central.cache_size() {
        Some(c) => c,
        None => config::default_cache_cap(&dirs.cache)
            .map_err(|e| format!("cannot measure free space for the cache: {e}"))?,
    };
    let ram = ram_cap(&central)?;
    let (bus, wake) = UiBus::new(Role::Guest);
    let gb = bus.clone();
    let dialer = CloudDialer::new(acct, project.id.clone(), label.clone())
        .with_bus(bus.clone())
        .on_path(Arc::new(move |h: PathHandle, mode: &str| {
            watch_path(gb.clone(), None, h, mode != "relay")
        }));
    let info = dialer.connect_info().map_err(net_text)?;
    let host_key = PublicKeys::from_export(&info.host_key)
        .ok_or_else(|| "the server sent an unusable host key".to_owned())?;
    let read_only = info.read_only || info.role == "viewer";
    bus.update(|s| {
        s.mount = mount.clone();
        s.host_addr = Some(label.clone());
        s.project = Name::new(&project.name).ok();
        s.stats.cache_cap = cache_cap;
        if read_only {
            s.hint("viewer access: this mount is read-only");
        }
    });
    let (cmd_tx, cmd_rx) = bounded(CMD_QUEUE);
    let (b, ctl_tx) = (bus.clone(), cmd_tx.clone());
    let pname = project.name.clone();
    let project_id = project.id.clone();
    let allow_other = central.allow_other();
    let dirs = dirs.clone();
    let (done, handle) = spawn_work(move || {
        let mount = match mount {
            Some(m) => m,
            None => {
                let dir = Name::new(&pname).map_err(|_| {
                    io::Error::other("the project name cannot name a folder; pass a mount point")
                })?;
                let dir = crate::cli::mount_dir_name(&dir).map_err(io::Error::other)?;
                let joining = Joining::Cloud {
                    id: &project_id,
                    label: &label,
                };
                here.refuse_join(Path::new(&dir), joining)
                    .map_err(io::Error::other)?;
                prepare_mount(Path::new(&dir)).map_err(|e| {
                    io::Error::other(with_help(e.to_string(), mount_help(&dirs, None)))
                })?
            }
        };
        b.update(|s| s.mount = Some(mount.clone()));
        let _ = links::record(&dirs, &mount, &project_id, &pname, &acct_url);
        let (fb, ft) = (b.clone(), trust.clone());
        let forget: ForgetFn = Box::new(move |sel| {
            let gone = ft.forget(sel)?;
            let snap = fb.read();
            for e in &gone {
                let fpr = e.key.fpr();
                for p in snap.peers.iter().filter(|p| p.fpr == fpr) {
                    let _ = ctl_tx.send_timeout(UiCmd::Revoke(p.id), CMD_TIMEOUT);
                }
            }
            Ok(gone.len())
        });
        let _ctl = serve_ctl(
            &dirs,
            "guest",
            &config::path_id(&mount),
            &b,
            forget,
            None,
            None,
        )?;
        let approvals = guest_approvals(
            &approvals,
            transport,
            Some(&acct_url),
            &project_id,
            &pname,
            Some(&host_key),
        )?;
        let spec = node_spec(
            &dirs,
            &b,
            identity.clone(),
            approvals,
            name.clone(),
            mount.clone(),
            project_id.clone(),
            transport,
            Some(node_acct),
        );
        let cfg = GuestCfg {
            mount: mount.clone(),
            dialer: Arc::new(dialer),
            host_key: Some(host_key),
            repair: false,
            read_only,
            allow_other,
            cache_cap,
            ram,
            name,
            identity,
            trust,
            dirs: dirs.clone(),
            #[cfg(windows)]
            base: None,
            #[cfg(windows)]
            on_mount: None,
        };
        let out = run_guest(cfg, b.clone(), cmd_rx, Some(spec));
        match out {
            Err(e) if !b.read().mounted => Err(io::Error::other(with_help(
                e.to_string(),
                mount_help(&dirs, Some(&mount)),
            ))),
            other => other,
        }
    })?;
    Ok(Started {
        bus,
        wake,
        cmds: cmd_tx,
        done,
        keep: Box::new(handle),
    })
}

// starts a cloud or relay session; blocks on the network, so the console calls it from `spawn_start`
pub fn start_cloud(dirs: &Dirs, req: &CloudStart) -> Result<Started, String> {
    match req {
        CloudStart::Host { root, name } => host_cloud(dirs, root, name),
        CloudStart::Join { project, mount } => join_cloud(dirs, project, mount.as_deref()),
    }
}

// runs `start_cloud` on its own thread; the answer arrives once on the returned channel
pub fn spawn_start(dirs: Dirs, req: CloudStart) -> io::Result<Receiver<Result<Started, String>>> {
    let (tx, rx) = bounded(1);
    thread::Builder::new()
        .name("proj-cloud-start".into())
        .spawn(move || {
            let _ = tx.send(start_cloud(&dirs, &req));
        })?;
    Ok(rx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::{PairPrompt, UiBus, report};

    fn live_guest() -> UiSnapshot {
        let (bus, _rx) = UiBus::new(Role::Guest);
        bus.update(|s| {
            s.project = Name::new("site").ok();
            s.mount = Some(PathBuf::from("/mnt/site"));
            s.mounted = true;
            s.host_addr = Some("10.0.0.2:7777".into());
            s.peers.push(PeerView {
                id: 3,
                name: Name::new("mac mini").unwrap_or_else(|_| Name::new("mac").unwrap()),
                fpr: [1, 2, 3, 4, 5, 6, 7, 8],
                state: ConnState::Syncing { done: 5, total: 9 },
                rtt_us: 4200,
            });
            s.peer_io(3).tx = 11;
            s.stats.files = 1204;
            s.guest.hits = 7;
            s.guest.prefetch_total = 30;
            s.git = GitUi::Busy("vm-1".into());
        });
        bus.read()
    }

    #[test]
    fn a_report_parses_back_into_the_same_session_facts() {
        let s = live_guest();
        let p = parse_report(&report(&s)).expect("a session line");
        assert_eq!(p.role, Role::Guest);
        assert_eq!(p.project, s.project);
        assert_eq!(p.mount, s.mount);
        assert!(p.mounted);
        assert_eq!(p.host_addr, s.host_addr);
        assert_eq!(p.peers.len(), 1);
        assert_eq!(p.peers[0].state, ConnState::Syncing { done: 5, total: 9 });
        assert_eq!(p.peers[0].fpr, [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(p.peers[0].rtt_us, 4200);
        assert_eq!(p.io.first().map(|i| i.tx), Some(11));
        assert_eq!(
            (p.stats.files, p.guest.hits, p.guest.prefetch_total),
            (1204, 7, 30)
        );
        assert_eq!(p.git, GitUi::Busy("vm-1".into()));
    }

    #[test]
    fn text_without_a_session_line_is_not_a_report() {
        assert!(parse_report("").is_none());
        assert!(parse_report("peer id=1 name=x\nstats files=3\n").is_none());
    }

    #[test]
    fn pairing_codes_survive_the_round_trip() {
        let (bus, _rx) = UiBus::new(Role::Host);
        bus.update(|s| {
            s.peers.push(PeerView {
                id: 1,
                name: Name::new("g").unwrap(),
                fpr: [0; 8],
                state: ConnState::Pairing { sas: *b"AB12CD34" },
                rtt_us: 0,
            });
            s.pairing = Some(PairPrompt {
                peer: 1,
                name: Name::new("g").unwrap(),
                sas: Some(*b"AB12CD34"),
                expires_ms: 5,
                relay: None,
            });
        });
        let p = parse_report(&report(&bus.read())).unwrap();
        assert_eq!(p.peers[0].state, ConnState::Pairing { sas: *b"AB12CD34" });
    }

    #[test]
    fn find_matches_root_or_mount() {
        let mut a = UiSnapshot::new(Role::Host);
        a.root = Some(PathBuf::from("/src/a"));
        let mut b = UiSnapshot::new(Role::Guest);
        b.mount = Some(PathBuf::from("/mnt/b"));
        assert!(
            find(vec![a.clone(), b.clone()], Path::new("/mnt/b"))
                .is_some_and(|s| s.role == Role::Guest)
        );
        assert!(find(vec![a, b], Path::new("/src/a")).is_some_and(|s| s.role == Role::Host));
        assert!(find(Vec::new(), Path::new("/x")).is_none());
    }

    #[test]
    fn cloud_starts_name_what_they_do_and_fix_lines_follow_the_reason() {
        let host = CloudStart::Host {
            root: PathBuf::from("/src/site"),
            name: "web".into(),
        };
        assert_eq!(host.label(), "hosting web on proj cloud");
        let join = CloudStart::Join {
            project: "web".into(),
            mount: None,
        };
        assert_eq!(join.label(), "joining web from proj cloud");
        assert_eq!(with_help("cannot mount".into(), Vec::new()), "cannot mount");
        assert_eq!(
            with_help(
                "cannot mount".into(),
                vec!["FSKit module: off".into(), "  fix: enable it".into()]
            ),
            "cannot mount\nFSKit module: off\n  fix: enable it"
        );
        assert_eq!(url_host("https://proj.sh/"), "proj.sh");
        assert_eq!(
            crate::cli::mount_dir_name(&Name::new("-site").unwrap()).unwrap(),
            "_-site"
        );
    }

    #[test]
    fn a_path_handle_mirrors_its_carrier_into_the_snapshot_and_leaves_when_it_ends() {
        let (bus, _wake) = UiBus::new(Role::Guest);
        let (handle, carriers) = crate::cloud::driver::channel();
        watch_path(bus.clone(), None, handle.clone(), false);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while bus.read().paths.is_empty() && std::time::Instant::now() < deadline {
            thread::sleep(std::time::Duration::from_millis(10));
        }
        let p = bus
            .read()
            .paths
            .first()
            .copied()
            .expect("the watcher reports the path");
        assert_eq!(
            (p.via, p.upgradable, p.relay_up),
            (None, true, false),
            "a relay path before any carrier is up"
        );
        drop(handle);
        drop(carriers);
        while !bus.read().paths.is_empty() && std::time::Instant::now() < deadline {
            thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            bus.read().paths.is_empty(),
            "an ended session takes its path with it"
        );
    }

    #[test]
    fn recent_projects_are_newest_first_unique_and_capped() {
        let base = std::env::temp_dir().join(format!("proj-recent-test-{}", std::process::id()));
        let dirs = Dirs::under(&base);
        dirs.ensure().unwrap();
        for i in 0..15 {
            remember(
                &dirs,
                Recent {
                    path: PathBuf::from(format!("/p/{i}")),
                    name: format!("p{i}"),
                    id: None,
                },
            )
            .unwrap();
        }
        remember(
            &dirs,
            Recent {
                path: PathBuf::from("/p/10"),
                name: "again".into(),
                id: Some("id".into()),
            },
        )
        .unwrap();
        let list = load_recent(&dirs);
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(list.len(), RECENT_MAX);
        assert_eq!(list[0].name, "again");
        assert_eq!(
            list.iter().filter(|r| r.path == Path::new("/p/10")).count(),
            1
        );
    }
}
