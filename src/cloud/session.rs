// a relay project lives as long as its host: ending the host session deletes it

use super::{
    Account,
    api::{ApiError, ProjectMode, ProjectPatch, ProjectSummary},
};
use crate::{config::Dirs, links};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

const END_TIMEOUT: Duration = Duration::from_secs(5);

// the server reaps a relay project this long after its host disconnects
pub const REAP_SECS: u64 = 120;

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

// the owner's relay project named `name` becomes hosted by this machine, or is created when there is none
pub fn register_relay_project(acct: &Account, name: &str) -> Result<ProjectSummary, RegisterError> {
    let api = acct.api();
    let existing = api
        .projects()
        .map_err(RegisterError::Api)?
        .into_iter()
        .find(|p| p.role == "owner" && p.name == name);
    match existing {
        Some(p) if p.mode == "relay" => {
            let patch = ProjectPatch {
                host_machine_id: Some(acct.machine_id.clone()),
                ..ProjectPatch::default()
            };
            api.update_project(&p.id, &patch)
                .map_err(RegisterError::Api)?;
            Ok(p)
        }
        Some(_) => Err(RegisterError::NotRelay(name.to_owned())),
        None => named(
            name,
            api.create_project(name, ProjectMode::Relay)
                .map_err(RegisterError::Api)?,
        ),
    }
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
            "could not end the relay project ({e}); the server removes it {REAP_SECS} s after the host disconnects"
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

// deletes the relay project and the local link for `root`; the link goes either way, as the project is gone within the reap delay
pub fn end_relay_project(
    dirs: &Dirs,
    acct: &Account,
    root: &Path,
    project_id: &str,
) -> Result<(), String> {
    let r = acct.api().delete_project_within(project_id, END_TIMEOUT);
    forget_link(dirs, root, project_id);
    ended(r)
}

// ends the relay project when dropped, so every way out of a host session (error, signal, quit) cleans up
pub struct EndGuard {
    dirs: Dirs,
    acct: Account,
    root: PathBuf,
    project_id: String,
}

impl EndGuard {
    pub fn new(dirs: &Dirs, acct: &Account, root: &Path, project_id: &str) -> Self {
        Self {
            dirs: dirs.clone(),
            acct: acct.clone(),
            root: root.to_path_buf(),
            project_id: project_id.to_owned(),
        }
    }
}

impl Drop for EndGuard {
    fn drop(&mut self) {
        if let Err(why) = end_relay_project(&self.dirs, &self.acct, &self.root, &self.project_id) {
            eprintln!("proj: {why}");
        }
    }
}

#[cfg(test)]
mod tests {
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
        assert!(e.contains("offline") && e.contains("120 s"), "{e}");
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
}
