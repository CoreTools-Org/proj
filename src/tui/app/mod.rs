// `App` is a plain state machine (messages in, drawing and `Cmd`s out); `run` owns the terminal and threads
pub mod attach;
pub mod chrome;
pub mod closing;
pub mod cloud;
pub mod folder;
pub mod input;
pub mod motion;
pub mod msg;
pub mod nav;
pub mod reader;
pub mod route;
pub mod session;
pub mod settings;

use self::{
    attach::{AttachReq, AttachResp, AttachWorker, LocalIndex, Recent},
    chrome::{HeaderData, HeaderStatus, ModalOut, Modals, TabBar, Toasts},
    closing::{Advance, Closing, ENDED_BADLY, Plan, Report, Step},
    cloud::{CloudReq, CloudResp, CloudWorker},
    motion::Motion,
    msg::{Data, Effect, Fx, HitId, HitMap, Modal, Msg, Toast, Ui},
    reader::Reader,
    route::{Page, ProjectRef, Route, Router, Scope, StartFn, StartReq, Started},
    session::{LanHost, Owner, Sessions},
    settings::Settings,
};
use crate::{
    config::{self, Dirs},
    git::{
        self, GitReq, GitResp,
        forge::{ForgeReq, ForgeResp, ForgeWorker},
    },
    links,
    proto::hs::Role,
    run::{RunEvent, RunManager, RunReq},
    settings as central,
    tui::{
        Ends, Restore, UiBus, UiCmd, UiSnapshot, anim, bell, compose, dither,
        ds::wordmark,
        feed::{Entry, FeedSlot},
        focus_on, forced, frame_gap, mouse_follow, on_signal, paste_on, prompt_appeared,
        theme::Theme,
        view::Scene,
        views::{
            View,
            account::AccountView,
            boot::{SPLASH_MAX, Splash, intro},
            builds::BuildsView,
            closing as closing_screen, common,
            git::GitView,
            help::HelpView,
            home::HomeView,
            jobs::JobsView,
            machines::MachinesView,
            overview::OverviewView,
            sync::SyncView,
        },
    },
    update,
};
use crossbeam_channel::{Receiver, Sender, at, bounded, never, select};
use ratatui::{
    DefaultTerminal, Frame,
    buffer::Buffer,
    crossterm::{
        cursor::SetCursorStyle,
        event::{
            Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
            MouseEventKind,
        },
        execute, queue,
        terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate},
    },
    layout::Rect,
};
use std::{
    any::Any,
    collections::VecDeque,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

const DATA_QUEUE: usize = 64;
const OWNERS_KEEP: usize = 64;
const FEED_POLL: Duration = Duration::from_millis(250);
const ATTACH_POLL: Duration = Duration::from_secs(1);
// who hosts the project in scope is asked again this often while Sync or Overview shows it
const PRESENCE_POLL: Duration = Duration::from_secs(15);
const CMD_TIMEOUT: Duration = Duration::from_secs(1);
const ACTIVITY_ROWS: usize = 24;
// the one global key every footer ends on; the rest are in Help
const HELP_KEY: (&str, &str) = ("?", "help");

// section, key, action of what `App::key` and `App::mouse` handle themselves; Help draws its Global sheet from this
pub fn global_keymap() -> &'static [(&'static str, &'static str, &'static str)] {
    &[
        (
            "Global",
            "1-8",
            "home or overview, sync, git, builds, machines, jobs, account, help",
        ),
        ("Global", "[ ]", "previous or next view"),
        ("Global", "?", "help, opened on the current view's keys"),
        ("Global", "r", "refresh the current view"),
        (
            "Global",
            "q",
            "quit; a second press forces it when a session is stopping",
        ),
        ("Global", "ctrl-l", "redraw the screen"),
        (
            "Global",
            "esc",
            "close a card or clear a selection first, then back one level: view, project, dashboard",
        ),
        (
            "Global",
            "backspace",
            "back one level, when no text field has the cursor",
        ),
        (
            "Global",
            "click",
            "focus a pane, select an item; a double click opens it; the breadcrumb climbs",
        ),
        (
            "Global",
            "wheel",
            "scrolls the pane under the pointer, focus stays where it is",
        ),
    ]
}
// two clicks on the same item within this open it, the way enter does
const DOUBLE_CLICK: Duration = Duration::from_millis(400);
// the root of the breadcrumb: the dashboard
const ROOT_CRUMB: &str = "Home";

pub enum Launch<'a, 'b> {
    // `proj` with no arguments: the console, on `start`
    Console {
        root: Option<PathBuf>,
        start: Route,
        start_fn: Option<StartFn>,
        signals: Receiver<i32>,
    },
    // `proj host` and `proj join`: a session of this process, opened on Sync
    Session {
        bus: &'a UiBus,
        wake: &'a Receiver<()>,
        cmds: &'a Sender<UiCmd>,
        ends: &'a mut Ends<'b>,
        root: Option<PathBuf>,
    },
}

// work the app asks the outside world for; `run` carries it out
pub enum Cmd {
    Git(u64, GitReq),
    Forge(u64, ForgeReq),
    Cloud(u64, CloudReq),
    Run(RunReq),
    Ui(UiCmd),
    OpenDiff(Box<Entry>),
    Start(StartReq),
    StartCloud(attach::CloudStart),
    SpawnForge(String),
    ResetWorkers,
    OpenUrl(String),
    Clipboard(String),
    Edit(PathBuf),
    SetConfig(String, String),
    Remember(Recent),
    AttachIndex,
    Bell,
    // the background steps of the closing phase; each reports as `Data::Closing`
    Maintain,
    // leave now
    Exit,
    // leave now, with the error a forced stop carries
    Force,
}

pub struct AppCfg {
    pub settings: Settings,
    pub root: Option<PathBuf>,
    pub start: Route,
    // a session of this process (host or join) is the point of this run
    pub session: bool,
    pub splash: bool,
    pub update_hint: Option<String>,
    // the proj directories exist, so quitting can prune the build cache and clear stale files
    pub maintenance: bool,
}

struct Views {
    overview: OverviewView,
    home: HomeView,
    sync: SyncView,
    git: GitView,
    builds: BuildsView,
    machines: MachinesView,
    jobs: JobsView,
    account: AccountView,
    help: HelpView,
}

struct Boot {
    start: Instant,
    splash: Splash,
    ready: bool,
    skipped: bool,
    shown: bool,
}

pub fn scope_for(root: Option<PathBuf>) -> Scope {
    let Some(root) = root else {
        return Scope::default();
    };
    let project = match links::linked_project(&root) {
        Some(l) => ProjectRef {
            id: Some(l.project_id),
            name: l.project,
            root: Some(root),
            mode: None,
        },
        None => ProjectRef {
            name: config::project_name(&root).as_str().to_owned(),
            id: None,
            root: Some(root),
            mode: None,
        },
    };
    Scope {
        project: Some(project),
    }
}

// the nearest folder with a .proj file or directory
pub fn marker_root(cwd: &Path) -> Option<PathBuf> {
    cwd.ancestors()
        .find(|a| a.join(".proj").exists())
        .map(Path::to_path_buf)
}

// where `proj` was started: a .proj folder, a linked folder, or the git toplevel; None outside any project
pub fn detect_root(cwd: &Path) -> Option<PathBuf> {
    if let Some(r) = marker_root(cwd) {
        return Some(r);
    }
    if let Some(l) = links::linked_project(cwd) {
        return Some(l.path);
    }
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--show-toplevel"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    let p = PathBuf::from(text.trim());
    p.is_dir().then_some(p)
}

impl Views {
    // the view behind a page: adding a page is one variant of `Page` and one arm in each of these
    fn get(&mut self, page: Page) -> &mut dyn View {
        match page {
            Page::Home => &mut self.home,
            Page::Overview => &mut self.overview,
            Page::Sync => &mut self.sync,
            Page::Git => &mut self.git,
            Page::Builds => &mut self.builds,
            Page::Machines => &mut self.machines,
            Page::Jobs => &mut self.jobs,
            Page::Account => &mut self.account,
            Page::Help => &mut self.help,
        }
    }

    fn get_ref(&self, page: Page) -> &dyn View {
        match page {
            Page::Home => &self.home,
            Page::Overview => &self.overview,
            Page::Sync => &self.sync,
            Page::Git => &self.git,
            Page::Builds => &self.builds,
            Page::Machines => &self.machines,
            Page::Jobs => &self.jobs,
            Page::Account => &self.account,
            Page::Help => &self.help,
        }
    }
}

pub struct App {
    pub settings: Settings,
    theme: Theme,
    router: Router,
    views: Views,
    tabs: TabBar,
    toasts: Toasts,
    modals: Modals,
    motion: Motion,
    sess: Sessions,
    presence_at: Option<Instant>,
    // the fingerprint and trust store name of each host key this machine has paired with
    trusted_hosts: Vec<([u8; 8], String)>,
    launch_session: bool,
    quit_asked: bool,
    runs: RunManager,
    generation: u64,
    owners: VecDeque<(u64, Route)>,
    boot: Option<Boot>,
    // which look of the wordmark this launch's splash and closing screen show
    art_seed: u64,
    // set from the moment the console starts to leave until it does
    closing: Option<Closing>,
    maintenance: bool,
    focused: bool,
    size: Rect,
    content: Rect,
    hits: HitMap,
    // the parts the last frame's view reported, where the next transition starts from
    last_parts: Vec<Rect>,
    tab_hits: Vec<(Rect, Route)>,
    // the breadcrumb segments of the last frame with their depth
    crumb_hits: Vec<(Rect, usize)>,
    // the last left click on an item, for double clicks
    last_click: Option<(HitId, Instant)>,
    shown: Buffer,
    fade: Option<(Instant, Buffer)>,
    overlay: (usize, Option<Scene>),
    git_head: Option<(String, usize)>,
    cursor: Option<(u16, u16)>,
    dirty: bool,
    urgent: bool,
    last_frame: Option<Instant>,
    redraws: u64,
    epoch: Instant,
    wall_ms: u64,
    cmds: Vec<Cmd>,
    logged_in: Option<bool>,
}

