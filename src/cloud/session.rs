// a relay project lives as long as its host: ending the host session deletes it

use super::{
    Account,
    api::{Api, ApiError, ProjectMode, ProjectPatch, ProjectSummary},
};
use crate::{config::Dirs, links};
use serde_json::Value;
use std::{
    io::Write as _,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
    time::Duration,
};

const END_TIMEOUT: Duration = Duration::from_secs(5);

// no server reaps a relay project sooner than this after its host disconnects; newer ones keep it for 24 hours
pub const REAP_SECS: u64 = 15 * 60;

// a relay project this process created or took over; `current` is `first` until the server removed it and it was
// made again under the same name
struct Owned {
    first: String,
    current: String,
    home: Option<(Dirs, PathBuf)>,
    // it existed before this process, so its shares are not this run's to delete when something fails
    taken_back: bool,
}

// only these are ever deleted by this process
static OWNED: Mutex<Vec<Owned>> = Mutex::new(Vec::new());

fn owned() -> MutexGuard<'static, Vec<Owned>> {
    OWNED.lock().unwrap_or_else(|e| e.into_inner())
}

fn claim(p: ProjectSummary) -> ProjectSummary {
    owned().push(Owned {
        first: p.id.clone(),
        current: p.id.clone(),
        home: None,
        taken_back: false,
    });
    p
}

fn take_back(p: ProjectSummary) -> ProjectSummary {
    let p = claim(p);
    if let Some(o) = owned().iter_mut().rev().find(|o| o.first == p.id) {
        o.taken_back = true;
    }
    p
}

// whether this process took the project over instead of creating it
pub fn taken_back(project_id: &str) -> bool {
    owned()
        .iter()
        .any(|o| (o.first == project_id || o.current == project_id) && o.taken_back)
}

// the directory whose link names this project, kept right when the project is made again
pub fn watch_link(dirs: &Dirs, root: &Path, project_id: &str) {
    if let Some(o) = owned()
        .iter_mut()
        .find(|o| o.first == project_id || o.current == project_id)
    {
        o.home = Some((dirs.clone(), root.to_path_buf()));
    }
}

// why a relay project could not be made this machine's to host
#[derive(Debug)]
pub enum RegisterError {
    Api(ApiError),
    // a project of this name exists and is a cloud project, which relay hosting cannot take over
    NotRelay(String),
    // the server answered with a project of another name; approvals are scoped by the name, so it is refused
    Renamed { asked: String, got: String },
}

impl std::fmt::Display for RegisterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Api(e) => e.fmt(f),
            Self::NotRelay(name) => write!(
                f,
                "'{name}' is a cloud project; relay hosting needs a relay project"
            ),
            Self::Renamed { asked, got } => write!(
                f,
                "the server answered for relay project '{asked}' with a project named '{got}'; refusing to host it"
            ),
        }
    }
}

// the project the server answered with, only when it is the one asked for
fn named(asked: &str, p: ProjectSummary) -> Result<ProjectSummary, RegisterError> {
    if p.name == asked {
        Ok(p)
    } else {
        Err(RegisterError::Renamed {
            asked: asked.to_owned(),
            got: p.name,
        })
    }
}

fn conflict(why: String) -> RegisterError {
    RegisterError::Api(ApiError::Conflict(why))
}

fn owner_project(api: &Api, name: &str) -> Result<Option<ProjectSummary>, RegisterError> {
    Ok(api
        .projects()
        .map_err(RegisterError::Api)?
        .into_iter()
        .find(|p| p.role == "owner" && p.name == name))
}

fn create(api: &Api, name: &str) -> Result<ProjectSummary, RegisterError> {
    let made = api
        .create_project(name, ProjectMode::Relay)
        .map_err(RegisterError::Api)?;
    named(name, made).map(claim)
}

