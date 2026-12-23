// takes a running lan host online as a relay project, and offline again, without touching its lan guests

use super::{
    Account,
    api::ApiError,
    relay_host::{self, RelayCfg, RelayHost},
    require_account,
    session::{self, RegisterError},
};
use crate::config::Dirs;
use crate::crypto::{approvals::Approvals, trust::Identity};
use crate::ctl::{self, CtlReq};
use crate::host::HostCtl;
use crate::links;
use crate::proto::Name;
use crate::settings::Vouch;
use crate::tui::{UiBus, UiCmd, unescape};
use crossbeam_channel::{Sender, bounded, never, select};
use std::{
    fmt, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, TryLockError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};

// how long the host loop gets to take a front up or down
const HOST_WAIT: Duration = Duration::from_secs(10);

pub struct UplinkCfg {
    pub dirs: Dirs,
    pub root: PathBuf,
    pub project: Name,
    pub identity: Arc<Identity>,
    pub approvals: Arc<Approvals>,
    pub vouch: Vouch,
    pub bus: Arc<UiBus>,
    pub host: Sender<HostCtl>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Online {
    pub project_id: String,
    // what a guest joins: `proj join --cloud NAME`, and how the console and the app show the front
    pub label: String,
    pub name: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum UplinkError {
    NotSignedIn,
    Already,
    NotOnline,
    Failed(String),
}

impl fmt::Display for UplinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UplinkError::NotSignedIn => f.write_str(&ApiError::NotSignedIn.to_string()),
            UplinkError::Already => f.write_str("this host is online already"),
            UplinkError::NotOnline => f.write_str("this host is not online"),
            UplinkError::Failed(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for UplinkError {}

impl From<ApiError> for UplinkError {
    fn from(e: ApiError) -> Self {
        match e {
            ApiError::NotSignedIn => UplinkError::NotSignedIn,
            e => UplinkError::Failed(e.to_string()),
        }
    }
}

impl From<RegisterError> for UplinkError {
    fn from(e: RegisterError) -> Self {
        match e {
            RegisterError::Api(e) => e.into(),
            RegisterError::NotRelay(name) => UplinkError::Failed(format!(
                "'{name}' is a cloud project; relay hosting needs a relay project"
            )),
            e @ RegisterError::Renamed { .. } => UplinkError::Failed(e.to_string()),
        }
    }
}

struct Live {
    // which front this is, so a late word from an earlier one cannot take this one down
    id: u64,
    info: Online,
    acct: Account,
    relay: RelayHost,
    // dropped to end the thread that waits for the server to end hosting
    _watch: Sender<()>,
}

// one per lan host: the relay front it can take on, held while it is up
pub struct Uplink {
    cfg: UplinkCfg,
    state: Mutex<Option<Live>>,
    // held for the whole of going online or offline, so the two never overlap
    lifecycle: Mutex<()>,
    fronts: AtomicU64,
    closing: AtomicBool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Uplink {
    pub fn new(cfg: UplinkCfg) -> Self {
        Self {
            cfg,
            state: Mutex::new(None),
            lifecycle: Mutex::new(()),
            fronts: AtomicU64::new(0),
            closing: AtomicBool::new(false),
        }
    }

    pub fn online(&self) -> Option<Online> {
        lock(&self.state).as_ref().map(|l| l.info.clone())
    }

    // makes a relay project named like the folder, hosted by this machine, and hands the host its relay front; a project of that name that exists already is a conflict, never taken over
    pub fn go_online(self: &Arc<Self>) -> Result<Online, UplinkError> {
        let _life = lock(&self.lifecycle);
        if self.closing.load(Ordering::Acquire) {
            return Err(UplinkError::Failed("the host is quitting".into()));
        }
        if lock(&self.state).is_some() {
            return Err(UplinkError::Already);
        }
        let id = self.fronts.fetch_add(1, Ordering::Relaxed);
        let acct = require_account(&self.cfg.dirs)?;
        let name = self.cfg.project.as_str();
        let project = session::create_relay_project(&acct, name)?;
        let info = Online {
            label: format!("{}/{}", session::url_host(&acct.url), project.name),
            project_id: project.id.clone(),
            name: project.name,
        };
        let (quit, fell) = bounded::<UiCmd>(1);
        let started = relay_host::start_front(RelayCfg {
            account: acct.clone(),
            project_id: info.project_id.clone(),
            project: self.cfg.project.clone(),
            identity: self.cfg.identity.clone(),
            approvals: relay_host::host_approvals(&self.cfg.approvals, &acct, name),
            vouch: self.cfg.vouch,
            bus: self.cfg.bus.clone(),
            quit,
        });
        let (front, relay) = match started {
            Ok(r) => r,
            Err(e) => {
                self.give_up_project(&acct, &info.project_id);
                return Err(UplinkError::Failed(format!("cloud connection: {e}")));
            }
        };
        let (reply, answer) = bounded(1);
        let asked = self
            .cfg
            .host
            .send_timeout(HostCtl::GoOnline { front, reply }, HOST_WAIT)
            .map_err(|_| UplinkError::Failed("the host is not running".into()))
            .and_then(|()| {
                answer
                    .recv_timeout(HOST_WAIT)
                    .map_err(|_| UplinkError::Failed("the host did not answer".into()))?
                    .map_err(|e| UplinkError::Failed(e.to_string()))
            });
        if let Err(e) = asked {
            relay.stop();
            self.give_up_project(&acct, &info.project_id);
            return Err(e);
        }
        if let Err(e) = links::record(
            &self.cfg.dirs,
            &self.cfg.root,
            &info.project_id,
            &info.name,
            &acct.url,
        ) {
            let why = format!("could not record the directory link: {e}");
            self.cfg.bus.update(|s| s.alert(why));
        }
        session::watch_link(&self.cfg.dirs, &self.cfg.root, &info.project_id);
        let label = info.label.clone();
        self.cfg.bus.update(|s| s.host_addr = Some(label));
        let (watch, stopped) = bounded::<()>(0);
        let up = self.clone();
        let spawned = thread::Builder::new()
            .name("proj-uplink-watch".into())
            .spawn(move || {
                select! {
                    recv(fell) -> word => {
                        if word.is_ok() {
                            up.fell(id);
                        }
                    }
                    recv(stopped) -> _ => {}
                }
            });
        if spawned.is_err() {
            let live = Live {
                id,
                info,
                acct,
                relay,
                _watch: watch,
            };
            self.take_down(live, true);
            return Err(UplinkError::Failed(
                "cannot start the thread that watches the cloud front".into(),
            ));
        }
        let live = Live {
            id,
            info: info.clone(),
            acct,
            relay,
            _watch: watch,
        };
        if self.closing.load(Ordering::Acquire) {
            self.take_down(live, false);
            return Err(UplinkError::Failed("the host is quitting".into()));
        }
        *lock(&self.state) = Some(live);
        Ok(info)
    }

    // ends only the relay front: the project is deleted, the lan front keeps serving and going online works again
    pub fn go_offline(&self) -> Result<(), UplinkError> {
        let _life = lock(&self.lifecycle);
        let live = lock(&self.state).take().ok_or(UplinkError::NotOnline)?;
        self.take_down(live, true);
        Ok(())
    }

    // the host itself ended: its front goes with it, and the host is not asked. a front still coming up sees
    // the flag and takes itself down, so quitting never waits on the network
    pub fn close(&self) {
        self.closing.store(true, Ordering::Release);
        let _life = match self.lifecycle.try_lock() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => return,
        };
        let live = lock(&self.state).take();
        if let Some(live) = live {
            self.take_down(live, false);
        }
    }

    // the server ended hosting for good, as when this machine was revoked or the plan ended
    fn fell(&self, id: u64) {
        let _life = lock(&self.lifecycle);
        let live = {
            let mut state = lock(&self.state);
            match state.take() {
                Some(l) if l.id == id => l,
                other => {
                    *state = other;
                    return;
                }
            }
        };
        let why = live
            .relay
            .fatal()
            .unwrap_or_else(|| "the cloud ended hosting".to_owned());
        self.cfg
            .bus
            .update(|s| s.alert(format!("{why}; this host serves the lan only now")));
        self.take_down(live, true);
    }

    fn take_down(&self, live: Live, ask_host: bool) {
        if ask_host {
            let (reply, answer) = bounded(1);
            let sent = self
                .cfg
                .host
                .send_timeout(HostCtl::GoOffline { reply }, HOST_WAIT)
                .is_ok();
            if sent {
                let _ = answer.recv_timeout(HOST_WAIT);
            }
        }
        live.relay.stop();
        // going offline by request ends the project; the host ending may be meant to keep it
        if live.relay.deposed() || (!ask_host && self.cfg.bus.read().keep_relay) {
            session::release_relay_project(&self.cfg.dirs, &self.cfg.root, &live.info.project_id);
        } else {
            self.end_project(&live.acct, &live.info.project_id);
        }
        self.cfg.bus.update(|s| s.host_addr = None);
    }

    // going online failed: a project made for it goes, one taken back keeps its shares for the next try
    fn give_up_project(&self, acct: &Account, project_id: &str) {
        if session::taken_back(project_id) {
            session::release_relay_project(&self.cfg.dirs, &self.cfg.root, project_id);
        } else {
            self.end_project(acct, project_id);
        }
    }

    fn end_project(&self, acct: &Account, project_id: &str) {
        let ended = session::end_relay_project(&self.cfg.dirs, acct, &self.cfg.root, project_id);
        if let Err(why) = ended {
            self.cfg.bus.update(|s| s.alert(why));
        }
    }
}

// a host running on this machine, as its control socket reports it
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunningHost {
    pub sock: PathBuf,
    pub project: String,
    pub root: PathBuf,
    // it has a lan front of its own, so it can go online and offline
    pub lan: bool,
    // the label guests join by while it serves through the cloud
    pub online: Option<String>,
}

// the host a `status` report describes; None for a guest or any other text
pub fn parse_host(sock: PathBuf, report: &str) -> Option<RunningHost> {
    let line = report.lines().next()?.strip_prefix("session ")?;
    let field = |key: &str| {
        line.split(' ')
            .find_map(|t| t.strip_prefix(key)?.strip_prefix('='))
            .map(unescape)
    };
    if field("role")? != "host" {
        return None;
    }
    Some(RunningHost {
        sock,
        project: field("project").unwrap_or_default(),
        root: PathBuf::from(field("root")?),
        lan: field("listen").is_some_and(|l| !l.is_empty()),
        online: field("online")
            .filter(|o| o == "true")
            .and_then(|_| field("host")),
    })
}

// every host on this machine that answers its control socket
pub fn running_hosts(dirs: &Dirs) -> Vec<RunningHost> {
    ctl::reports(&dirs.ctl_sockets(), &never())
        .into_iter()
        .filter_map(|(p, report)| parse_host(p, &report))
        .collect()
}

fn describe(hosts: &[&RunningHost]) -> String {
    let mut named: Vec<String> = hosts
        .iter()
        .map(|h| format!("{} ({})", h.project, h.root.display()))
        .collect();
    named.sort();
    named.join(", ")
}

// the host a selector names by project or root; with none, the one whose root holds `cwd`, else the only one
pub fn pick_host<'a>(
    hosts: &'a [RunningHost],
    selector: Option<&str>,
    cwd: Option<&Path>,
) -> Result<&'a RunningHost, String> {
    if hosts.is_empty() {
        return Err("no host is running on this machine".to_owned());
    }
    let matches: Vec<&RunningHost> = match selector.map(str::trim).filter(|s| !s.is_empty()) {
        Some(sel) => {
            let path = crate::sys::paths::canonicalize(Path::new(sel)).ok();
            let found: Vec<&RunningHost> = hosts
                .iter()
                .filter(|h| h.project == sel || path.as_deref() == Some(h.root.as_path()))
                .collect();
            if found.is_empty() {
                return Err(format!(
                    "no running host is named {sel}; running: {}",
                    describe(&hosts.iter().collect::<Vec<_>>())
                ));
            }
            found
        }
        None => {
            let here = cwd.and_then(|c| {
                hosts
                    .iter()
                    .filter(|h| c.starts_with(&h.root))
                    .max_by_key(|h| h.root.as_os_str().len())
            });
            match (here, hosts) {
                (Some(h), _) => vec![h],
                (None, [only]) => vec![only],
                _ => {
                    return Err(format!(
                        "several hosts are running and none is for this directory; name one: {}",
                        describe(&hosts.iter().collect::<Vec<_>>())
                    ));
                }
            }
        }
    };
    match matches.as_slice() {
        [one] => Ok(one),
        _ => Err(format!(
            "more than one running host matches; use its path: {}",
            describe(&matches)
        )),
    }
}

// asks a running host to go online or offline; the answer is the project id and label when it went online
pub fn ask(host: &RunningHost, online: bool) -> Result<Option<(String, String)>, String> {
    let req = if online {
        CtlReq::GoOnline
    } else {
        CtlReq::GoOffline
    };
    let reply = ctl::request(&host.sock, &req).map_err(|e: io::Error| {
        format!("the host for {} did not answer: {e}", host.root.display())
    })?;
    let reply = reply.trim();
    if let Some(why) = reply.strip_prefix("error ") {
        return Err(why.to_owned());
    }
    if online {
        return ctl::parse_online(reply)
            .map(Some)
            .ok_or_else(|| format!("the host answered '{reply}'"));
    }
    if reply == "offline" {
        Ok(None)
    } else {
        Err(format!("the host answered '{reply}'"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::hs::Role;
    use crate::{cloud::relay_host::tests::TmpDir, crypto::trust::Identity};

    fn uplink(
        dir: &TmpDir,
    ) -> (
        Arc<Uplink>,
        crossbeam_channel::Receiver<HostCtl>,
        Arc<UiBus>,
    ) {
        let dirs = Dirs::under(&dir.0);
        let (bus, _wake) = UiBus::new(Role::Host);
        let (host, ctl) = bounded(4);
        let up = Uplink::new(UplinkCfg {
            dirs,
            root: dir.0.join("web"),
            project: Name::new("web").unwrap(),
            identity: Arc::new(Identity::load_or_create(&dir.0).unwrap()),
            approvals: Arc::new(Approvals::load(&dir.0).unwrap()),
            vouch: Vouch::Auto,
            bus: bus.clone(),
            host,
        });
        (Arc::new(up), ctl, bus)
    }

    #[test]
    fn going_online_while_signed_out_says_to_log_in_and_never_reaches_the_host() {
        let dir = TmpDir::new();
        let (up, ctl, bus) = uplink(&dir);
        let err = up.go_online().unwrap_err();
        assert_eq!(err, UplinkError::NotSignedIn);
        assert!(err.to_string().contains("proj login"), "{err}");
        assert!(
            ctl.try_recv().is_err(),
            "the host was asked to take a front"
        );
        assert!(up.online().is_none());
        assert!(bus.read().host_addr.is_none());
    }

    #[test]
    fn going_offline_while_offline_is_refused_and_close_is_harmless() {
        let dir = TmpDir::new();
        let (up, ctl, _bus) = uplink(&dir);
        assert_eq!(up.go_offline().unwrap_err(), UplinkError::NotOnline);
        up.close();
        assert!(ctl.try_recv().is_err());
    }

    #[test]
    fn a_host_quitting_to_keep_its_project_never_deletes_it() {
        for (keep, id) in [(true, "up-keep"), (false, "up-end")] {
            let dir = TmpDir::new();
            let (up, ctl, bus) = uplink(&dir);
            std::fs::create_dir_all(dir.0.join("web")).unwrap();
            let made = format!(r#"{{"id":"{id}","name":"web","mode":"relay","role":"owner"}}"#);
            // the server is gone after these two, so a delete that is sent fails and is reported
            let (url, server) = session::tests::stub(vec![(200, "[]".into()), (201, made)]);
            session::tests::account(&url)
                .save(&Dirs::under(&dir.0))
                .unwrap();
            let host = thread::spawn(move || {
                let Ok(HostCtl::GoOnline { front, reply }) =
                    ctl.recv_timeout(Duration::from_secs(10))
                else {
                    panic!("the host was not asked to go online");
                };
                reply.send(Ok(())).unwrap();
                (front, ctl)
            });
            up.go_online().unwrap();
            let _front = host.join().unwrap();
            server.join().unwrap();
            bus.update(|s| s.keep_relay = keep);
            up.close();
            let tried = bus
                .read()
                .alerts
                .iter()
                .any(|a| a.contains("could not end"));
            assert_eq!(tried, !keep, "{:?}", bus.read().alerts);
        }
    }

    fn host(project: &str, root: &str, lan: bool, online: Option<&str>) -> RunningHost {
        RunningHost {
            sock: PathBuf::from(format!("/run/host-{project}.sock")),
            project: project.into(),
            root: PathBuf::from(root),
            lan,
            online: online.map(Into::into),
        }
    }

    #[test]
    fn a_status_report_names_a_lan_host_its_root_and_whether_it_is_online() {
        let sock = PathBuf::from("/run/h.sock");
        let lan = "session role=host pid=4 project=web root=/src/my%20web listen=0.0.0.0:47474 online=false\npeer id=1\n";
        assert_eq!(
            parse_host(sock.clone(), lan),
            Some(RunningHost {
                sock: sock.clone(),
                project: "web".into(),
                root: PathBuf::from("/src/my web"),
                lan: true,
                online: None,
            })
        );
        let both = "session role=host pid=4 project=web root=/src/web listen=0.0.0.0:1 host=proj.sh/web online=true\n";
        assert_eq!(
            parse_host(sock.clone(), both).unwrap().online.as_deref(),
            Some("proj.sh/web")
        );
        let cloud_only =
            "session role=host pid=4 project=web root=/src/web host=proj.sh/web online=true\n";
        let h = parse_host(sock.clone(), cloud_only).unwrap();
        assert!(!h.lan && h.online.is_some());
        assert_eq!(
            parse_host(sock.clone(), "session role=guest pid=1 mount=/m\n"),
            None
        );
        assert_eq!(parse_host(sock, "error unknown request\n"), None);
    }

    #[test]
    fn the_host_is_picked_by_name_by_root_by_the_current_directory_or_as_the_only_one() {
        let web = host("web", "/src/web", true, None);
        let api = host("api", "/src/api", true, Some("proj.sh/api"));
        let hosts = vec![web.clone(), api.clone()];
        assert_eq!(pick_host(&hosts, Some("api"), None).unwrap(), &api);
        assert_eq!(
            pick_host(&hosts, None, Some(Path::new("/src/web/src/deep"))).unwrap(),
            &web
        );
        let nested = vec![web.clone(), host("inner", "/src/web/inner", true, None)];
        assert_eq!(
            pick_host(&nested, None, Some(Path::new("/src/web/inner/x")))
                .unwrap()
                .project,
            "inner"
        );
        assert_eq!(
            pick_host(
                std::slice::from_ref(&api),
                None,
                Some(Path::new("/elsewhere"))
            )
            .unwrap(),
            &api
        );

        let e = pick_host(&hosts, None, Some(Path::new("/elsewhere"))).unwrap_err();
        assert!(
            e.contains("several hosts") && e.contains("web") && e.contains("api"),
            "{e}"
        );
        let e = pick_host(&hosts, Some("nope"), None).unwrap_err();
        assert!(e.contains("no running host is named nope"), "{e}");
        assert!(
            pick_host(&[], None, None)
                .unwrap_err()
                .contains("no host is running")
        );

        let twin = vec![web.clone(), host("web", "/other/web", true, None)];
        let e = pick_host(&twin, Some("web"), None).unwrap_err();
        assert!(
            e.contains("more than one") && e.contains("/other/web"),
            "{e}"
        );
    }

    #[test]
    fn a_root_path_picks_the_host_even_when_two_share_a_project_name() {
        let dir = TmpDir::new();
        let root = crate::sys::paths::canonicalize(&dir.0).unwrap();
        let here = host("web", root.to_str().unwrap(), true, None);
        let hosts = vec![here.clone(), host("web", "/other/web", true, None)];
        assert_eq!(
            pick_host(&hosts, Some(root.to_str().unwrap()), None).unwrap(),
            &here
        );
    }

    #[test]
    fn a_host_is_asked_over_its_socket_and_its_errors_come_back_as_text() {
        let dir = TmpDir::new();
        let sock = dir.0.join("h.sock");
        let srv = ctl::serve(
            &sock,
            ctl::Handler::text(|req| match req {
                CtlReq::GoOnline => ctl::online_reply("p1", "proj.sh/web"),
                _ => "error this host is not online\n".into(),
            }),
        )
        .unwrap();
        let h = RunningHost {
            sock,
            ..host("web", "/src/web", true, None)
        };
        assert_eq!(
            ask(&h, true).unwrap(),
            Some(("p1".to_owned(), "proj.sh/web".to_owned()))
        );
        assert_eq!(ask(&h, false).unwrap_err(), "this host is not online");
        drop(srv);
        assert!(ask(&h, true).unwrap_err().contains("did not answer"));
    }

    #[test]
    fn an_api_failure_reads_as_its_own_text_and_a_sign_in_failure_stays_distinct() {
        assert_eq!(
            UplinkError::from(ApiError::NotSignedIn),
            UplinkError::NotSignedIn
        );
        let cloud = UplinkError::from(RegisterError::NotRelay("web".into()));
        assert!(
            cloud.to_string().contains("'web' is a cloud project"),
            "{cloud}"
        );
    }
}