impl App {
    pub fn new(cfg: AppCfg, runs: RunManager, now: Instant) -> Self {
        let theme = cfg.settings.theme();
        let scope = scope_for(cfg.root);
        let mut views = Views {
            overview: OverviewView::new(now),
            home: HomeView::new(now),
            sync: SyncView::new(cfg.settings.depth, now),
            git: GitView::new(),
            builds: BuildsView::new(scope.root().map(Path::to_path_buf)),
            machines: MachinesView::new(now),
            jobs: JobsView::new(now),
            account: AccountView::new(now),
            help: HelpView::new(now),
        };
        views.sync.vs.theme = theme;
        let art_seed = wordmark::launch_seed();
        let boot = (cfg.splash && !cfg.session).then(|| Boot {
            start: now,
            splash: Splash::new(now, cfg.update_hint, cfg.settings.motion, art_seed),
            ready: false,
            skipped: false,
            shown: false,
        });
        Self {
            settings: cfg.settings,
            theme,
            router: Router::new(cfg.start, scope),
            views,
            tabs: TabBar::new(now),
            toasts: Toasts::default(),
            modals: Modals::default(),
            motion: Motion::default(),
            sess: Sessions::default(),
            presence_at: None,
            trusted_hosts: Vec::new(),
            launch_session: cfg.session,
            quit_asked: false,
            runs,
            generation: 0,
            owners: VecDeque::new(),
            boot,
            art_seed,
            closing: None,
            maintenance: cfg.maintenance,
            focused: true,
            size: Rect::default(),
            content: Rect::default(),
            hits: HitMap::default(),
            last_parts: Vec::new(),
            tab_hits: Vec::new(),
            crumb_hits: Vec::new(),
            last_click: None,
            shown: Buffer::default(),
            fade: None,
            overlay: (0, None),
            git_head: None,
            cursor: None,
            dirty: true,
            urgent: false,
            last_frame: None,
            redraws: 0,
            epoch: now,
            wall_ms: crate::tui::now_ms(),
            cmds: Vec::new(),
            logged_in: None,
        }
    }

    // opens the start view: it asks for what it shows
    pub fn begin(&mut self, now: Instant) {
        let r = self.router.route;
        self.send(r, Msg::Shown, now);
        if matches!(r, Route::Account | Route::Overview) {
            self.cmds.push(Cmd::AttachIndex);
        }
        if let Some(b) = self.boot.as_mut() {
            b.ready = !self.cmds.iter().any(|c| {
                matches!(
                    c,
                    Cmd::Git(..) | Cmd::Forge(..) | Cmd::Cloud(..) | Cmd::Run(_)
                )
            });
            b.splash.status = (!b.ready).then(|| format!("loading {}", r.label().to_lowercase()));
        }
    }

    pub fn take_cmds(&mut self) -> Vec<Cmd> {
        std::mem::take(&mut self.cmds)
    }

    pub fn runs(&self) -> &RunManager {
        &self.runs
    }

    pub fn route(&self) -> Route {
        self.router.route
    }

    pub fn scope(&self) -> &Scope {
        &self.router.scope
    }

    pub fn focused(&self) -> bool {
        self.focused
    }

    pub fn urgent(&self) -> bool {
        self.urgent
    }

    pub fn last_frame(&self) -> Option<Instant> {
        self.last_frame
    }

    pub fn redraws(&self) -> u64 {
        self.redraws
    }

    pub fn toast(&mut self, t: Toast, now: Instant) {
        self.toasts.push(t, now);
        self.dirty = true;
    }

    pub fn sync_vs(&mut self) -> &mut crate::tui::view::ViewState {
        &mut self.views.sync.vs
    }

    pub fn has_session(&self) -> bool {
        self.sess.own().is_some()
    }

    pub fn sessions(&self) -> &Sessions {
        &self.sess
    }

    // the page the console is on, which tells Home from a project's Overview
    fn page(&self) -> Page {
        Page::of(self.router.route, &self.router.scope)
    }

    // ---- messages to views ----

    // builds a Ui over the fields a view may read and runs `f` on the view; the effects it pushed come back
    fn with_view<R>(
        &mut self,
        route: Route,
        now: Instant,
        f: impl FnOnce(&mut dyn View, &Ui, &mut Fx) -> R,
    ) -> (R, Vec<Effect>, u64) {
        self.generation += 1;
        let generation = self.generation;
        let mut fx = Fx::new(generation);
        let page = Page::of(route, &self.router.scope);
        let Self {
            views,
            settings,
            sess,
            router,
            runs,
            theme,
            focused,
            epoch,
            wall_ms,
            content,
            ..
        } = self;
        let ui = Ui {
            theme: *theme,
            now,
            wall_ms: *wall_ms,
            focused: *focused,
            epoch: *epoch,
            motion: settings.motion,
            settings,
            snap: sess.own_in(&router.scope),
            sess,
            scope: &router.scope,
            runs,
            area: *content,
        };
        let r = f(views.get(page), &ui, &mut fx);
        (r, fx.list, generation)
    }

    fn send(&mut self, route: Route, msg: Msg, now: Instant) -> bool {
        let (changed, list, generation) =
            self.with_view(route, now, |v, ui, fx| v.update(&msg, ui, fx));
        self.dirty |= changed;
        self.run_effects(route, generation, list, now);
        changed
    }

    fn remember_owner(&mut self, generation: u64, route: Route) {
        self.owners.push_back((generation, route));
        while self.owners.len() > OWNERS_KEEP {
            self.owners.pop_front();
        }
    }

    fn owner_of(&self, generation: u64) -> Option<Route> {
        self.owners
            .iter()
            .rev()
            .find(|(g, _)| *g == generation)
            .map(|(_, r)| *r)
    }

    fn run_effects(&mut self, from: Route, generation: u64, list: Vec<Effect>, now: Instant) {
        for e in list {
            match e {
                Effect::Git(r) => {
                    self.remember_owner(generation, from);
                    self.cmds.push(Cmd::Git(generation, r));
                }
                Effect::Forge(r) => {
                    self.remember_owner(generation, from);
                    self.cmds.push(Cmd::Forge(generation, r));
                }
                Effect::Cloud(r) => {
                    self.remember_owner(generation, from);
                    self.cmds.push(Cmd::Cloud(generation, r));
                }
                Effect::Run(r) => self.cmds.push(Cmd::Run(r)),
                Effect::Ui(c) => {
                    let quit = matches!(c, UiCmd::Quit);
                    if quit {
                        self.sess.stop();
                        self.views.sync.set_quitting();
                    }
                    self.cmds.push(Cmd::Ui(c));
                    if quit {
                        self.begin_closing(now);
                    }
                }
                Effect::StopSession => self.stop_session(now),
                Effect::OpenDiff(entry) => self.cmds.push(Cmd::OpenDiff(entry)),
                Effect::Go(r) => self.go(r, None, now),
                Effect::OpenProject(p) => self.open_project(p, now),
                Effect::Start(r) => {
                    if self.refuse_second_session(now) {
                        continue;
                    }
                    let scope = self.router.scope.project.as_ref();
                    let (what, owner) = match &r {
                        StartReq::Host { root } => {
                            ("hosting here".to_owned(), Owner::of(scope).with_root(root))
                        }
                        StartReq::Join { .. } => (
                            "joining a host on this network".to_owned(),
                            Owner::of(scope),
                        ),
                    };
                    self.sess.request(what, owner, now);
                    self.cmds.push(Cmd::Start(r));
                }
                Effect::StartCloud(r) => {
                    if self.refuse_second_session(now) {
                        continue;
                    }
                    self.sess
                        .request(r.label(), owner_of_cloud(&r, &self.router.scope), now);
                    self.go(Route::Sync, None, now);
                    self.cmds.push(Cmd::StartCloud(r));
                }
                Effect::Toast(t) => self.toasts.push(t, now),
                Effect::Modal(m) => self.modals.push(m),
                Effect::CloseModal => self.modals.close(),
                Effect::Bell => self.cmds.push(Cmd::Bell),
                Effect::Quit => self.quit_request(now),
                Effect::Exit => self.begin_closing(now),
                Effect::OpenUrl(u) => self.cmds.push(Cmd::OpenUrl(u)),
                Effect::Clipboard(t) => {
                    self.toasts.push(
                        Toast::Ok(format!("copied {}", crate::tui::view::clean(&t, 40))),
                        now,
                    );
                    self.cmds.push(Cmd::Clipboard(t));
                }
                Effect::Edit(p) => self.cmds.push(Cmd::Edit(p)),
                Effect::SetConfig { key, value } => self.cmds.push(Cmd::SetConfig(key, value)),
                Effect::All(list) => self.run_effects(from, generation, list, now),
            }
        }
        self.dirty = true;
    }

    // ---- navigation ----

    pub fn go(&mut self, to: Route, dir: Option<compose::Dir>, now: Instant) {
        let Some((from, to)) = self.router.go(to) else {
            return;
        };
        let dir = dir.unwrap_or_else(|| Router::direction(from, to));
        self.begin_motion(dir, now);
        self.send(from, Msg::Hidden, now);
        self.send(to, Msg::Shown, now);
        if matches!(to, Route::Account | Route::Overview) {
            self.cmds.push(Cmd::AttachIndex);
        }
        self.dirty = true;
    }

    // starts the view transition from the last frame's content, when motion allows one
    fn begin_motion(&mut self, dir: compose::Dir, now: Instant) {
        if let Some(kind) = Motion::kind_for(&self.settings, dir, self.focused)
            && self.shown.area == self.size
            && self.content.area() > 0
        {
            let prev = compose::extract(&self.shown, self.content);
            self.motion
                .begin_with(prev, self.last_parts.clone(), kind, now);
        }
    }

