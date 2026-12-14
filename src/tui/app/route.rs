// where the user is: the current view, and the project (if any) the console is scoped to
use crate::tui::{UiBus, UiCmd, compose::Dir};
use crossbeam_channel::{Receiver, Sender};
use std::{
    any::Any,
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Route {
    Overview,
    Sync,
    Git,
    Builds,
    Machines,
    Jobs,
    Account,
    Help,
}

impl Route {
    pub const ALL: [Route; 8] = [
        Route::Overview,
        Route::Sync,
        Route::Git,
        Route::Builds,
        Route::Machines,
        Route::Jobs,
        Route::Account,
        Route::Help,
    ];

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|r| *r == self).unwrap_or(0)
    }

    pub fn label(self) -> &'static str {
        match self {
            Route::Overview => "Overview",
            Route::Sync => "Sync",
            Route::Git => "Git",
            Route::Builds => "Builds",
            Route::Machines => "Machines",
            Route::Jobs => "Jobs",
            Route::Account => "Account",
            Route::Help => "Help",
        }
    }

    // the tab label when the full one does not fit
    pub fn short(self) -> &'static str {
        match self {
            Route::Overview => "Over",
            Route::Builds => "Build",
            Route::Machines => "Mach",
            Route::Account => "Acct",
            other => other.label(),
        }
    }

    pub fn digit(self) -> char {
        char::from_digit(self.index() as u32 + 1, 10).unwrap_or('1')
    }

    pub fn from_digit(c: char) -> Option<Route> {
        let n = c.to_digit(10)? as usize;
        Self::ALL.get(n.checked_sub(1)?).copied()
    }

    pub fn step(self, d: isize) -> Route {
        let n = Self::ALL.len() as isize;
        Self::ALL[(self.index() as isize + d).rem_euclid(n) as usize]
    }
}

// a project the console is open on; `root` is None for a cloud project with no local copy
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectRef {
    pub id: Option<String>,
    pub name: String,
    pub root: Option<PathBuf>,
    pub mode: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scope {
    pub project: Option<ProjectRef>,
}

impl Scope {
    pub fn root(&self) -> Option<&Path> {
        self.project.as_ref().and_then(|p| p.root.as_deref())
    }

    pub fn name(&self) -> Option<&str> {
        self.project.as_ref().map(|p| p.name.as_str())
    }
}

// a route as the console shows it: Overview is the dashboard (Home) outside a project and the project's own page inside one.
// the view behind it, its tab label, its breadcrumb and its help section all come from here
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Home,
    Overview,
    Sync,
    Git,
    Builds,
    Machines,
    Jobs,
    Account,
    Help,
}

impl Page {
    pub fn of(route: Route, scope: &Scope) -> Page {
        match route {
            Route::Overview if scope.project.is_none() => Page::Home,
            Route::Overview => Page::Overview,
            Route::Sync => Page::Sync,
            Route::Git => Page::Git,
            Route::Builds => Page::Builds,
            Route::Machines => Page::Machines,
            Route::Jobs => Page::Jobs,
            Route::Account => Page::Account,
            Route::Help => Page::Help,
        }
    }

    pub fn route(self) -> Route {
        match self {
            Page::Home | Page::Overview => Route::Overview,
            Page::Sync => Route::Sync,
            Page::Git => Route::Git,
            Page::Builds => Route::Builds,
            Page::Machines => Route::Machines,
            Page::Jobs => Route::Jobs,
            Page::Account => Route::Account,
            Page::Help => Route::Help,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Page::Home => "Home",
            other => other.route().label(),
        }
    }

    // the tab labels in tab order for a scope
    pub fn tab_labels(scope: &Scope) -> [&'static str; 8] {
        Route::ALL.map(|r| Page::of(r, scope).label())
    }
}

pub enum StartReq {
    Host { root: PathBuf },
    Join { mount: Option<PathBuf> },
}

// a session running on a thread of this process, owned by the console
pub struct Started {
    pub bus: Arc<UiBus>,
    pub wake: Receiver<()>,
    pub cmds: Sender<UiCmd>,
    pub done: Receiver<io::Result<()>>,
    // keeps the control socket and the session thread handle alive for as long as the session
    pub keep: Box<dyn Any + Send>,
}

pub type StartFn = Box<dyn Fn(StartReq) -> Result<Started, String> + Send>;

pub struct Router {
    pub route: Route,
    pub scope: Scope,
}

impl Router {
    pub fn new(route: Route, scope: Scope) -> Self {
        Self { route, scope }
    }

    // the slide direction between two routes: later tabs enter from the right
    pub fn direction(from: Route, to: Route) -> Dir {
        if to.index() >= from.index() {
            Dir::Left
        } else {
            Dir::Right
        }
    }

    // moves to `to`; None when already there
    pub fn go(&mut self, to: Route) -> Option<(Route, Route)> {
        if to == self.route {
            return None;
        }
        let from = std::mem::replace(&mut self.route, to);
        Some((from, to))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digits_map_to_routes_and_back() {
        for r in Route::ALL {
            assert_eq!(Route::from_digit(r.digit()), Some(r));
        }
        assert_eq!(Route::from_digit('0'), None);
        assert_eq!(Route::from_digit('9'), None);
        assert_eq!(Route::from_digit('x'), None);
    }

    #[test]
    fn stepping_wraps_in_both_directions() {
        assert_eq!(Route::Help.step(1), Route::Overview);
        assert_eq!(Route::Overview.step(-1), Route::Help);
        assert_eq!(Route::Sync.step(2), Route::Builds);
        assert_eq!(Route::Builds.step(1), Route::Machines);
        assert_eq!(Route::Machines.step(1), Route::Jobs);
    }

    #[test]
    fn going_to_the_current_route_is_a_no_op_and_direction_follows_tab_order() {
        let mut r = Router::new(Route::Git, Scope::default());
        assert_eq!(r.go(Route::Git), None);
        assert_eq!(r.go(Route::Help), Some((Route::Git, Route::Help)));
        assert_eq!(Router::direction(Route::Git, Route::Help), Dir::Left);
        assert_eq!(Router::direction(Route::Help, Route::Sync), Dir::Right);
    }

    #[test]
    fn overview_is_home_outside_a_project_and_every_page_names_itself_once() {
        let outside = Scope::default();
        let inside = Scope {
            project: Some(ProjectRef {
                id: None,
                name: "site".into(),
                root: None,
                mode: None,
            }),
        };
        assert_eq!(Page::of(Route::Overview, &outside), Page::Home);
        assert_eq!(Page::of(Route::Overview, &inside), Page::Overview);
        assert_eq!(
            Page::tab_labels(&outside),
            [
                "Home", "Sync", "Git", "Builds", "Machines", "Jobs", "Account", "Help"
            ]
        );
        assert_eq!(
            Page::tab_labels(&inside),
            [
                "Overview", "Sync", "Git", "Builds", "Machines", "Jobs", "Account", "Help"
            ]
        );
        for r in Route::ALL {
            assert_eq!(Page::of(r, &inside).route(), r);
            assert_eq!(Page::of(r, &outside).route(), r);
        }
        assert_eq!(Route::Overview.short(), "Over");
        assert_eq!(Route::Git.short(), "Git");
    }

    #[test]
    fn a_scope_without_a_local_copy_has_a_name_but_no_root() {
        let s = Scope {
            project: Some(ProjectRef {
                id: Some("p1".into()),
                name: "site".into(),
                root: None,
                mode: None,
            }),
        };
        assert_eq!(s.name(), Some("site"));
        assert_eq!(s.root(), None);
        assert_eq!(Scope::default().name(), None);
    }
}
