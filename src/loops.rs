// a project mounted inside the folder this device hosts it from, or hosted from inside its own mount, would serve
// its own copy back to itself without end

use crate::config::Dirs;
use crate::links::{self, LinkInfo};
use crate::net::conn::on_this_machine;
use crate::proto::{Name, hs::Role};
use crate::sys;
use crate::tui::{UiSnapshot, app::attach::scan};
use std::{
    net::SocketAddr,
    path::{Component, Path, PathBuf},
};

#[derive(Clone, Copy, Debug)]
pub enum Joining<'a> {
    Lan(SocketAddr),
    Cloud { id: &'a str, label: &'a str },
}

// the path as the disk has it: links resolved as far as it exists, the rest as it will be made
fn real(p: &Path) -> PathBuf {
    let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    for base in abs.ancestors() {
        let Ok(mut at) = sys::paths::canonicalize(base) else {
            continue;
        };
        for c in abs
            .strip_prefix(base)
            .into_iter()
            .flat_map(Path::components)
        {
            match c {
                Component::ParentDir => {
                    at.pop();
                }
                c => at.push(c),
            }
        }
        return at;
    }
    abs
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (sys::stat_key_path(a, true), sys::stat_key_path(b, true)) {
        (Ok(a), Ok(b)) => (a.dev, a.ino) == (b.dev, b.ino),
        _ => false,
    }
}

// whether `at` is `dir` or lies in it, also where a bind mount or another case spells it differently
fn within(at: &Path, dir: &Path) -> bool {
    at.starts_with(dir) || at.ancestors().any(|a| same_dir(a, dir))
}

fn overlap(a: &Path, b: &Path) -> bool {
    let (a, b) = (real(a), real(b));
    within(&a, &b) || within(&b, &a)
}

fn answers_at(host: &UiSnapshot, at: SocketAddr) -> bool {
    host.listen.is_some_and(|l| l.port() == at.port()) && on_this_machine(at)
}

// the sessions of this device as they were when a command first asked; asking takes long when one is suspended
#[derive(Default)]
pub struct Here {
    sessions: Vec<UiSnapshot>,
    linked: Vec<LinkInfo>,
}

impl Here {
    pub fn look(dirs: &Dirs) -> Self {
        Self {
            sessions: scan(dirs),
            linked: links::list(dirs).unwrap_or_default(),
        }
    }

    fn hosts(&self) -> impl Iterator<Item = (&PathBuf, &UiSnapshot)> {
        self.sessions
            .iter()
            .filter(|s| s.role == Role::Host)
            .filter_map(|s| Some((s.root.as_ref()?, s)))
    }

    // whether a host running on this device answers at this address
    pub fn hosted_at(&self, at: SocketAddr) -> bool {
        self.hosts().any(|(_, h)| answers_at(h, at))
    }

    // what the host here that serves the relay project `project_ref` names calls it
    pub fn serves(&self, project: &str) -> Option<Name> {
        self.hosts()
            .find(|(_, h)| h.serves.as_deref() == Some(project))
            .and_then(|(_, h)| h.project.clone())
    }

    // whether a mount there would touch a folder this device hosts, whatever the project
    pub fn near(&self, mount: &Path) -> bool {
        self.hosts().any(|(root, _)| overlap(mount, root))
    }

    pub fn refuse_join(&self, mount: &Path, what: Joining<'_>) -> Result<(), String> {
        let same = |root: &Path, h: &UiSnapshot| match what {
            Joining::Lan(at) => answers_at(h, at),
            Joining::Cloud { id, label } => match self.linked.iter().find(|l| l.path == *root) {
                Some(l) => l.project_id == id,
                None => h.host_addr.as_deref() == Some(label),
            },
        };
        match self
            .hosts()
            .find(|(root, h)| same(root, h) && overlap(mount, root))
        {
            None => Ok(()),
            Some((root, _)) => Err(format!(
                "{} overlaps {}, the folder this device hosts the project from, so the project would contain itself; choose a mount point outside it",
                mount.display(),
                root.display()
            )),
        }
    }