    fn open_project(&mut self, p: ProjectRef, now: Instant) {
        if let Some(root) = p.root.clone() {
            self.cmds.push(Cmd::Remember(Recent {
                path: root,
                name: p.name.clone(),
                id: p.id.clone(),
            }));
        }
        self.router.scope = Scope {
            project: Some(p.clone()),
        };
        self.rescope();
        self.views.git = GitView::new();
        self.views.builds = BuildsView::new(p.root);
        self.views.overview = OverviewView::new(now);
        self.git_head = None;
        self.owners.clear();
        self.cmds.push(Cmd::ResetWorkers);
        // a project is deeper than the account, so the view rises into place
        self.go_forced(Route::Overview, compose::Dir::Up, now);
    }

    // like `go`, but also when the route is already current: the scope under it changed
    fn go_forced(&mut self, to: Route, dir: compose::Dir, now: Instant) {
        if self.router.route == to {
            self.motion.cancel();
            self.begin_motion(dir, now);
            self.send(to, Msg::Shown, now);
            self.dirty = true;
        } else {
            self.go(to, Some(dir), now);
        }
    }

    // the dashboard again: the console drops the project scope, the way opening one took it
    fn leave_project(&mut self, now: Instant) {
        self.router.scope = Scope::default();
        self.rescope();
        self.views.git = GitView::new();
        self.views.builds = BuildsView::new(None);
        self.views.overview = OverviewView::new(now);
        self.git_head = None;
        self.owners.clear();
        self.cmds.push(Cmd::ResetWorkers);
        // the dashboard is shallower than a project, so the view sinks back into place
        self.go_forced(Route::Overview, compose::Dir::Down, now);
    }

    // the breadcrumb from the dashboard down to the current place: Home, the project, then the view unless it is the first
    pub fn crumbs(&self) -> Vec<String> {
        let mut v = vec![ROOT_CRUMB.to_owned()];
        if let Some(n) = self.router.scope.name() {
            v.push(crate::tui::view::clean(n, 60));
        }
        if self.router.route != Route::Overview {
            v.push(self.page().label().to_owned());
        }
        v
    }

    fn back(&mut self, now: Instant) -> bool {
        if self.router.route != Route::Overview {
            self.go(Route::Overview, None, now);
            true
        } else if self.router.scope.project.is_some() {
            self.leave_project(now);
            true
        } else {
            false
        }
    }

    // a click on breadcrumb segment `depth` climbs to it
    fn crumb_to(&mut self, depth: usize, now: Instant) {
        while self.crumbs().len() > depth + 1 {
            if !self.back(now) {
                break;
            }
        }
    }

    fn quit_request(&mut self, now: Instant) {
        if self.closing.is_some() {
            return;
        }
        // asked once: a second press with the card still up goes ahead
        let outputs = self
            .sess
            .own_snap()
            .filter(|_| !self.views.sync.quitting() && !(self.quit_asked && self.modals.open()))
            .and_then(crate::tui::quit_warning);
        if self.launch_session {
            if self.views.sync.quitting() {
                self.cmds.push(Cmd::Force);
            } else if let Some(body) = outputs {
                self.quit_asked = true;
                self.modals.push(Modal::Confirm {
                    title: "Quit".into(),
                    body,
                    yes: Box::new(Effect::Ui(UiCmd::Quit)),
                });
            } else {
                self.views.sync.set_quitting();
                self.cmds.push(Cmd::Ui(UiCmd::Quit));
                self.begin_closing(now);
            }
            return;
        }
        if self.sess.own().is_some() {
            if self.views.sync.quitting() {
                self.cmds.push(Cmd::Force);
                return;
            }
            let mut body = String::from(
                "a session is running from this console. quitting stops it and unmounts or stops serving first.",
            );
            if let Some(more) = outputs {
                body = format!("{body} {more}.");
            }
            self.modals.push(Modal::Confirm {
                title: "Quit".into(),
                body,
                yes: Box::new(Effect::Ui(UiCmd::Quit)),
            });
            return;
        }
        if self.runs.active() > 0 {
            let n = self.runs.active();
            self.modals.push(Modal::Confirm {
                title: "Quit".into(),
                body: format!(
                    "{n} {} still running. quitting stops {}.",
                    if n == 1 { "task is" } else { "tasks are" },
                    if n == 1 { "it" } else { "them" }
                ),
                yes: Box::new(Effect::Exit),
            });
            return;
        }
        self.begin_closing(now);
    }

    // ---- closing ----

    // the console starts to leave: live tasks are asked to stop, and the steps that belong to this exit are planned
    fn begin_closing(&mut self, now: Instant) {
        if self.closing.is_some() {
            return;
        }
        let plan = Plan {
            tasks: self.runs.stop_all(),
            session: self.sess.own_snap().map(|s| session_step(s.role)),
            maintenance: self.maintenance,
        };
        match Closing::new(now, self.settings.motion, plan) {
            Some(c) => {
                self.closing = Some(c);
                self.advance_closing(now);
            }
            None => self.cmds.push(Cmd::Exit),
        }
        self.dirty = true;
    }

    // moves the closing phase on after anything that could have finished a step or run out its time
    fn advance_closing(&mut self, now: Instant) {
        let Some(c) = self.closing.as_mut() else {
            return;
        };
        if c.has(Step::Tasks) && self.runs.active() == 0 {
            c.tasks_idle(now);
        }
        match c.advance(now) {
            Advance::Wait => {}
            Advance::Maintain => self.cmds.push(Cmd::Maintain),
            Advance::Exit => self.cmds.push(Cmd::Exit),
            Advance::Force => self.cmds.push(Cmd::Force),
        }
        self.dirty = true;
    }

    fn closing_report(&mut self, r: Report, now: Instant) {
        if let Some(c) = self.closing.as_mut() {
            c.finish(r.step, now, r.freed, r.count);
        }
        self.advance_closing(now);
    }

    // the session of this process is over; its step ends and the rest of the cleanup follows
    fn session_over(&mut self, ok: bool, now: Instant) {
        if let Some(c) = self.closing.as_mut() {
            if ok {
                c.finish(Step::Session, now, 0, 0);
            } else {
                c.fail(Step::Session, now, ENDED_BADLY);
            }
        }
        self.advance_closing(now);
    }

    // a session launch ended, by its own end or because it was asked to stop; the cleanup that follows is the same
    pub fn session_closed(&mut self, ok: bool, now: Instant) {
        self.begin_closing(now);
        self.session_over(ok, now);
    }

    // the session was asked to stop from outside, by a signal
    pub fn session_stopping(&mut self, now: Instant) {
        self.views.sync.set_quitting();
        self.begin_closing(now);
    }

    // only quit keys act while closing: the first press already started it, a second one stops waiting
    fn closing_key(&mut self, k: KeyEvent) {
        let Some(c) = self.closing.as_ref() else {
            return;
        };
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let quit = match k.code {
            KeyCode::Char('c' | 'C') => ctrl,
            KeyCode::Char('q' | 'Q') => !ctrl && !k.modifiers.contains(KeyModifiers::ALT),
            _ => false,
        };
        if !quit || k.kind == KeyEventKind::Repeat {
            return;
        }
        self.cmds.push(if c.session_pending() {
            Cmd::Force
        } else {
            Cmd::Exit
        });
    }

    // ---- input ----

    fn splash_visible(&self, now: Instant) -> bool {
        self.boot.as_ref().is_some_and(|b| {
            !b.skipped && now < b.start + SPLASH_MAX && !(b.ready && b.splash.intro_over(now))
        })
    }

    fn prompt_open(&self, now: Instant) -> bool {
        let ui = Ui {
            theme: self.theme,
            now,
            wall_ms: self.wall_ms,
            focused: self.focused,
            epoch: self.epoch,
            motion: self.settings.motion,
            settings: &self.settings,
            snap: self.sess.own_in(&self.router.scope),
            sess: &self.sess,
            scope: &self.router.scope,
            runs: &self.runs,
            area: self.content,
        };
        self.views.sync.prompt_open(&ui)
    }

    fn captures_text(&mut self, now: Instant) -> bool {
        let route = self.router.route;
        let (h, _, _) = self.with_view(route, now, |v, ui, _| v.hint(ui));
        h.captures_text
    }

    pub fn key(&mut self, k: KeyEvent, now: Instant) {
        if k.kind == KeyEventKind::Release {
            return;
        }
        if self.closing.is_some() {
            self.closing_key(k);
            return;
        }
        if self.splash_visible(now) {
            if let Some(b) = self.boot.as_mut() {
                b.skipped = true;
            }
            self.dirty = true;
            return;
        }
        let repeat = k.kind == KeyEventKind::Repeat;
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && matches!(k.code, KeyCode::Char('c' | 'C')) {
            if !repeat {
                self.quit_request(now);
            }
            return;
        }
        // help shows the redraw combo as a keycap: there it lights the cap instead of redrawing
        if ctrl
            && matches!(k.code, KeyCode::Char('l' | 'L'))
            && self.router.route == Route::Help
            && !self.modals.open()
            && self.send(Route::Help, Msg::Key(k), now)
        {
            return;
        }
        if ctrl && matches!(k.code, KeyCode::Char('l' | 'L')) {
            self.motion.cancel();
            self.fade = None;
            self.shown = Buffer::default();
            self.dirty = true;
            return;
        }
        if self.modals.open() {
            match self.modals.key(k) {
                ModalOut::Idle => {}
                ModalOut::Changed | ModalOut::Closed => self.dirty = true,
                ModalOut::Run(e) => {
                    self.generation += 1;
                    self.run_effects(self.router.route, self.generation, vec![e], now);
                }
            }
            self.dirty = true;
            return;
        }
        if self.prompt_open(now) {
            self.send(Route::Sync, Msg::Key(k), now);
            return;
        }
        let route = self.router.route;
        let capture = self.captures_text(now);
        if self.send(route, Msg::Key(k), now) || capture {
            return;
        }
        if repeat || ctrl || k.modifiers.contains(KeyModifiers::ALT) {
            return;
        }
        match k.code {
            // what the view did not close or clear itself climbs the breadcrumb
            KeyCode::Esc | KeyCode::Backspace => {
                self.back(now);
            }
            KeyCode::Char(c @ '1'..='8') => {
                if let Some(r) = Route::from_digit(c) {
                    self.go(r, None, now);
                }
            }
            KeyCode::Char(']') => self.go(route.step(1), None, now),
            KeyCode::Char('[') => self.go(route.step(-1), None, now),
            KeyCode::Char('?') => {
                self.views.help.expand(self.page().label());
                self.go(Route::Help, None, now);
            }
            KeyCode::Char('q' | 'Q') => self.quit_request(now),
            KeyCode::Char('r' | 'R') => {
                self.send(route, Msg::Shown, now);
            }
            _ => {}
        }
    }