// the owner's relay project named `name` becomes hosted by this machine, or is created when there is none; one
// that has a host already is never taken from it
pub fn register_relay_project(acct: &Account, name: &str) -> Result<ProjectSummary, RegisterError> {
    let api = acct.api();
    match owner_project(&api, name)? {
        Some(p) if p.mode == "relay" && p.host_online => Err(conflict(format!(
            "relay project '{name}' already has a host online; hosting it again would take it over"
        ))),
        Some(p) if p.mode == "relay" => {
            let patch = ProjectPatch {
                host_machine_id: Some(acct.machine_id.clone()),
                ..ProjectPatch::default()
            };
            api.update_project(&p.id, &patch)
                .map_err(RegisterError::Api)?;
            Ok(take_back(p))
        }
        Some(_) => Err(RegisterError::NotRelay(name.to_owned())),
        None => create(&api, name),
    }
}

// a relay project for this machine to host: made new, or the one of the same name that an earlier session of this
// machine left behind with no host online. one that another machine hosts, or that has a host online, is never taken
pub fn create_relay_project(acct: &Account, name: &str) -> Result<ProjectSummary, RegisterError> {
    let api = acct.api();
    match owner_project(&api, name)? {
        Some(p) if p.mode == "relay" => {
            let host = if p.host_online {
                None
            } else {
                Some(api.host(&p.id).map_err(RegisterError::Api)?)
            };
            let left_by_us = host.as_ref().is_some_and(|h| {
                !h.online && h.machine_id.as_deref() == Some(acct.machine_id.as_str())
            });
            if left_by_us {
                return Ok(take_back(p));
            }
            Err(conflict(format!(
                "a relay project named '{name}' already exists{}; going online never takes over a project another machine hosts or one with a host online, and the server removes a relay project within 24 hours of its host disconnecting",
                if host.as_ref().is_none_or(|h| h.online) {
                    " and has a host online"
                } else {
                    " and is hosted by another machine"
                }
            )))
        }
        Some(_) => Err(RegisterError::NotRelay(name.to_owned())),
        None => create(&api, name),
    }
}

// the server removed this machine's relay project while its host was away: the same name is made again, so the
// approvals scoped by it carry over, and every later end of the old id ends the new project
pub fn renew_relay_project(
    acct: &Account,
    name: &str,
    old_id: &str,
) -> Result<ProjectSummary, RegisterError> {
    let api = acct.api();
    if owner_project(&api, name)?.is_some() {
        return Err(conflict(format!(
            "a relay project named '{name}' exists again, so this host's own cannot be made anew"
        )));
    }
    let made = api
        .create_project(name, ProjectMode::Relay)
        .map_err(RegisterError::Api)?;
    let p = named(name, made)?;
    let mut all = owned();
    let home = all.iter().position(|o| o.current == old_id).map(|i| {
        all[i].current = p.id.clone();
        all[i].home.clone()
    });
    if home.is_none() {
        all.push(Owned {
            first: p.id.clone(),
            current: p.id.clone(),
            home: None,
            taken_back: false,
        });
    }
    drop(all);
    if let Some(Some((dirs, root))) = home {
        forget_link(&dirs, &root, old_id);
        let _ = links::record(&dirs, &root, &p.id, name, &acct.url);
    }
    Ok(p)
}

// names a project for good, whatever it is called: its server and its id there
pub fn project_ref(url: &str, id: &str) -> String {
    format!("{}/{id}", url_host(url))
}

// scheme and path stripped, for labels
pub fn url_host(url: &str) -> &str {
    url.split("://").nth(1).unwrap_or(url).trim_end_matches('/')
}

// a project that is already gone is the outcome that was wanted
fn ended(r: Result<Value, ApiError>) -> Result<(), String> {
    match r {
        Ok(_) | Err(ApiError::NotFound(_)) => Ok(()),
        Err(e) => Err(format!(
            "could not end the relay project ({e}); the server removes it within 24 hours of the host disconnecting"
        )),
    }
}

// drops the link written for `root` when it still names this project
fn forget_link(dirs: &Dirs, root: &Path, project_id: &str) {
    let Ok(at) = links::normalize(root) else {
        return;
    };
    let ours = links::list(dirs)
        .unwrap_or_default()
        .iter()
        .any(|l| l.path == at && l.project_id == project_id);
    if ours {
        let _ = links::remove(dirs, &at);
    }
}

