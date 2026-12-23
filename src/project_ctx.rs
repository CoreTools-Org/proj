// which project a command run in a directory means: `--project`, then the running session whose root or mount
// holds the directory (the deepest wins), then the directory's cloud link
use crate::config::Dirs;
use crate::ctl;
use crate::links::{self, LinkInfo};
use crate::remote::OpErr;
use crossbeam_channel::never;
use std::path::{Path, PathBuf};

// a running proj session on this machine, from its status report
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    pub socket: PathBuf,
    pub role: String,
    pub project: Option<String>,
    // the project root of a host, the mount of a guest, canonical where it exists
    pub root: PathBuf,
    // sessions of one project on this device share it; None before the node is looked after and on an older proj
    pub room: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Flag,
    Session,
    Link,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectCtx {
    pub source: Source,
    pub session: Option<Session>,
    pub link: Option<LinkInfo>,
    // `--project` as given when nothing local matched it; cloud commands resolve it with the account
    pub named: Option<String>,
    pub cwd: PathBuf,
}

fn canonical(p: &Path) -> PathBuf {
    crate::sys::paths::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

// the `session` record of a status report; a host names its root, a guest its mount
pub fn parse_session(socket: &Path, report: &str) -> Option<Session> {
    let line = report.lines().find(|l| l.starts_with("session "))?;
    let mut role = String::new();
    let mut project = None;
    let mut root = None;
    let mut mount = None;
    let mut room = None;
    for t in line.split(' ').skip(1) {
        let Some((k, v)) = t.split_once('=') else {
            continue;
        };
        let v = crate::tui::unescape(v);
        match k {
            "role" => role = v,
            "project" => project = Some(v),
            "root" => root = Some(v),
            "mount" => mount = Some(v),
            "room" => room = Some(v),
            _ => {}
        }
    }
    let at = root.or(mount).filter(|p| !p.is_empty())?;
    Some(Session {
        socket: socket.to_path_buf(),
        role,
        project,
        root: canonical(Path::new(&at)),
        room,
    })
}

// every session that answers on one of the sockets
pub fn sessions(sockets: &[PathBuf]) -> Vec<Session> {
    ctl::reports(sockets, &never())
        .iter()
        .filter_map(|(p, r)| parse_session(p, r))
        .collect()
}

// the session whose root is the nearest ancestor of `cwd` (both canonical)
pub fn deepest<'a>(cwd: &Path, all: &'a [Session]) -> Option<&'a Session> {
    all.iter()
        .filter(|s| cwd.starts_with(&s.root))
        .max_by_key(|s| s.root.components().count())
}

fn by_name<'a>(all: &'a [Session], spec: &str, cwd: &Path) -> Result<Option<&'a Session>, OpErr> {
    let as_path = canonical(Path::new(spec));
    let hits: Vec<&Session> = all
        .iter()
        .filter(|s| s.project.as_deref() == Some(spec) || s.root == as_path)
        .collect();
    match hits.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some(*one)),
        // sessions of one project reach the same node, so the one around the directory or any other will do
        [first, rest @ ..] if first.room.is_some() && rest.iter().all(|s| s.room == first.room) => {
            let around = hits.iter().copied().find(|s| cwd.starts_with(&s.root));
            Ok(Some(around.unwrap_or(first)))
        }
        _ => Err(OpErr::new(
            "ambiguous",
            format!(
                "several running sessions are called '{spec}'; run the command inside the project instead"
            ),
        )),
    }
}

pub fn detect_in(
    dirs: &Dirs,
    cwd: &Path,
    flag: Option<&str>,
    running: &[Session],
) -> Result<ProjectCtx, OpErr> {
    let cwd = canonical(cwd);
    if let Some(spec) = flag.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(s) = by_name(running, spec, &cwd)? {
            return Ok(ProjectCtx {
                source: Source::Flag,
                session: Some(s.clone()),
                link: None,
                named: None,
                cwd,
            });
        }
        let link = links::list(dirs)
            .map_err(|e| OpErr::new("io", format!("directory links: {e}")))?
            .into_iter()
            .find(|l| l.project_id == spec || l.project == spec);
        return Ok(ProjectCtx {
            source: Source::Flag,
            session: None,
            named: link.is_none().then(|| spec.to_owned()),
            link,
            cwd,
        });
    }
    if let Some(s) = deepest(&cwd, running) {
        return Ok(ProjectCtx {
            source: Source::Session,
            session: Some(s.clone()),
            link: links::nearest(dirs, &cwd).ok().flatten(),
            named: None,
            cwd,
        });
    }
    match links::nearest(dirs, &cwd) {
        Ok(Some(link)) => Ok(ProjectCtx {
            source: Source::Link,
            session: None,
            link: Some(link),
            named: None,
            cwd,
        }),
        Ok(None) => Err(OpErr::new(
            "not_found",
            format!(
                "{} is in no running proj session and is linked to no cloud project; run this inside a project, or pass --project",
                cwd.display()
            ),
        )),
        Err(e) => Err(OpErr::new("io", format!("directory links: {e}"))),
    }
}