    pub fn mouse(&mut self, m: MouseEvent, now: Instant) {
        if self.closing.is_some()
            || self.splash_visible(now)
            || self.modals.open()
            || self.prompt_open(now)
        {
            return;
        }
        let inside = |rc: &Rect| {
            m.column >= rc.x && m.column < rc.right() && m.row >= rc.y && m.row < rc.bottom()
        };
        let left = matches!(m.kind, MouseEventKind::Down(MouseButton::Left));
        if left && let Some((_, r)) = self.tab_hits.iter().find(|(rc, _)| inside(rc)).copied() {
            self.go(r, None, now);
            return;
        }
        if left && let Some((_, depth)) = self.crumb_hits.iter().find(|(rc, _)| inside(rc)).copied()
        {
            self.crumb_to(depth, now);
            return;
        }
        // views get the region under the pointer, never the focused one, so the wheel scrolls what it is over
        let id = self.hits.at(m.column, m.row);
        let route = self.router.route;
        let double = left
            && matches!(id, Some(HitId::Row { .. }))
            && self.last_click.is_some_and(|(h, at)| {
                Some(h) == id && now.saturating_duration_since(at) <= DOUBLE_CLICK
            });
        if left {
            self.last_click = if double { None } else { id.map(|h| (h, now)) };
        }
        self.send(route, Msg::Mouse(m, id), now);
        // a double click on an item opens it the way enter does
        if double && !self.modals.open() && self.router.route == route {
            self.send(
                route,
                Msg::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
                now,
            );
        }
    }

    pub fn paste(&mut self, s: String, now: Instant) {
        if self.closing.is_some() {
            return;
        }
        if self.modals.open() {
            self.dirty |= self.modals.paste(&s);
            return;
        }
        let route = self.router.route;
        self.send(route, Msg::Paste(s), now);
    }

    pub fn focus(&mut self, on: bool, now: Instant) {
        self.focused = on;
        if on {
            self.dirty = true;
        }
        let route = self.router.route;
        self.send(route, Msg::Focus(on), now);
        if on {
            self.views.sync.vs.touch(now);
        }
    }

    pub fn resize(&mut self) {
        self.dirty = true;
    }

    // a view deadline passed
    pub fn tick(&mut self, now: Instant) {
        self.toasts.expire(now);
        let route = self.router.route;
        self.send(route, Msg::Tick, now);
        self.advance_closing(now);
        self.dirty = true;
    }

    // ---- data ----

    pub fn data(&mut self, d: Data, now: Instant) {
        if let Some(b) = self.boot.as_mut()
            && matches!(
                d,
                Data::Git(..) | Data::Forge(..) | Data::Cloud(..) | Data::Run(_)
            )
        {
            b.ready = true;
        }
        let run = matches!(d, Data::Run(_) | Data::RunTick);
        match d {
            Data::Git(generation, resp) => {
                match &resp {
                    GitResp::Remote(Some(url)) => self.cmds.push(Cmd::SpawnForge(url.clone())),
                    GitResp::Status(st) => {
                        self.git_head = Some((
                            st.branch.clone().unwrap_or_else(|| "detached".into()),
                            st.dirty(),
                        ))
                    }
                    _ => {}
                }
                let to = self.owner_of(generation).unwrap_or(Route::Git);
                self.send(to, Msg::Data(Data::Git(generation, resp)), now);
            }
            Data::Forge(generation, resp) => {
                let to = self.owner_of(generation).unwrap_or(Route::Git);
                self.send(to, Msg::Data(Data::Forge(generation, resp)), now);
            }
            Data::Cloud(generation, resp) => self.cloud(generation, resp, now),
            Data::Run(ev) => {
                self.send(Route::Builds, Msg::Data(Data::Run(ev.clone())), now);
                self.send(Route::Overview, Msg::Data(Data::Run(ev)), now);
            }
            Data::RunTick => {
                self.send(Route::Builds, Msg::Data(Data::RunTick), now);
                self.send(Route::Overview, Msg::Data(Data::RunTick), now);
            }
            Data::Closing(r) => self.closing_report(r, now),
            other => {
                let r = self.router.route;
                self.send(r, Msg::Data(other), now);
            }
        }
        if run {
            self.advance_closing(now);
        }
    }

    fn cloud(&mut self, generation: u64, resp: CloudResp, now: Instant) {
        match &resp {
            CloudResp::NotSignedIn | CloudResp::LoggedOut => {
                self.logged_in = Some(false);
                self.views.sync.set_logged_in(false);
                // nothing more to ask proj cloud: the lan is all that can answer
                self.sess.presence.asked = true;
            }
            CloudResp::Overview(snap) => {
                self.logged_in = Some(true);
                self.views.sync.set_logged_in(true);
                self.sess.machine_id = Some(snap.who.machine_id.clone()).filter(|m| !m.is_empty());
            }
            CloudResp::LoggedIn(_) => {
                self.logged_in = Some(true);
                self.views.sync.set_logged_in(true);
            }
            CloudResp::Host(key, host) => {
                if self.sess.presence.key.as_deref() == Some(key.as_str()) {
                    self.sess.presence.cloud = host.clone();
                    self.sess.presence.cloud_err = None;
                    self.sess.presence.asked = true;
                    self.dirty = true;
                }
                return;
            }
            CloudResp::Failed { what: "host", err } if self.owner_of(generation).is_none() => {
                if self.sess.presence.key.is_some() {
                    self.sess.presence.cloud_err = Some(err.clone());
                    self.dirty = true;
                }
                return;
            }
            _ => {}
        }
        let broadcast = matches!(
            resp,
            CloudResp::NotSignedIn
                | CloudResp::LoggedOut
                | CloudResp::Overview(_)
                | CloudResp::LoggedIn(_)
                | CloudResp::LoginCode(_)
        );
        if broadcast {
            for r in [Route::Overview, Route::Account] {
                self.send(r, Msg::Data(Data::Cloud(generation, resp.clone())), now);
            }
            return;
        }
        let to = self.owner_of(generation).unwrap_or(Route::Account);
        self.send(to, Msg::Data(Data::Cloud(generation, resp)), now);
    }

    // a fresh snapshot of the session of this process
    pub fn snapshot(&mut self, fresh: UiSnapshot, now: Instant) {
        if let Some(old) = self.sess.own_snap()
            && !self.focused
            && prompt_appeared(old, &fresh)
        {
            self.urgent = true;
            self.cmds.push(Cmd::Bell);
        }
        if !self.sess.update(fresh) {
            return;
        }
        self.views.sync.vs.touch(now);
        self.send(Route::Sync, Msg::Data(Data::Snap), now);
        self.send(Route::Overview, Msg::Data(Data::Snap), now);
        self.dirty = true;
    }

    // the activity feed moved
    pub fn feed_changed(&mut self, slot: &FeedSlot, now: Instant) {
        if self.page() == Page::Overview {
            let rows = slot.window(None, ACTIVITY_ROWS);
            self.views.overview.set_feed(rows);
        }
        self.send(Route::Overview, Msg::Data(Data::Feed), now);
        self.send(Route::Sync, Msg::Data(Data::Feed), now);
        self.dirty = true;
    }

    // a session could not start; a reason with fix lines (the doctor's mounting checks) gets a card, a short one a toast
    pub fn start_failed(&mut self, why: String, now: Instant) {
        let first = why.lines().next().unwrap_or_default().to_owned();
        self.sess.failed(first, crate::tui::now_ms());
        self.fail_card("Could not start the session", why, now);
    }

    fn fail_card(&mut self, title: &str, why: String, now: Instant) {
        if why.contains('\n') {
            self.modals.push(Modal::Card {
                title: title.into(),
                lines: why.lines().map(str::to_owned).collect(),
            });
        } else {
            self.toasts.push(Toast::Err(why), now);
        }
        self.dirty = true;
    }

    // the session belongs to the project its request named, else the scope it started in
    pub fn session_started(&mut self, fresh: UiSnapshot, now: Instant) {
        self.sess
            .started(fresh, Owner::of(self.router.scope.project.as_ref()), now);
        if let Some(c) = self.closing.as_mut()
            && let Some(s) = self.sess.own_snap()
            && c.watch_session(session_step(s.role), now)
        {
            self.cmds.push(Cmd::Ui(UiCmd::Quit));
        }
        self.send(Route::Sync, Msg::Data(Data::Snap), now);
        if self.sess.own_in(&self.router.scope).is_some() {
            self.go(Route::Sync, None, now);
        } else if let Some(o) = self.sess.own() {
            let label = crate::tui::view::clean(&o.label(), 40);
            self.toasts.push(
                Toast::Ok(format!("{label} is syncing in the background")),
                now,
            );
        }
        self.dirty = true;
    }

    // asks the session of this process to stop: it unmounts or stops serving, then `session_ended` follows
    fn stop_session(&mut self, now: Instant) {
        if !self.sess.stop() {
            return;
        }
        self.views.sync.set_quitting();
        self.cmds.push(Cmd::Ui(UiCmd::Quit));
        self.toasts
            .push(Toast::Ok("stopping the session".into()), now);
    }