// deletes a relay project this process created or took over and the local link for `root`; the link goes either way,
// as the project is gone within the reap delay. any other project is left alone
pub fn end_relay_project(
    dirs: &Dirs,
    acct: &Account,
    root: &Path,
    project_id: &str,
) -> Result<(), String> {
    let Some((first, current)) = owned()
        .iter()
        .find(|o| o.first == project_id || o.current == project_id)
        .map(|o| (o.first.clone(), o.current.clone()))
    else {
        return Ok(());
    };
    let r = acct.api().delete_project_within(&current, END_TIMEOUT);
    for id in [&first, &current] {
        forget_link(dirs, root, id);
    }
    let done = ended(r);
    if done.is_ok() {
        owned().retain(|o| o.first != first);
    }
    done
}

// lets go of a relay project another host has now, or that this machine was revoked from: it is never deleted, and
// only the local link is dropped
pub fn release_relay_project(dirs: &Dirs, root: &Path, project_id: &str) {
    let ids = {
        let mut all = owned();
        let ids = all
            .iter()
            .find(|o| o.first == project_id || o.current == project_id)
            .map(|o| (o.first.clone(), o.current.clone()));
        all.retain(|o| o.first != project_id && o.current != project_id);
        ids
    };
    for id in ids.iter().flat_map(|(a, b)| [a.as_str(), b.as_str()]) {
        forget_link(dirs, root, id);
    }
}

// ends the relay project when dropped, so every way out of a host session (error, signal, quit) cleans up. one
// that was taken back is only let go of when the way out is a failure
pub struct EndGuard {
    dirs: Dirs,
    acct: Account,
    root: PathBuf,
    project_id: String,
    release_on_drop: bool,
}

impl EndGuard {
    pub fn new(dirs: &Dirs, acct: &Account, root: &Path, project_id: &str) -> Self {
        watch_link(dirs, root, project_id);
        Self {
            dirs: dirs.clone(),
            acct: acct.clone(),
            root: root.to_path_buf(),
            project_id: project_id.to_owned(),
            release_on_drop: taken_back(project_id),
        }
    }
}

impl EndGuard {
    // the project is another host's now: nothing is deleted
    pub fn release(self) {
        release_relay_project(&self.dirs, &self.root, &self.project_id);
    }

    // released when another host has it, when this one is to take it back later, or when the session failed
    // over one that was taken back; ended otherwise
    pub fn finish(mut self, release: bool, failed: bool) {
        if release || (failed && self.release_on_drop) {
            self.release();
        } else {
            self.release_on_drop = false;
        }
    }
}