pub fn detect(dirs: &Dirs, cwd: &Path, flag: Option<&str>) -> Result<ProjectCtx, OpErr> {
    detect_in(dirs, cwd, flag, &sessions(&dirs.ctl_sockets()))
}

impl ProjectCtx {
    // exec, jobs and relay or lan shared files run on the session's node
    pub fn need_session(&self) -> Result<&Session, OpErr> {
        self.session.as_ref().ok_or_else(|| {
            OpErr::new(
                "offline",
                "no running proj session for this project on this machine; start `proj host` or `proj join` for it first",
            )
        })
    }

    // the cloud project id or spec, for cloud shared files without a running session
    pub fn cloud_spec(&self) -> Option<&str> {
        self.link
            .as_ref()
            .map(|l| l.project_id.as_str())
            .or(self.named.as_deref())
    }

    // the working directory relative to the session root, with `/` between parts; None outside it
    pub fn rel_cwd(&self) -> Option<String> {
        let s = self.session.as_ref()?;
        let rel = self.cwd.strip_prefix(&s.root).ok()?;
        let parts: Option<Vec<&str>> = rel.components().map(|c| c.as_os_str().to_str()).collect();
        Some(parts?.join("/"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn scratch(tag: &str) -> PathBuf {
        let mut r = [0u8; 6];
        getrandom::fill(&mut r).unwrap();
        let base =
            std::env::temp_dir().join(format!("proj-pctx-{tag}-{}", crate::crypto::trust::hex(&r)));
        fs::create_dir_all(&base).unwrap();
        canonical(&base)
    }

    fn session(root: &Path, project: &str) -> Session {
        Session {
            socket: root.join("s.sock"),
            role: "host".into(),
            project: Some(project.into()),
            root: canonical(root),
            room: None,
        }
    }

    #[test]
    fn a_status_report_gives_the_root_or_the_mount() {
        let host = "session role=host pid=7 project=web root=/work/my%20web listen=0.0.0.0:7777\nstats tx=1\n";
        let s = parse_session(Path::new("/r/h.sock"), host).unwrap();
        assert_eq!(s.root, PathBuf::from("/work/my web"));
        assert_eq!(s.project.as_deref(), Some("web"));
        assert_eq!(s.role, "host");
        let guest = "session role=guest pid=8 mount=/mnt/web mounted=true\n";
        assert_eq!(
            parse_session(Path::new("/r/g.sock"), guest).unwrap().root,
            PathBuf::from("/mnt/web")
        );
        assert!(parse_session(Path::new("/x"), "session role=guest pid=1\n").is_none());
        assert!(parse_session(Path::new("/x"), "error: unknown request\n").is_none());
    }

    #[test]
    fn the_deepest_session_around_a_nested_cwd_wins() {
        let base = scratch("nest");
        let outer = base.join("outer");
        let inner = outer.join("inner");
        let deep = inner.join("src/deep");
        fs::create_dir_all(&deep).unwrap();
        let all = vec![session(&outer, "outer"), session(&inner, "inner")];
        let dirs = Dirs::under(&base.join("home"));
        let ctx = detect_in(&dirs, &deep, None, &all).unwrap();
        assert_eq!(ctx.source, Source::Session);
        assert_eq!(
            ctx.session.as_ref().unwrap().project.as_deref(),
            Some("inner")
        );
        assert_eq!(ctx.rel_cwd().as_deref(), Some("src/deep"));
        let ctx = detect_in(&dirs, &outer, None, &all).unwrap();
        assert_eq!(
            ctx.session.as_ref().unwrap().project.as_deref(),
            Some("outer")
        );
        assert_eq!(ctx.rel_cwd().as_deref(), Some(""));
        let sibling = base.join("outer-sibling");
        fs::create_dir_all(&sibling).unwrap();
        assert!(
            detect_in(&dirs, &sibling, None, &all).is_err(),
            "a shared name prefix is not an ancestor"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_cwd_resolves_to_the_session_it_points_into() {
        let base = scratch("link");
        let root = base.join("proj");
        fs::create_dir_all(root.join("sub")).unwrap();
        let alias = base.join("alias");
        std::os::unix::fs::symlink(root.join("sub"), &alias).unwrap();
        let all = vec![session(&root, "web")];
        let dirs = Dirs::under(&base.join("home"));
        let ctx = detect_in(&dirs, &alias, None, &all).unwrap();
        assert_eq!(
            ctx.session.as_ref().unwrap().project.as_deref(),
            Some("web")
        );
        assert_eq!(ctx.rel_cwd().as_deref(), Some("sub"));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn without_a_session_a_link_is_enough_and_without_either_nothing_matches() {
        let base = scratch("only-link");
        let dirs = Dirs::under(&base.join("home"));
        let linked = base.join("linked/a/b");
        fs::create_dir_all(&linked).unwrap();
        links::record(
            &dirs,
            &base.join("linked"),
            "p_42",
            "web",
            "https://proj.sh",
        )
        .unwrap();
        let ctx = detect_in(&dirs, &linked, None, &[]).unwrap();
        assert_eq!(ctx.source, Source::Link);
        assert!(ctx.session.is_none());
        assert_eq!(ctx.cloud_spec(), Some("p_42"));
        assert_eq!(ctx.need_session().unwrap_err().code, "offline");

        let bare = base.join("bare");
        fs::create_dir_all(&bare).unwrap();
        let e = detect_in(&dirs, &bare, None, &[]).unwrap_err();
        assert_eq!(e.code, "not_found");
        assert_eq!(
            crate::output::remote::error_exit(e.code),
            crate::cli::EXIT_NO_MATCH
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn the_project_flag_picks_a_session_or_a_link_or_is_kept_for_the_account() {
        let base = scratch("flag");
        let dirs = Dirs::under(&base.join("home"));
        let root = base.join("web");
        let elsewhere = base.join("elsewhere");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&elsewhere).unwrap();
        let all = vec![session(&root, "web")];
        let ctx = detect_in(&dirs, &elsewhere, Some("web"), &all).unwrap();
        assert_eq!(ctx.source, Source::Flag);
        assert!(ctx.session.is_some());
        assert_eq!(ctx.rel_cwd(), None, "the cwd is outside the session");
        links::record(&dirs, &elsewhere, "p_7", "api", "https://proj.sh").unwrap();
        let ctx = detect_in(&dirs, &root, Some("api"), &all).unwrap();
        assert_eq!(ctx.cloud_spec(), Some("p_7"));
        let ctx = detect_in(&dirs, &root, Some("owner/other"), &all).unwrap();
        assert_eq!(ctx.named.as_deref(), Some("owner/other"));
        assert_eq!(ctx.cloud_spec(), Some("owner/other"));
        let twice = vec![session(&root, "web"), session(&elsewhere, "web")];
        assert_eq!(
            detect_in(&dirs, &root, Some("web"), &twice)
                .unwrap_err()
                .code,
            "ambiguous"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn sessions_of_one_project_are_no_ambiguity_as_they_reach_one_node() {
        let base = scratch("room");
        let dirs = Dirs::under(&base.join("home"));
        let (a, b, away) = (base.join("a"), base.join("b"), base.join("away"));
        for p in [&a, &b, &away] {
            fs::create_dir_all(p).unwrap();
        }
        let in_room = |root: &Path, room: &str| Session {
            room: Some(room.into()),
            ..session(root, "web")
        };
        let all = vec![in_room(&a, "r1"), in_room(&b, "r1")];
        let at = |cwd: &Path, all: &[Session]| {
            detect_in(&dirs, cwd, Some("web"), all).map(|c| c.session.unwrap().root)
        };
        assert_eq!(at(&b, &all).unwrap(), b, "the one around the directory");
        assert_eq!(at(&away, &all).unwrap(), a);
        let other = vec![in_room(&a, "r1"), in_room(&b, "r2")];
        assert_eq!(at(&b, &other).unwrap_err().code, "ambiguous");

        let report = "session role=guest pid=8 project=web mount=/mnt/web mounted=true room=0a\n";
        let s = parse_session(Path::new("/r/g.sock"), report).unwrap();
        assert_eq!(s.room.as_deref(), Some("0a"));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn running_sessions_are_found_through_their_control_sockets() {
        let base = scratch("sock");
        let run = base.join("run");
        crate::sys::private::create_dir(&run).unwrap();
        let root = base.join("proj");
        fs::create_dir_all(root.join("x")).unwrap();
        let report = format!(
            "session role=host pid=1 project=p root={}\n",
            root.display()
        );
        let sock = run.join("host-1.sock");
        let srv = ctl::serve(&sock, ctl::Handler::text(move |_| report.clone())).unwrap();
        let found = sessions(&[sock.clone(), run.join("missing.sock")]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].root, root);
        assert_eq!(deepest(&root.join("x"), &found).unwrap().socket, sock);
        drop(srv);
        let _ = fs::remove_dir_all(&base);
    }
}