    // one session per console: a second start is refused with what to do instead
    fn refuse_second_session(&mut self, now: Instant) -> bool {
        let Some(what) = self
            .sess
            .own()
            .map(|o| o.label())
            .or_else(|| self.sess.starting().map(|s| s.what.clone()))
        else {
            return false;
        };
        let what = crate::tui::view::clean(&what, 40);
        self.toasts.push(
            Toast::Warn(format!(
                "{what} is already running here: stop it first (s on its Sync page)"
            )),
            now,
        );
        true
    }

    pub fn session_ended(&mut self, r: io::Result<()>, now: Instant) {
        let ok = r.is_ok();
        self.sess.end(
            r.as_ref().err().map(ToString::to_string),
            crate::tui::now_ms(),
        );
        let logged = self.logged_in == Some(true);
        self.views.sync = SyncView::new(self.settings.depth, now);
        self.views.sync.vs.theme = self.theme;
        self.views.sync.set_logged_in(logged);
        match r {
            Ok(()) => self.toasts.push(Toast::Ok("session ended".into()), now),
            Err(e) => self.fail_card("Session ended", format!("session ended: {e}"), now),
        }
        self.session_over(ok, now);
        self.dirty = true;
    }

    // a read of the session another process runs in the scope's folder; a late answer for another folder is dropped
    pub fn attached(&mut self, snap: Option<UiSnapshot>, now: Instant) {
        if self.sess.attach(snap, &self.router.scope) {
            self.views.sync.vs.touch(now);
            self.dirty = true;
        }
    }

    // the scope changed: nothing read or detected for the old project stays on screen
    fn rescope(&mut self) {
        self.sess.rescope(&self.router.scope);
        self.presence_at = None;
        if self
            .router
            .scope
            .project
            .as_ref()
            .is_some_and(|p| p.id.is_none())
            || self.logged_in == Some(false)
        {
            self.sess.presence.asked = true;
        }
    }

    // ---- who else hosts the project ----

    // the project whose hosts are worth knowing right now: Sync or Overview of a project with nothing of ours syncing it
    pub fn wants_presence(&self) -> Option<String> {
        let shown = self.focused && matches!(self.router.route, Route::Sync | Route::Overview);
        let p = self.router.scope.project.as_ref().filter(|_| shown)?;
        if self.sess.own_in(&self.router.scope).is_some() {
            return None;
        }
        Some(p.name.clone())
    }

    // asks proj cloud who hosts the project when the last answer is older than the poll; true when it asked
    pub fn ask_presence(&mut self, now: Instant) -> bool {
        if self.wants_presence().is_none() || self.logged_in == Some(false) {
            return false;
        }
        let Some(id) = self
            .router
            .scope
            .project
            .as_ref()
            .and_then(|p| p.id.clone())
        else {
            return false;
        };
        if self
            .presence_at
            .is_some_and(|t| now.saturating_duration_since(t) < PRESENCE_POLL)
        {
            return false;
        }
        self.presence_at = Some(now);
        self.generation += 1;
        self.cmds
            .push(Cmd::Cloud(self.generation, CloudReq::Host(id)));
        true
    }

    pub fn presence_due(&self, now: Instant) -> Option<Instant> {
        self.wants_presence()?;
        self.router.scope.project.as_ref()?.id.as_ref()?;
        if self.logged_in == Some(false) {
            return None;
        }
        Some(self.presence_at.map_or(now, |t| t + PRESENCE_POLL))
    }

    pub fn set_trusted_hosts(&mut self, hosts: Vec<([u8; 8], String)>) {
        if self.trusted_hosts != hosts {
            self.trusted_hosts = hosts;
            for i in 0..self.sess.presence.lan.len() {
                let paired = self.paired_name(&self.sess.presence.lan[i].fpr);
                let h = &mut self.sess.presence.lan[i];
                h.trusted = paired.is_some();
                if let Some(name) = paired {
                    h.machine = name;
                }
            }
            self.dirty = true;
        }
    }

    // the advert's own `m` text is never used: a lan peer can replay a paired fingerprint with any name
    fn paired_name(&self, fpr: &[u8; 8]) -> Option<String> {
        self.trusted_hosts
            .iter()
            .find(|(f, _)| f == fpr)
            .map(|(_, name)| {
                if name.is_empty() {
                    session::short_fpr(fpr)
                } else {
                    name.clone()
                }
            })
    }

    // a lan host came or went; only hosts of the project in scope are kept
    pub fn lan_event(&mut self, ev: crate::net::discover::Found, now_ms: u64) {
        let Some(want) = self.wants_presence() else {
            return;
        };
        let changed = match ev {
            crate::net::discover::Found::Added(ad) if ad.project.as_str() == want => {
                let paired = self.paired_name(&ad.fpr);
                let trusted = paired.is_some();
                let machine = paired
                    .or_else(|| ad.machine.clone())
                    .unwrap_or_else(|| ad.label.as_str().to_owned());
                let Some(addr) = ad.addrs.first().copied() else {
                    return;
                };
                let p = &mut self.sess.presence;
                p.lan_added(LanHost {
                    fullname: ad.fullname,
                    machine,
                    addr,
                    since_ms: now_ms,
                    fpr: ad.fpr,
                    trusted,
                })
            }
            crate::net::discover::Found::Removed { fullname } => {
                self.sess.presence.lan_removed(&fullname)
            }
            crate::net::discover::Found::Added(_) => false,
        };
        self.dirty |= changed;
    }

    pub fn set_lan_watch(&mut self, on: bool) {
        if self.sess.presence.lan_on != on {
            self.sess.presence.lan_on = on;
            if !on {
                self.sess.presence.lan.clear();
            }
            self.dirty = true;
        }
    }

    pub fn local_index(&mut self, ix: LocalIndex) {
        self.dirty |= self.views.account.set_local(ix);
    }

    pub fn settings_changed(&mut self, s: Settings, now: Instant) {
        self.settings = s;
        self.theme = s.theme();
        self.views.sync.vs.theme = self.theme;
        self.motion.cancel();
        self.send(Route::Help, Msg::Shown, now);
        self.dirty = true;
    }

    // ---- scheduling ----

    pub fn wants_feed_poll(&self) -> bool {
        self.focused
            && self.sess.own_in(&self.router.scope).is_some()
            && matches!(self.router.route, Route::Sync | Route::Overview)
    }

    // a session of another process is read for the scope's folder while Sync or Overview shows it
    pub fn wants_attach_poll(&self) -> bool {
        self.focused
            && self.sess.own_in(&self.router.scope).is_none()
            && matches!(self.router.route, Route::Sync | Route::Overview)
            && self.router.scope.root().is_some()
    }

    pub fn wants_mouse(&mut self, now: Instant) -> bool {
        if self.closing.is_some()
            || self.modals.open()
            || self.splash_visible(now)
            || self.prompt_open(now)
        {
            return false;
        }
        let route = self.router.route;
        self.with_view(route, now, |v, ui, _| v.hint(ui)).0.mouse
    }

    pub fn cursor(&self) -> Option<(u16, u16)> {
        self.cursor
    }