impl Drop for EndGuard {
    fn drop(&mut self) {
        if self.release_on_drop {
            release_relay_project(&self.dirs, &self.root, &self.project_id);
        }
        if let Err(why) = end_relay_project(&self.dirs, &self.acct, &self.root, &self.project_id) {
            // whoever read stderr may be gone, which must not turn an exit into a panic
            let _ = writeln!(std::io::stderr(), "proj: {why}");
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::{env, fs};

    fn scratch(tag: &str) -> std::path::PathBuf {
        let mut r = [0u8; 6];
        getrandom::fill(&mut r).unwrap();
        let base = env::temp_dir().join(format!(
            "proj-session-{tag}-{}",
            crate::crypto::trust::hex(&r)
        ));
        fs::create_dir_all(&base).unwrap();
        crate::sys::paths::canonicalize(&base).unwrap()
    }

    #[test]
    fn a_missing_project_counts_as_ended_and_other_failures_name_the_reaper() {
        assert!(ended(Ok(Value::Null)).is_ok());
        assert!(ended(Err(ApiError::NotFound("gone".into()))).is_ok());
        let e = ended(Err(ApiError::Transport("offline".into()))).unwrap_err();
        assert!(e.contains("offline") && e.contains("24 hours"), "{e}");
    }

    #[test]
    fn a_created_project_with_another_name_is_refused() {
        let p = |name: &str| ProjectSummary {
            id: "p1".into(),
            name: name.into(),
            mode: "relay".into(),
            role: "owner".into(),
            owner_email: String::new(),
            storage_bytes: 0,
            host_online: false,
            created_at: String::new(),
        };
        assert_eq!(named("secret", p("secret")).unwrap().id, "p1");
        let e = named("secret", p("public")).unwrap_err();
        assert!(
            matches!(&e, RegisterError::Renamed { asked, got } if asked == "secret" && got == "public"),
            "{e}"
        );
    }

    #[test]
    fn only_the_link_of_that_project_is_dropped() {
        let base = scratch("link");
        let dirs = Dirs::under(&base.join("home"));
        let root = base.join("web");
        fs::create_dir_all(&root).unwrap();
        links::record(&dirs, &root, "p1", "web", "https://proj.sh").unwrap();

        forget_link(&dirs, &root, "other");
        assert_eq!(links::list(&dirs).unwrap().len(), 1);

        forget_link(&dirs, &root, "p1");
        assert!(links::list(&dirs).unwrap().is_empty());

        forget_link(&dirs, &base.join("missing"), "p1");
        fs::remove_dir_all(&base).unwrap();
    }

    pub(crate) type Reply = (u16, String);

    // answers each connection with the next canned reply and returns the request lines it saw
    pub(crate) fn stub(replies: Vec<Reply>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let t = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for (status, body) in replies {
                let (mut s, _) = listener.accept().unwrap();
                s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
                let mut raw = Vec::new();
                let mut b = [0u8; 4096];
                let head_end = loop {
                    let n = s.read(&mut b).unwrap();
                    assert!(n > 0, "the client closed early");
                    raw.extend_from_slice(&b[..n]);
                    if let Some(i) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break i + 4;
                    }
                };
                let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
                let len = head
                    .to_ascii_lowercase()
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:").map(str::to_owned))
                    .map_or(0, |v| v.trim().parse::<usize>().unwrap());
                while raw.len() < head_end + len {
                    let n = s.read(&mut b).unwrap();
                    raw.extend_from_slice(&b[..n]);
                }
                seen.push(head.lines().next().unwrap().to_owned());
                let reply = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                s.write_all(reply.as_bytes()).unwrap();
            }
            seen
        });
        (url, t)
    }

    fn is_owned(id: &str) -> bool {
        owned().iter().any(|o| o.first == id || o.current == id)
    }

    pub(crate) fn account(url: &str) -> Account {
        Account {
            url: url.into(),
            machine_id: "m1".into(),
            token: "tok".into(),
            email: String::new(),
            user_id: "u1".into(),
        }
    }

    fn listing(id: &str, mode: &str, hosted: bool) -> String {
        format!(
            r#"[{{"id":"{id}","name":"web","mode":"{mode}","role":"owner","host_online":{hosted}}}]"#
        )
    }

    fn conflict_text(e: RegisterError) -> String {
        match e {
            RegisterError::Api(ApiError::Conflict(m)) => m,
            e => panic!("not a conflict: {e}"),
        }
    }

    #[test]
    fn going_online_never_adopts_a_relay_project_of_the_same_name() {
        let (url, t) = stub(vec![(200, listing("pe1", "relay", true))]);
        let m = conflict_text(create_relay_project(&account(&url), "web").unwrap_err());
        assert!(m.contains("'web'") && m.contains("host online"), "{m}");
        assert_eq!(t.join().unwrap().len(), 1, "no host was patched in");

        let other = r#"{"mode":"relay","online":false,"machine_id":"m9"}"#.to_owned();
        let (url, t) = stub(vec![(200, listing("pe2", "relay", false)), (200, other)]);
        let m = conflict_text(create_relay_project(&account(&url), "web").unwrap_err());
        assert!(
            m.contains("hosted by another machine") && m.contains("24 hours"),
            "{m}"
        );
        assert_eq!(t.join().unwrap().len(), 2, "nothing was patched or deleted");
        assert!(!is_owned("pe1") && !is_owned("pe2"));

        let nobody = r#"{"mode":"relay","online":false}"#.to_owned();
        let (url, t) = stub(vec![(200, listing("pe4", "relay", false)), (200, nobody)]);
        conflict_text(create_relay_project(&account(&url), "web").unwrap_err());
        t.join().unwrap();
        assert!(!is_owned("pe4"));

        let live = r#"{"mode":"relay","online":true,"machine_id":"m1"}"#.to_owned();
        let (url, t) = stub(vec![(200, listing("pe5", "relay", false)), (200, live)]);
        let m = conflict_text(create_relay_project(&account(&url), "web").unwrap_err());
        assert!(m.contains("host online"), "{m}");
        t.join().unwrap();
        assert!(!is_owned("pe5"));

        let (url, t) = stub(vec![(200, listing("pe3", "cloud", false))]);
        let e = create_relay_project(&account(&url), "web").unwrap_err();
        assert!(matches!(e, RegisterError::NotRelay(n) if n == "web"));
        t.join().unwrap();
    }

    #[test]
    fn the_project_an_unclean_exit_of_this_machine_left_behind_is_taken_again_and_owned() {
        let mine = r#"{"mode":"relay","online":false,"machine_id":"m1"}"#.to_owned();
        let (url, t) = stub(vec![(200, listing("pu1", "relay", false)), (200, mine)]);
        let p = create_relay_project(&account(&url), "web").unwrap();
        assert_eq!(p.id, "pu1");
        assert_eq!(t.join().unwrap().len(), 2, "nothing was created or patched");
        assert!(is_owned("pu1"));

        let base = scratch("left");
        let dirs = Dirs::under(&base.join("home"));
        let (url, t) = stub(vec![(200, "{}".into())]);
        end_relay_project(&dirs, &account(&url), &base, "pu1").unwrap();
        assert!(t.join().unwrap()[0].starts_with("DELETE /v1/projects/pu1"));
        assert!(
            !is_owned("pu1"),
            "it ends with this session like a created one"
        );
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_project_created_for_going_online_is_claimed_and_ended_once() {
        let made = r#"{"id":"pc1","name":"web","mode":"relay","role":"owner"}"#.to_owned();
        let (url, t) = stub(vec![(200, "[]".into()), (201, made)]);
        let acct = account(&url);
        let p = create_relay_project(&acct, "web").unwrap();
        assert_eq!(p.id, "pc1");
        let seen = t.join().unwrap();
        assert!(seen[1].starts_with("POST /v1/projects"), "{seen:?}");
        assert!(is_owned("pc1"));

        let base = scratch("end");
        let dirs = Dirs::under(&base.join("home"));
        let (url, t) = stub(vec![(200, "{}".into())]);
        end_relay_project(&dirs, &account(&url), &base, "pc1").unwrap();
        assert!(t.join().unwrap()[0].starts_with("DELETE /v1/projects/pc1"));
        assert!(!is_owned("pc1"));
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn ending_a_project_this_process_never_made_asks_the_server_for_nothing() {
        let base = scratch("foreign");
        let dirs = Dirs::under(&base.join("home"));
        let (url, t) = stub(Vec::new());
        end_relay_project(&dirs, &account(&url), &base, "never-made").unwrap();
        assert!(t.join().unwrap().is_empty());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn hosting_a_project_that_has_a_host_is_refused_and_a_free_one_is_taken_and_owned() {
        let (url, t) = stub(vec![(200, listing("ph1", "relay", true))]);
        let m = conflict_text(register_relay_project(&account(&url), "web").unwrap_err());
        assert!(m.contains("already has a host online"), "{m}");
        assert_eq!(t.join().unwrap().len(), 1, "the host was left alone");

        let (url, t) = stub(vec![
            (200, listing("ph2", "relay", false)),
            (200, "{}".into()),
        ]);
        let p = register_relay_project(&account(&url), "web").unwrap();
        assert_eq!(p.id, "ph2");
        let seen = t.join().unwrap();
        assert!(seen[1].starts_with("PATCH /v1/projects/ph2"), "{seen:?}");
        assert!(is_owned("ph2") && taken_back("ph2"));
        owned().retain(|o| o.first != "ph2");
    }

    fn summary(id: &str) -> ProjectSummary {
        ProjectSummary {
            id: id.into(),
            name: "web".into(),
            mode: "relay".into(),
            role: "owner".into(),
            owner_email: String::new(),
            storage_bytes: 0,
            host_online: false,
            created_at: String::new(),
        }
    }

    #[test]
    fn a_project_the_server_removed_is_made_again_and_the_old_id_ends_the_new_one() {
        claim(summary("pr1"));
        let base = scratch("renew");
        let dirs = Dirs::under(&base.join("home"));
        links::record(&dirs, &base, "pr1", "web", "https://proj.sh").unwrap();
        watch_link(&dirs, &base, "pr1");
        let made = r#"{"id":"pr2","name":"web","mode":"relay","role":"owner"}"#.to_owned();
        let (url, t) = stub(vec![(200, "[]".into()), (201, made)]);
        let p = renew_relay_project(&account(&url), "web", "pr1").unwrap();
        assert_eq!(p.id, "pr2");
        let seen = t.join().unwrap();
        assert!(seen[1].starts_with("POST /v1/projects"), "{seen:?}");
        assert!(is_owned("pr1") && is_owned("pr2"));
        let link = links::list(&dirs).unwrap();
        assert_eq!(
            link[0].project_id, "pr2",
            "the directory link follows the project"
        );

        let (url, t) = stub(vec![(200, "{}".into())]);
        end_relay_project(&dirs, &account(&url), &base, "pr1").unwrap();
        assert!(t.join().unwrap()[0].starts_with("DELETE /v1/projects/pr2"));
        assert!(!is_owned("pr1") && !is_owned("pr2"));
        assert!(links::list(&dirs).unwrap().is_empty());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_project_made_by_someone_else_under_the_name_is_not_replaced() {
        claim(summary("pq1"));
        let (url, t) = stub(vec![(200, listing("other", "relay", false))]);
        let m = conflict_text(renew_relay_project(&account(&url), "web", "pq1").unwrap_err());
        assert!(m.contains("exists again"), "{m}");
        assert_eq!(t.join().unwrap().len(), 1, "nothing was created");
        owned().retain(|o| o.first != "pq1");
    }

    #[test]
    fn a_finished_guard_releases_on_request_and_deletes_otherwise() {
        let base = scratch("finish");
        let dirs = Dirs::under(&base.join("home"));

        claim(summary("pf1"));
        links::record(&dirs, &base, "pf1", "web", "https://proj.sh").unwrap();
        let (url, t) = stub(Vec::new());
        EndGuard::new(&dirs, &account(&url), &base, "pf1").finish(true, false);
        assert!(t.join().unwrap().is_empty(), "no delete was sent");
        assert!(!is_owned("pf1"));
        assert!(links::list(&dirs).unwrap().is_empty());

        claim(summary("pf2"));
        let (url, t) = stub(vec![(200, "{}".into())]);
        EndGuard::new(&dirs, &account(&url), &base, "pf2").finish(false, true);
        assert!(t.join().unwrap()[0].starts_with("DELETE /v1/projects/pf2"));
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_project_taken_back_survives_a_failure_and_still_ends_with_a_clean_quit() {
        let base = scratch("taken");
        let dirs = Dirs::under(&base.join("home"));
        // an early return drops the guard; a session that failed finishes it
        for (id, drop_it) in [("pt1", true), ("pt2", false)] {
            take_back(summary(id));
            let (url, t) = stub(Vec::new());
            let end = EndGuard::new(&dirs, &account(&url), &base, id);
            if drop_it {
                drop(end);
            } else {
                end.finish(false, true);
            }
            assert!(t.join().unwrap().is_empty(), "{id}: no delete was sent");
            assert!(!is_owned(id));
        }
        take_back(summary("pt3"));
        let (url, t) = stub(vec![(200, "{}".into())]);
        EndGuard::new(&dirs, &account(&url), &base, "pt3").finish(false, false);
        assert!(t.join().unwrap()[0].starts_with("DELETE /v1/projects/pt3"));
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_released_project_is_never_deleted_and_loses_only_its_link() {
        claim(summary("pl1"));
        let base = scratch("release");
        let dirs = Dirs::under(&base.join("home"));
        links::record(&dirs, &base, "pl1", "web", "https://proj.sh").unwrap();
        release_relay_project(&dirs, &base, "pl1");
        assert!(!is_owned("pl1"));
        assert!(links::list(&dirs).unwrap().is_empty());
        let (url, t) = stub(Vec::new());
        end_relay_project(&dirs, &account(&url), &base, "pl1").unwrap();
        assert!(t.join().unwrap().is_empty(), "no delete was sent");
        fs::remove_dir_all(&base).unwrap();
    }
}