    pub fn refuse_host(&self, root: &Path, project: &str) -> Result<(), String> {
        let mount = self
            .sessions
            .iter()
            .filter(|s| s.role != Role::Host)
            .filter(|s| s.project.as_ref().is_some_and(|p| p.as_str() == project))
            .filter_map(|s| s.mount.as_ref())
            .find(|m| overlap(root, m));
        match mount {
            None => Ok(()),
            Some(m) => Err(format!(
                "{} overlaps {}, where {project} is mounted on this device, so the project would contain itself; host the project's own folder instead",
                root.display(),
                m.display()
            )),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::ctl::{self, CtlServer, Handler};
    use std::fs;

    // short enough that a control socket fits in it, or the sessions of other tests would be in sight
    struct Short(PathBuf);

    impl Drop for Short {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn short() -> Short {
        let mut r = [0u8; 4];
        getrandom::fill(&mut r).unwrap();
        let p = std::env::temp_dir().join(format!("pl{}", crate::crypto::trust::hex(&r)));
        sys::private::create_new_dir(&p).unwrap();
        Short(sys::paths::canonicalize(&p).unwrap())
    }

    struct Home {
        dirs: Dirs,
        base: PathBuf,
        _tmp: Short,
    }

    fn home() -> Home {
        let tmp = short();
        let base = tmp.0.clone();
        let dirs = Dirs::under(&base.join("h"));
        dirs.ensure().unwrap();
        assert!(dirs.ctl_socket("guest", "g").unwrap().starts_with(&base));
        Home {
            dirs,
            base,
            _tmp: tmp,
        }
    }

    impl Home {
        fn dir(&self, rel: &str) -> PathBuf {
            let p = self.base.join(rel);
            fs::create_dir_all(&p).unwrap();
            p
        }

        fn session(&self, id: &str, role: Role, fill: impl FnOnce(&mut UiSnapshot)) -> CtlServer {
            let mut s = UiSnapshot::new(role);
            s.project = Name::new("web").ok();
            fill(&mut s);
            let text = crate::tui::report(&s);
            let word = if role == Role::Host { "host" } else { "guest" };
            let sock = self.dirs.ctl_socket(word, id).unwrap();
            ctl::serve(&sock, Handler::text(move |_| text.clone())).unwrap()
        }
    }

    #[test]
    fn a_mount_over_in_or_around_the_hosted_folder_is_refused_and_beside_it_is_not() {
        let h = home();
        let root = h.dir("code/web");
        let at: SocketAddr = "127.0.0.1:47480".parse().unwrap();
        let _host = h.session("h", Role::Host, |s| {
            s.root = Some(root.clone());
            s.listen = Some("0.0.0.0:47480".parse().unwrap());
        });
        std::os::unix::fs::symlink(&root, h.base.join("link")).unwrap();
        let refused =
            |rel: &str, at| Here::look(&h.dirs).refuse_join(&h.base.join(rel), Joining::Lan(at));
        for rel in [
            "code/web",
            "code/web/new",
            "code/web/a/b/c",
            "code",
            "link",
            "link/new/deeper",
            "code/other/../web/new",
        ] {
            let e = refused(rel, at).unwrap_err();
            assert!(e.contains("contain itself"), "{rel}: {e}");
            assert!(Here::look(&h.dirs).near(&h.base.join(rel)), "{rel}");
            assert!(!h.base.join("code/web/new").exists(), "nothing is made");
        }
        for rel in ["code/web2", "mnt/web", "code/webs/x"] {
            assert!(refused(rel, at).is_ok(), "{rel}");
            assert!(!Here::look(&h.dirs).near(&h.base.join(rel)), "{rel}");
        }
        // another host, by its port or its machine, may show anywhere
        assert!(refused("code/web/new", "127.0.0.1:47481".parse().unwrap()).is_ok());
        assert!(refused("code/web/new", "192.0.2.7:47480".parse().unwrap()).is_ok());
        assert!(Here::look(&h.dirs).hosted_at(at));
        assert!(!Here::look(&h.dirs).hosted_at("192.0.2.7:47480".parse().unwrap()));
    }

    #[test]
    fn a_relay_project_is_told_by_its_id_and_not_by_a_name_it_shares() {
        let h = home();
        let root = h.dir("web");
        let _host = h.session("h", Role::Host, |s| {
            s.root = Some(root.clone());
            s.host_addr = Some("proj.sh/web".into());
        });
        let join = |id: &str, label: &str| {
            Here::look(&h.dirs).refuse_join(&root.join("m"), Joining::Cloud { id, label })
        };
        assert!(join("p1", "proj.sh/web").is_err(), "no link: by its label");
        assert!(join("p1", "proj.sh/api").is_ok());
        links::record(&h.dirs, &root, "p1", "web", "https://proj.sh").unwrap();
        assert!(join("p1", "proj.sh/web").is_err());
        assert!(join("p2", "proj.sh/web").is_ok(), "someone else's web");
    }

    #[test]
    fn hosting_from_inside_a_mount_of_the_same_project_is_refused() {
        let h = home();
        let mount = h.dir("mnt/web");
        let sub = h.dir("mnt/web/sub");
        let _guest = h.session("g", Role::Guest, |s| s.mount = Some(mount.clone()));
        std::os::unix::fs::symlink(&sub, h.base.join("link")).unwrap();
        for root in [&mount, &sub, &h.base.join("link"), &h.base.join("mnt")] {
            let e = Here::look(&h.dirs).refuse_host(root, "web").unwrap_err();
            assert!(e.contains("contain itself"), "{e}");
            assert!(Here::look(&h.dirs).refuse_host(root, "sub").is_ok());
        }
        assert!(
            Here::look(&h.dirs)
                .refuse_host(&h.dir("web"), "web")
                .is_ok()
        );
    }
}