    pub fn needs_frame(&self, now: Instant) -> bool {
        self.dirty || self.deadline(now).is_some_and(|d| d <= now)
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    // the next instant anything on screen changes by itself; None means sleep until an event
    pub fn deadline(&self, now: Instant) -> Option<Instant> {
        let closing = self
            .closing
            .as_ref()
            .and_then(|c| c.deadline(now, self.focused));
        let on_screen = self.closing.as_ref().is_some_and(|c| c.screen_on(now));
        if !self.focused || on_screen {
            return closing;
        }
        let mut v: Vec<Instant> = Vec::new();
        v.extend(closing);
        v.extend(self.motion.deadline(now, true));
        v.extend(self.toasts.deadline(now));
        if self.tabs.moving(now) {
            v.push(now + anim::FRAME);
        }
        if self
            .fade
            .as_ref()
            .is_some_and(|(t0, _)| now < *t0 + anim::TRANSITION)
        {
            v.push(now + anim::FRAME);
        }
        if let Some(b) = &self.boot {
            if self.splash_visible(now) {
                v.extend(b.splash.deadline(now, true));
                v.push(b.start + SPLASH_MAX);
                if b.ready {
                    v.push(b.start + intro(self.settings.motion));
                }
            } else if b.shown {
                v.push(now);
            }
        }
        let ui = Ui {
            theme: self.theme,
            now,
            wall_ms: self.wall_ms,
            focused: self.focused,
            epoch: self.epoch,
            motion: self.settings.motion,
            settings: &self.settings,
            snap: self.sess.own_in(&self.router.scope),
            sess: &self.sess,
            scope: &self.router.scope,
            runs: &self.runs,
            area: self.content,
        };
        v.extend(self.views.get_ref(self.page()).deadline(&ui));
        if self.sess.own().is_some() && self.router.route != Route::Sync {
            v.extend(self.views.sync.deadline(&ui));
        }
        // a countdown to the next retry ticks once a second
        if let Some(at) = self.sess.own_snap().and_then(|s| s.retry_at_ms) {
            let left = at.saturating_sub(crate::tui::now_ms());
            if left > 0 {
                v.push(now + Duration::from_millis(left % 1000 + 1));
            }
        }
        v.into_iter().min()
    }

    // ---- drawing ----

    fn finish_boot(&mut self, now: Instant) {
        if self.boot.is_none() || self.splash_visible(now) {
            return;
        }
        if let Some(b) = self.boot.take()
            && b.shown
            && self.settings.animated()
        {
            self.fade = Some((now, self.shown.clone()));
        }
        self.dirty = true;
    }

    pub fn draw(&mut self, f: &mut Frame, now: Instant, slot: Option<&FeedSlot>) {
        let area = f.area();
        self.wall_ms = crate::tui::now_ms();
        self.toasts.expire(now);
        if area != self.size {
            self.motion.cancel();
            self.fade = None;
            self.size = area;
        }
        self.finish_boot(now);
        if self.splash_visible(now) {
            if let Some(b) = self.boot.as_mut() {
                b.shown = true;
                b.splash.draw(f.buffer_mut(), area, &self.theme, now);
            }
            self.cursor = None;
            self.after_draw(f, now);
            return;
        }
        if self.draw_closing(f, now) {
            return;
        }
        let crumbs = self.crumbs();
        let Self {
            views,
            tabs,
            toasts,
            modals,
            motion,
            router,
            settings,
            sess,
            runs,
            theme,
            focused,
            epoch,
            wall_ms,
            content,
            hits,
            last_parts,
            tab_hits,
            crumb_hits,
            git_head,
            fade,
            overlay,
            shown,
            cursor,
            ..
        } = self;
        let route = router.route;
        let page = Page::of(route, &router.scope);
        let snap = sess.own_in(&router.scope);
        let Some(fr) = chrome::split(area) else {
            let ui = Ui {
                theme: *theme,
                now,
                wall_ms: *wall_ms,
                focused: *focused,
                epoch: *epoch,
                motion: settings.motion,
                settings,
                snap,
                sess,
                scope: &router.scope,
                runs,
                area: Rect::default(),
            };
            views.sync.observe(&ui);
            if views.sync.prompt_open(&ui) || (route == Route::Sync && views.sync.has_session(&ui))
            {
                views.sync.draw_tiny(f.buffer_mut(), area, &ui);
            } else {
                let scope = router.scope.name().unwrap_or("Home").to_owned();
                chrome::draw_floor(f.buffer_mut(), area, &scope, theme);
            }
            *cursor = None;
            *hits = HitMap::default();
            tab_hits.clear();
            crumb_hits.clear();
            self.after_draw(f, now);
            return;
        };
        *content = fr.content;
        let ui = Ui {
            theme: *theme,
            now,
            wall_ms: *wall_ms,
            focused: *focused,
            epoch: *epoch,
            motion: settings.motion,
            settings,
            snap,
            sess,
            scope: &router.scope,
            runs,
            area: fr.content,
        };
        views.sync.observe(&ui);
        if let (Some(slot), Some(s)) = (slot, snap) {
            views.sync.sync_feed(slot, s, fr.content);
        }
        views.get(page).prepare(fr.content, &ui);
        crumb_hits.clear();
        let mut status = if fr.header.is_some() {
            views.get_ref(page).status(&ui, views.sync.uptime(now))
        } else {
            HeaderStatus::default()
        };
        // the session of this process shows in the header on every page that does not already describe it
        let at_home = page == Page::Home;
        let described =
            snap.is_some() && !at_home && matches!(route, Route::Sync | Route::Overview);
        let named = at_home || sess.background(&router.scope).is_some() || !status.top.is_empty();
        if let Some(seg) = sess
            .own()
            .filter(|_| !described && named)
            .map(|o| common::session_seg(o, ui.wall_ms))
        {
            status.top.insert(0, seg);
        }
        if let Some(h) = fr.header {
            let badge = views.sync.badge(&ui);
            let rates = badge.is_some().then(|| views.sync.rates());
            *crumb_hits = chrome::draw_header(
                f.buffer_mut(),
                h,
                fr.mark,
                &HeaderData {
                    crumbs,
                    git: git_head.clone(),
                    badge,
                    rates,
                    status: status.clone(),
                },
                theme,
            );
        }
        *tab_hits = tabs.draw(
            f.buffer_mut(),
            fr.tabs,
            fr.rule,
            route,
            &Page::tab_labels(&router.scope),
            now,
            settings.motion,
            theme,
        );
        let tabs_end = tab_hits
            .iter()
            .map(|(r, _)| r.right())
            .max()
            .unwrap_or(fr.tabs.x);
        if fr.mark.is_some() {
            chrome::draw_status_sub(f.buffer_mut(), fr.tabs, tabs_end, &status, theme);
        } else if let Some(name) = router.scope.name() {
            // the compact bar has no breadcrumb row: the project stays visible, and clicking it climbs to its overview
            let name = crate::tui::view::clean(name, 60);
            if let Some(r) = chrome::draw_scope(f.buffer_mut(), fr.tabs, tabs_end, &name, theme) {
                crumb_hits.push((r, 1));
            }
        }
        let map = views.get(page).draw(f, fr.content, &ui);
        if motion.trans.is_some() {
            let mut cur = compose::extract(f.buffer_mut(), fr.content);
            if motion.apply_parts(&mut cur, &map.parts, now) {
                compose::paste(f.buffer_mut(), &cur);
            }
        }
        last_parts.clone_from(&map.parts);
        let prompt = views.sync.prompt_open(&ui);
        let hint = if prompt {
            views.sync.hint(&ui)
        } else {
            views.get(page).hint(&ui)
        };
        // the view's most relevant keys first, then help pinned last
        let mut keys: Vec<(&str, &str)> = hint
            .keys
            .iter()
            .copied()
            .take(chrome::FOOTER_KEYS - 1)
            .collect();
        let pin = !hint.captures_text && !prompt;
        if pin {
            keys.push(HELP_KEY);
        }
        chrome::draw_footer(f.buffer_mut(), fr.footer, &keys, pin, toasts, now, theme);
        if prompt {
            views.sync.draw_prompts(f, area, &ui);
        }
        let modal_cursor = modals.draw(f, area, theme);
        *cursor = if modals.open() {
            modal_cursor
        } else if prompt {
            None
        } else {
            map.cursor
        };
        *hits = map;
        let id = (modals.id(), views.sync.prompt_scene(&ui));
        if id != *overlay {
            if settings.animated() && *focused && shown.area == area {
                *fade = Some((now, shown.clone()));
            }
            *overlay = id;
        }
        self.after_draw(f, now);
    }

    // the closing screen replaces the console once a step shows; false while the console is still the thing to draw
    fn draw_closing(&mut self, f: &mut Frame, now: Instant) -> bool {
        let area = f.area();
        let Some(c) = self.closing.as_mut().filter(|c| c.screen_on(now)) else {
            return false;
        };
        if c.mark_drawn() && self.settings.animated() && self.shown.area == area {
            self.fade = Some((now, self.shown.clone()));
        }
        let lines = c.lines(now);
        let summary = c.summary();
        let screen = closing_screen::Screen {
            title: c.title(),
            lines: &lines,
            summary: &summary,
            fade: c.fade(now),
            motion: self.settings.motion,
            started: c.start(),
            seed: self.art_seed,
        };
        closing_screen::draw(f, area, &screen, &self.theme, now);
        self.cursor = None;
        self.hits = HitMap::default();
        self.tab_hits.clear();
        self.crumb_hits.clear();
        self.after_draw(f, now);
        true
    }

    // the dissolve for cards, the cursor, and the copy the next transition starts from
    fn after_draw(&mut self, f: &mut Frame, now: Instant) {
        let area = f.area();
        let mut expired = false;
        if let Some((t0, from)) = &self.fade {
            let p = anim::progress(*t0, now, anim::TRANSITION);
            if p < 1.0 && from.area == area && self.focused {
                dither::blend_into(from, f.buffer_mut(), anim::smooth(p));
            } else {
                expired = true;
            }
        }
        if expired {
            self.fade = None;
        }
        if let Some((x, y)) = self.cursor {
            f.set_cursor_position((x, y));
        }
        let buf = f.buffer_mut();
        if self.shown.area == buf.area {
            for (d, s) in self.shown.content.iter_mut().zip(&buf.content) {
                d.clone_from(s);
            }
        } else {
            self.shown = buf.clone();
        }
        self.last_frame = Some(now);
        self.redraws += 1;
        self.dirty = false;
        self.urgent = false;
    }
}

// the closing step that stands for stopping a session of this role
fn session_step(role: Role) -> &'static str {
    match role {
        Role::Host => "stop serving",
        Role::Guest | Role::Peer => "unmount",
    }
}

// the project a cloud or relay start is for: the one in scope when the request names it, else what the request names
fn owner_of_cloud(r: &attach::CloudStart, scope: &Scope) -> Owner {
    let here = scope.project.as_ref();
    match r {
        attach::CloudStart::Host { root, name } => {
            let o = if scope.root() == Some(root.as_path()) {
                Owner::of(here)
            } else {
                Owner::default()
            };
            o.with_key(name).with_root(root)
        }
        attach::CloudStart::Join { project, mount } => {
            let named = here
                .is_some_and(|p| p.id.as_deref() == Some(project.as_str()) || p.name == *project);
            let o = if named {
                Owner::of(here)
            } else {
                Owner::default()
            }
            .with_key(project);
            match mount {
                Some(m) => o.with_root(m),
                None => o,
            }
        }
    }
}

// ---- the terminal and the threads ----

fn base64(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        out.push(A[(n >> 18) as usize & 63] as char);
        out.push(A[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 {
            A[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if c.len() > 2 {
            A[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn open_url(url: &str) {
    let _ = crate::sys::opener::open_url(url);
}

// the editor named by $VISUAL, then $EDITOR, split into program and arguments
fn editor_command() -> Option<(String, Vec<String>)> {
    let raw = ["VISUAL", "EDITOR"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()))?;
    split_editor(&raw)
}

fn split_editor(raw: &str) -> Option<(String, Vec<String>)> {
    let mut parts = raw.split_whitespace().map(str::to_owned);
    let prog = parts.next()?;
    Some((prog, parts.collect()))
}

fn apply_config(key: &str, value: &str) -> Result<(), String> {
    let (mut s, path) = central::load_default()?;
    s.set(key, value)?;
    s.save(&path)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

enum Bus<'a> {
    Borrowed(&'a UiBus),
    Owned(Arc<UiBus>),
}

impl Bus<'_> {
    fn get(&self) -> &UiBus {
        match self {
            Bus::Borrowed(b) => b,
            Bus::Owned(a) => a,
        }
    }
}

struct Link<'a> {
    bus: Bus<'a>,
    wake: Receiver<()>,
    cmds: Sender<UiCmd>,
    done: Receiver<io::Result<()>>,
    // the control socket and session thread of a console-started session
    _keep: Option<Box<dyn Any + Send>>,
    // the console answers the session's prompts while it shows it
    _front: crate::tui::FrontGuard,
    seen_ver: u64,
    seen_feed: u64,
}

impl<'a> Link<'a> {
    fn new(
        bus: Bus<'a>,
        wake: Receiver<()>,
        cmds: Sender<UiCmd>,
        done: Receiver<io::Result<()>>,
        keep: Option<Box<dyn Any + Send>>,
    ) -> Self {
        let b = bus.get();
        let (seen_ver, seen_feed) = (
            b.ver.load(std::sync::atomic::Ordering::Acquire),
            b.feed().version(),
        );
        let front = b.front();
        Self {
            bus,
            wake,
            cmds,
            done,
            _keep: keep,
            _front: front,
            seen_ver,
            seen_feed,
        }
    }
}

enum Stop {
    Exit,
    Force,
}

struct Io<'a> {
    dirs: Option<Dirs>,
    data_tx: Sender<Data>,
    git: Option<git::Worker>,
    forge: Option<ForgeWorker>,
    cloud: Option<CloudWorker>,
    attach: Option<AttachWorker>,
    diff: crate::tui::DiffWorker,
    reader: Reader,
    link: Option<Link<'a>>,
    start_fn: Option<StartFn>,
    // a cloud or relay session on its way up
    starting: Option<Receiver<Result<Started, String>>>,
    // None inside when the browse could not start, so it is not retried for the same project
    lan: Option<(String, Option<crate::net::discover::Browser>)>,
    mouse: bool,
    cursor_on: bool,
}

impl<'a> Io<'a> {
    // the fingerprints of the host keys in the trust store, read fresh so a pairing made meanwhile counts
    fn trusted_hosts(&self) -> Vec<([u8; 8], String)> {
        let Some(d) = self.dirs.as_ref() else {
            return Vec::new();
        };
        let Ok(t) = crate::crypto::trust::Trust::load(d.trust_dir()) else {
            return Vec::new();
        };
        t.entries()
            .iter()
            .filter(|e| e.role == crate::proto::hs::Role::Host)
            .map(|e| (e.key.fpr(), e.name.as_str().to_owned()))
            .collect()
    }

    fn dirs(&self) -> Option<Dirs> {
        self.dirs.clone()
    }

    fn fail(&self, generation: u64, what: &'static str, why: String) {
        let _ = self.data_tx.try_send(Data::Cloud(
            generation,
            CloudResp::Failed { what, err: why },
        ));
    }

    fn exec(
        &mut self,
        app: &mut App,
        term: &mut DefaultTerminal,
        cmd: Cmd,
        now: Instant,
    ) -> io::Result<Option<Stop>> {
        match cmd {
            Cmd::Git(generation, req) => {
                let Some(root) = app.scope().root().map(Path::to_path_buf) else {
                    let _ = self
                        .data_tx
                        .try_send(Data::Git(generation, GitResp::NotRepo));
                    return Ok(None);
                };
                if self.git.is_none() {
                    self.git = git::Worker::spawn(root, self.data_tx.clone()).ok();
                }
                match &self.git {
                    Some(w) => w.send(generation, req),
                    None => {
                        let _ = self
                            .data_tx
                            .try_send(Data::Git(generation, GitResp::NotRepo));
                    }
                }
            }
            Cmd::Forge(generation, req) => match &self.forge {
                Some(w) => w.send(generation, req),
                None => {
                    let _ = self.data_tx.try_send(Data::Forge(
                        generation,
                        ForgeResp::NoForge("the repository has no remote yet".into()),
                    ));
                }
            },
            Cmd::SpawnForge(url) => {
                // gh must run inside the repository, so the worker gets the project root when there is one
                self.forge = match app.scope().root().map(Path::to_path_buf) {
                    Some(root) => ForgeWorker::spawn_at(url, root, self.data_tx.clone()).ok(),
                    None => ForgeWorker::spawn(url, self.data_tx.clone()).ok(),
                };
            }
            Cmd::ResetWorkers => {
                self.git = None;
                self.forge = None;
            }
            Cmd::Cloud(generation, req) => {
                if self.cloud.is_none() {
                    self.cloud = self
                        .dirs()
                        .and_then(|d| CloudWorker::spawn(d, self.data_tx.clone()).ok());
                }
                let what = cloud::req_name(&req);
                match &self.cloud {
                    Some(w) => {
                        if !w.send(generation, req) {
                            self.fail(generation, what, "too many requests are waiting".into());
                        }
                    }
                    None => self.fail(generation, what, "the cloud worker could not start".into()),
                }
            }
            Cmd::Run(req) => {
                app.runs().handle(req);
            }
            Cmd::Ui(c) => {
                if let Some(l) = &self.link {
                    let _ = l.cmds.send_timeout(c, CMD_TIMEOUT);
                }
            }
            Cmd::OpenDiff(entry) => {
                if let Some(l) = &self.link {
                    let req = app.sync_vs().feed.req;
                    self.diff.start(req, *entry, l.bus.get().feed());
                }
            }
            Cmd::Start(req) => {
                if self.link.is_some() || self.starting.is_some() {
                    app.toast(Toast::Warn("a session is already running here".into()), now);
                } else if let Some(f) = &self.start_fn {
                    match f(req) {
                        Ok(s) => self.adopt(app, s, now),
                        Err(e) => app.start_failed(e, now),
                    }
                } else {
                    app.toast(
                        Toast::Warn("starting a session from here is not available".into()),
                        now,
                    );
                }
            }
            Cmd::StartCloud(req) => {
                if self.link.is_some() || self.starting.is_some() {
                    app.start_failed("a session is already running here".into(), now);
                } else {
                    match self.dirs().map(|d| attach::spawn_start(d, req)) {
                        Some(Ok(rx)) => self.starting = Some(rx),
                        Some(Err(e)) => {
                            app.start_failed(format!("cannot start the session: {e}"), now)
                        }
                        None => {
                            app.start_failed("the proj directories could not be found".into(), now)
                        }
                    }
                }
            }
            Cmd::OpenUrl(u) => open_url(&u),
            Cmd::Clipboard(t) => {
                let mut out = io::stdout();
                let _ = write!(out, "\x1b]52;c;{}\x07", base64(t.as_bytes()));
                let _ = out.flush();
            }
            Cmd::Edit(path) => self.edit(app, term, &path, now)?,
            Cmd::SetConfig(key, value) => match apply_config(&key, &value) {
                Ok(()) => {
                    app.settings_changed(Settings::load(), now);
                    app.toast(Toast::Ok(format!("{key} = {value}")), now);
                }
                Err(e) => app.toast(Toast::Err(e), now),
            },
            Cmd::Remember(r) => {
                if let Some(d) = self.dirs() {
                    let _ = attach::remember(&d, r);
                }
            }
            Cmd::AttachIndex => {
                if let Some(w) = self.attach_worker() {
                    w.ask(AttachReq::Index);
                }
            }
            Cmd::Bell => bell(),
            Cmd::Maintain => closing::spawn_maintenance(self.dirs(), self.data_tx.clone()),
            Cmd::Exit => return Ok(Some(Stop::Exit)),
            Cmd::Force => return Ok(Some(Stop::Force)),
        }
        Ok(None)
    }

    // opens or closes the lan browse so it runs exactly while the app wants hosts of a project
    fn watch_lan(&mut self, app: &mut App) {
        let want = app.wants_presence();
        if self.lan.as_ref().map(|(p, _)| p) == want.as_ref() {
            return;
        }
        self.lan = want.map(|p| (p, crate::net::discover::browse(false).ok()));
        app.set_lan_watch(self.lan.as_ref().is_some_and(|(_, b)| b.is_some()));
    }

    // takes over a session started from the console: its bus, commands and end
    fn adopt(&mut self, app: &mut App, s: Started, now: Instant) {
        let Started {
            bus,
            wake,
            cmds,
            done,
            keep,
        } = s;
        bus.feed().enable();
        let snap = bus.read();
        self.link = Some(Link::new(Bus::Owned(bus), wake, cmds, done, Some(keep)));
        app.sync_vs().feed.on = true;
        app.session_started(snap, now);
    }

    fn attach_worker(&mut self) -> Option<&AttachWorker> {
        if self.attach.is_none() {
            self.attach = self.dirs().and_then(|d| AttachWorker::spawn(d).ok());
        }
        self.attach.as_ref()
    }

    // hands the terminal to $VISUAL or $EDITOR and takes it back
    fn edit(
        &mut self,
        app: &mut App,
        term: &mut DefaultTerminal,
        path: &Path,
        now: Instant,
    ) -> io::Result<()> {
        let Some((prog, args)) = editor_command() else {
            app.toast(
                Toast::Warn("set $VISUAL or $EDITOR to edit files".into()),
                now,
            );
            return Ok(());
        };
        if !self.reader.pause() {
            app.toast(
                Toast::Err("the terminal could not be handed over".into()),
                now,
            );
            return Ok(());
        }
        crate::tui::focus_off();
        crate::tui::paste_off();
        crate::tui::mouse_off();
        self.mouse = false;
        ratatui::restore();
        let status = Command::new(&prog).args(&args).arg(path).status();
        *term = ratatui::try_init()?;
        focus_on()?;
        paste_on()?;
        self.reader.resume();
        term.clear()?;
        match status {
            Ok(s) if s.success() => {
                app.settings_changed(Settings::load(), now);
            }
            Ok(s) => app.toast(Toast::Warn(format!("{prog} exited with {s}")), now),
            Err(e) => app.toast(Toast::Err(format!("cannot run {prog}: {e}")), now),
        }
        Ok(())
    }
}

fn frame(
    term: &mut DefaultTerminal,
    app: &mut App,
    slot: Option<&FeedSlot>,
    now: Instant,
) -> io::Result<()> {
    queue!(term.backend_mut(), BeginSynchronizedUpdate)?;
    let r = term
        .draw(|f| app.draw(f, now, slot))
        .map(|_| ())
        .map_err(|e| io::Error::other(e.to_string()));
    queue!(term.backend_mut(), EndSynchronizedUpdate)?;
    Write::flush(term.backend_mut())?;
    r
}

// outer error: the terminal failed; inner: the session's own result
pub fn run(l: Launch<'_, '_>) -> io::Result<io::Result<()>> {
    if std::env::var_os("TERM").is_some_and(|t| t == "dumb") {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "TERM=dumb has no cursor control",
        ));
    }
    let dirs = Dirs::discover().ok();
    let settings = Settings::load();
    let (root, start, session, start_fn, signals, link, mut ends) = match l {
        Launch::Console {
            root,
            start,
            start_fn,
            signals,
        } => (root, start, false, start_fn, signals, None, None),
        Launch::Session {
            bus,
            wake,
            cmds,
            ends,
            root,
        } => {
            let snap = bus.read();
            let root = root
                .or_else(|| snap.root.clone())
                .or_else(|| snap.mount.clone());
            let signals = ends.signals.clone();
            let link = Link::new(
                Bus::Borrowed(bus),
                wake.clone(),
                cmds.clone(),
                ends.done.clone(),
                None,
            );
            (
                root,
                Route::Sync,
                true,
                None,
                signals,
                Some(link),
                Some(ends),
            )
        }
    };
    let update_hint = if session || !settings.updates_check {
        None
    } else {
        dirs.as_ref().and_then(update::daily_hint)
    };
    let maintenance = dirs.is_some();
    let _restore = Restore;
    let mut term = ratatui::try_init()?;
    focus_on()?;
    paste_on()?;
    let reader = Reader::spawn()?;
    let (data_tx, data_rx) = bounded::<Data>(DATA_QUEUE);
    let (run_ev_tx, run_ev_rx) = bounded::<RunEvent>(DATA_QUEUE);
    let (run_wake_tx, run_wake_rx) = bounded::<()>(1);
    let run_dirs = dirs
        .clone()
        .unwrap_or_else(|| Dirs::under(&std::env::temp_dir().join("proj-console")));
    let runs = RunManager::new(run_dirs, run_ev_tx, run_wake_tx);
    let now = Instant::now();
    let cfg = AppCfg {
        settings,
        root,
        start,
        session,
        splash: true,
        update_hint,
        maintenance,
    };
    let mut app = App::new(cfg, runs, now);
    let mut io = Io {
        dirs,
        data_tx,
        git: None,
        forge: None,
        cloud: None,
        attach: None,
        diff: crate::tui::DiffWorker::new(),
        reader,
        link,
        start_fn,
        starting: None,
        lan: None,
        mouse: false,
        cursor_on: false,
    };
    if let Some(l) = &io.link {
        l.bus.get().feed().enable();
        let snap = l.bus.get().read();
        app.session_started(snap, now);
    }
    app.begin(now);
    let mut input_open = true;
    let mut sig_open = true;
    // what a session launch ended with, returned once the closing phase is over
    let mut session_res: Option<io::Result<()>> = None;
    let mut feed_at = Instant::now() + FEED_POLL;
    let mut attach_at = Instant::now() + ATTACH_POLL;
    loop {
        // run what the last event asked for before anything is drawn
        loop {
            let cmds = app.take_cmds();
            if cmds.is_empty() {
                break;
            }
            for c in cmds {
                match io.exec(&mut app, &mut term, c, Instant::now())? {
                    Some(Stop::Exit) => return Ok(session_res.take().unwrap_or(Ok(()))),
                    Some(Stop::Force) => return Ok(Err(forced())),
                    None => {}
                }
            }
        }
        io.watch_lan(&mut app);
        if app.ask_presence(Instant::now()) {
            continue;
        }
        let now = Instant::now();
        let gap = frame_gap(app.focused(), app.urgent());
        let ready = app
            .last_frame()
            .is_none_or(|t| now.saturating_duration_since(t) >= gap);
        if app.needs_frame(now) && ready {
            let slot = io.link.as_ref().map(|l| l.bus.get().feed());
            frame(&mut term, &mut app, slot, now)?;
            mouse_follow(&mut io.mouse, app.wants_mouse(now));
            let want = app.cursor().is_some();
            if want != io.cursor_on {
                io.cursor_on = want;
                let style = if want {
                    SetCursorStyle::BlinkingBar
                } else {
                    SetCursorStyle::DefaultUserShape
                };
                let _ = execute!(io::stdout(), style);
            }
            continue;
        }
        let target = if app.is_dirty() {
            Some(now)
        } else {
            app.deadline(now)
        };
        let gap = frame_gap(app.focused(), app.urgent());
        let timer = match target {
            Some(d) => at(app.last_frame().map_or(d, |t| d.max(t + gap))),
            None => never(),
        };
        let feed_poll = if app.wants_feed_poll() {
            at(feed_at)
        } else {
            feed_at = now + FEED_POLL;
            never()
        };
        let attach_poll = if app.wants_attach_poll() {
            at(attach_at)
        } else {
            attach_at = now + ATTACH_POLL;
            never()
        };
        let presence_poll = app.presence_due(now).map_or_else(never, at);
        let lan_rx = io
            .lan
            .as_ref()
            .and_then(|(_, b)| b.as_ref())
            .map_or_else(never, |b| b.events().clone());
        let wake = io.link.as_ref().map_or_else(never, |l| l.wake.clone());
        let done = io.link.as_ref().map_or_else(never, |l| l.done.clone());
        let input = if input_open {
            io.reader.rx.clone()
        } else {
            never()
        };
        let sigs = if sig_open { signals.clone() } else { never() };
        let diff_rx = io.diff.rx.clone();
        let attach_rx = io.attach.as_ref().map_or_else(never, |a| a.rx.clone());
        let start_rx = io.starting.as_ref().map_or_else(never, Clone::clone);
        let data = data_rx.clone();
        let run_ev = run_ev_rx.clone();
        let run_wake = run_wake_rx.clone();
        select! {
            recv(wake) -> _ => {
                if let Some(l) = io.link.as_mut() {
                    let b = l.bus.get();
                    let v = b.ver.load(std::sync::atomic::Ordering::Acquire);
                    if v != l.seen_ver {
                        l.seen_ver = v;
                        let fresh = b.read();
                        app.snapshot(fresh, Instant::now());
                    }
                    let fv = b.feed().version();
                    if fv != l.seen_feed {
                        l.seen_feed = fv;
                        app.feed_changed(b.feed(), Instant::now());
                    }
                }
            },
            recv(feed_poll) -> _ => {
                feed_at = Instant::now() + FEED_POLL;
                if let Some(l) = io.link.as_mut() {
                    let fv = l.bus.get().feed().version();
                    if fv != l.seen_feed {
                        l.seen_feed = fv;
                        app.feed_changed(l.bus.get().feed(), Instant::now());
                    }
                }
            },
            recv(attach_poll) -> _ => {
                attach_at = Instant::now() + ATTACH_POLL;
                if let Some(root) = app.scope().root().map(Path::to_path_buf)
                    && let Some(a) = io.attach_worker()
                {
                    a.ask(AttachReq::Session(root));
                }
            },
            recv(presence_poll) -> _ => {
                app.ask_presence(Instant::now());
            },
            recv(lan_rx) -> ev => {
                if let Ok(ev) = ev {
                    app.set_trusted_hosts(io.trusted_hosts());
                    app.lan_event(ev, crate::tui::now_ms());
                }
            },
            recv(attach_rx) -> r => {
                if let Ok(resp) = r {
                    let n = Instant::now();
                    match resp {
                        AttachResp::Session(s) => app.attached(s.map(|b| *b), n),
                        AttachResp::Index(ix) => app.local_index(*ix),
                    }
                }
            },
            recv(start_rx) -> r => {
                io.starting = None;
                let n = Instant::now();
                match r {
                    Ok(Ok(s)) => io.adopt(&mut app, s, n),
                    Ok(Err(e)) => app.start_failed(e, n),
                    Err(_) => app.start_failed("the session could not start".into(), n),
                }
            },
            recv(data) -> d => {
                if let Ok(d) = d {
                    app.data(d, Instant::now());
                }
            },
            recv(run_ev) -> e => {
                if let Ok(e) = e {
                    app.data(Data::Run(e), Instant::now());
                }
            },
            recv(run_wake) -> _ => app.data(Data::RunTick, Instant::now()),
            recv(diff_rx) -> r => {
                if let Ok((req, view)) = r
                    && let Some(l) = io.link.as_ref()
                {
                    let slot = l.bus.get().feed();
                    if io.diff.finish(app.sync_vs(), slot, req, view) {
                        app.resize();
                    }
                }
            },
            recv(input) -> ev => match ev {
                Ok(Event::FocusLost) => app.focus(false, Instant::now()),
                Ok(Event::FocusGained) => app.focus(true, Instant::now()),
                Ok(Event::Key(k)) => app.key(k, Instant::now()),
                Ok(Event::Mouse(m)) => app.mouse(m, Instant::now()),
                Ok(Event::Paste(s)) => app.paste(s, Instant::now()),
                Ok(Event::Resize(..)) => app.resize(),
                Err(_) => input_open = false,
            },
            recv(done) -> r => {
                let res = r.unwrap_or(Ok(()));
                io.link = None;
                if session {
                    let ok = res.is_ok();
                    session_res = Some(res);
                    app.session_closed(ok, Instant::now());
                } else {
                    app.session_ended(res, Instant::now());
                }
            },
            recv(sigs) -> s => match s {
                Ok(sig) => {
                    let n = Instant::now();
                    if session && let (Some(e), Some(l)) = (ends.as_mut(), io.link.as_ref()) {
                        if on_signal(sig, e, &l.cmds) {
                            return Ok(Err(forced()));
                        }
                        app.session_stopping(n);
                    } else {
                        app.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL), n);
                    }
                }
                Err(_) => sig_open = false,
            },
            recv(timer) -> _ => app.tick(Instant::now())
        }
    }
}

#[cfg(test)]
mod tests;
