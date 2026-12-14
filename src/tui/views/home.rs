use super::{
    View,
    boot::{LoadCard, StepState},
    common::{LoginKey, LoginPane, online, short_path},
    dashboard::{self, Dashboard, Tile},
};
use crate::cloud::api::ProjectMode;
use crate::{
    config::Dirs,
    links,
    tui::{
        app::{
            attach::{self, CloudStart, LocalIndex, Recent},
            chrome::{HeaderStatus, Seg, Tone},
            cloud::{CloudReq, CloudResp},
            folder::expand,
            input::{Out, TextInput},
            msg::{Data, Effect, Fx, Hint, HitId, HitMap, Modal, Msg, Toast, Ui},
            nav::ListNav,
            route::ProjectRef,
        },
        ds::{self, LogoSize, Panel, logo, logo_size},
        theme::Theme,
        view::{clean, fmt_bytes},
        widgets::{
            Col, Fill, KvRow, TableView, Txt, bar, card, ellipsize, put, put_fit, str_width, table,
        },
    },
};
use ratatui::{
    Frame,
    buffer::Buffer,
    crossterm::event::{
        KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
    },
    layout::Rect,
    style::Style,
};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const STALE_S: u64 = 60;
// the `2 shows it, s there stops it` keys after the session line, and the least of its sentence kept beside them
const SESSION_KEYS_W: usize = 31;
const SESSION_TEXT_MIN: usize = 12;
const MODES: [(&str, &str); 3] = [
    ("cloud", "stored on proj cloud, synced to every machine"),
    (
        "relay",
        "stays on your machine, proj cloud only connects the machines",
    ),
    ("local", "this machine and your network only, no account"),
];

pub fn keymap() -> &'static [(&'static str, &'static str, &'static str)] {
    &[
        (
            "Home",
            "enter",
            "open the selected project, activity or machine, or accept the selected invite",
        ),
        (
            "Home",
            "n",
            "new project: pick a folder, name it, choose cloud, relay or local",
        ),
        (
            "Home",
            "tab / arrows",
            "move between projects, activity, machines and invites",
        ),
        (
            "Home",
            "/",
            "filter the projects by name; enter keeps the filter, esc clears it",
        ),
        ("Home", "a", "accept the selected invite"),
        ("Home", "f", "link this folder to the selected project"),
        (
            "Home",
            "c / M",
            "projects: host the selected relay project from its folder here, or mount it from proj cloud",
        ),
        ("Home", "w", "open the web dashboard"),
        (
            "Home",
            "e / D",
            "rename or revoke the machine whose card is open",
        ),
        ("Home", "l", "sign in to proj cloud (signed out)"),
        ("Home", "r", "refresh"),
    ]
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Step {
    Folder,
    Name,
    Mode,
    Push,
    Review,
    Working,
}

struct NewProject {
    step: Step,
    folder: TextInput,
    name: TextInput,
    mode: usize,
    push: bool,
    // relay projects: start hosting the folder through proj cloud as soon as the project exists
    host_now: bool,
    error: Option<String>,
    // entries done, total, bytes while an upload runs
    progress: Option<(u64, u64, u64)>,
    started: Instant,
    signed_in: bool,
}

impl NewProject {
    fn new(cwd: &Path, signed_in: bool, now: Instant) -> Self {
        Self {
            step: Step::Folder,
            folder: TextInput::single().with_text(&cwd.to_string_lossy()),
            name: TextInput::single(),
            mode: if signed_in { 0 } else { 2 },
            push: false,
            host_now: true,
            error: None,
            progress: None,
            started: now,
            signed_in,
        }
    }

    fn steps(&self) -> Vec<Step> {
        let mut v = vec![Step::Folder, Step::Name, Step::Mode];
        if self.mode < 2 {
            v.push(Step::Push);
        }
        v.push(Step::Review);
        v
    }

    fn index(&self) -> usize {
        self.steps()
            .iter()
            .position(|s| *s == self.step)
            .map_or(0, |i| i + 1)
    }

    fn text_step(&self) -> bool {
        matches!(self.step, Step::Folder | Step::Name)
    }

    fn path(&self) -> PathBuf {
        expand(self.folder.text())
    }

    fn check_folder(&self) -> Result<PathBuf, String> {
        let p = self.path();
        if self.folder.text().trim().is_empty() {
            return Err("type a folder".into());
        }
        match fs::metadata(&p) {
            Ok(m) if m.is_dir() => Ok(p),
            Ok(_) => Err("that is a file, pick a folder".into()),
            Err(_) => Err("no such folder".into()),
        }
    }

    fn check_name(&self) -> Result<String, String> {
        let n = self.name.text().trim().to_owned();
        if n.is_empty() {
            Err("a project needs a name".into())
        } else if n.chars().count() > 64 || n.contains('/') {
            Err("use at most 64 characters and no slash".into())
        } else {
            Ok(n)
        }
    }

    fn next(&mut self) {
        self.error = None;
        match self.step {
            Step::Folder => match self.check_folder() {
                Ok(p) => {
                    if self.name.is_empty() {
                        self.name
                            .set_text(&crate::tui::app::cloud::default_name(&p));
                    }
                    self.step = Step::Name;
                }
                Err(e) => self.error = Some(e),
            },
            Step::Name => match self.check_name() {
                Ok(_) => self.step = Step::Mode,
                Err(e) => self.error = Some(e),
            },
            Step::Mode => {
                self.step = if self.mode < 2 {
                    Step::Push
                } else {
                    Step::Review
                }
            }
            Step::Push => self.step = Step::Review,
            Step::Review | Step::Working => {}
        }
    }

    fn back(&mut self) -> bool {
        self.error = None;
        let prev = match self.step {
            Step::Folder => return false,
            Step::Name => Step::Folder,
            Step::Mode => Step::Name,
            Step::Push => Step::Mode,
            Step::Review => {
                if self.mode < 2 {
                    Step::Push
                } else {
                    Step::Mode
                }
            }
            Step::Working => return true,
        };
        self.step = prev;
        true
    }
}

pub struct HomeView {
    signed_in: Option<bool>,
    fetched: Option<u64>,
    loading: Option<Instant>,
    started: Instant,
    dash: Dashboard,
    links: Vec<(String, PathBuf)>,
    recent: Vec<Recent>,
    recent_nav: ListNav,
    flow: Option<NewProject>,
    login: LoginPane,
    cwd: PathBuf,
    errors: Vec<String>,
}

impl HomeView {
    pub fn new(now: Instant) -> Self {
        Self {
            signed_in: None,
            fetched: None,
            loading: None,
            started: now,
            dash: Dashboard::new(now),
            links: Vec::new(),
            recent: Vec::new(),
            recent_nav: ListNav::new(now),
            flow: None,
            login: LoginPane::default(),
            cwd: std::env::current_dir().unwrap_or_default(),
            errors: Vec::new(),
        }
    }

    pub fn signed_in(&self) -> bool {
        self.signed_in == Some(true)
    }

    fn load_local(&mut self) {
        if let Ok(dirs) = Dirs::discover() {
            self.links = links::list(&dirs)
                .unwrap_or_default()
                .into_iter()
                .map(|l| (l.project_id, l.path))
                .collect();
            self.recent = attach::load_recent(&dirs);
        }
        self.index_local();
    }

    // the dashboard's local folders: links first, then recently opened projects
    fn index_local(&mut self) {
        let mut ix = LocalIndex::default();
        for (id, p) in &self.links {
            ix.by_id.insert(id.clone(), p.clone());
        }
        for r in &self.recent {
            if let Some(id) = &r.id {
                ix.by_id.entry(id.clone()).or_insert_with(|| r.path.clone());
            }
        }
        ix.live = std::mem::take(&mut self.dash.local.live);
        self.dash.local = ix;
    }

    fn fetch(&mut self, ui: &Ui, fx: &mut Fx) {
        self.loading.get_or_insert(ui.now);
        fx.push(Effect::Cloud(CloudReq::Overview));
        Dashboard::fetch(fx);
    }

    fn stale(&self, ui: &Ui) -> bool {
        self.fetched
            .is_none_or(|t| (ui.wall_ms / 1000).saturating_sub(t) > STALE_S)
    }

    fn open_selected(&self, fx: &mut Fx) -> bool {
        let Some(r) = self.recent.get(self.recent_nav.sel) else {
            return false;
        };
        fx.push(Effect::OpenProject(ProjectRef {
            id: r.id.clone(),
            name: r.name.clone(),
            root: Some(r.path.clone()),
            mode: None,
        }));
        true
    }

    fn step_nav(&mut self, d: isize, ui: &Ui) {
        let (len, h) = (
            self.recent.len(),
            usize::from(ui.area.height.saturating_sub(4)).max(1),
        );
        self.recent_nav.step(d, len, h, ui.now, ui.motion);
        let keys: Vec<String> = self
            .recent
            .iter()
            .map(|r| r.path.to_string_lossy().into_owned())
            .collect();
        self.recent_nav.remember(&keys);
    }

    fn dash_out(&mut self, out: dashboard::Out, ui: &Ui, fx: &mut Fx) -> bool {
        match out {
            dashboard::Out::Ignored => false,
            dashboard::Out::Handled => true,
            dashboard::Out::NewProject => {
                self.start_flow(ui);
                true
            }
            dashboard::Out::Detail(t) => self.open_web(t, fx),
        }
    }

    // the account and usage sections open their pages on the web
    fn open_web(&self, tile: Tile, fx: &mut Fx) -> bool {
        let Some(s) = self.dash.snapshot() else {
            return false;
        };
        let page = if tile == Tile::Usage {
            "cache"
        } else {
            "settings"
        };
        fx.push(Effect::OpenUrl(format!(
            "{}/dashboard/{page}",
            s.who.url.trim_end_matches('/')
        )));
        true
    }

    fn start_flow(&mut self, ui: &Ui) {
        self.flow = Some(NewProject::new(&self.cwd, self.signed_in(), ui.now));
    }

    fn finish_flow(&mut self, fx: &mut Fx) {
        let Some(f) = self.flow.as_mut() else { return };
        let (Ok(root), Ok(name)) = (f.check_folder(), f.check_name()) else {
            f.error = Some("the folder or name is no longer valid".into());
            return;
        };
        match f.mode {
            2 => {
                fx.push(Effect::OpenProject(ProjectRef {
                    id: None,
                    name,
                    root: Some(root),
                    mode: None,
                }));
                self.flow = None;
            }
            mode => {
                f.step = Step::Working;
                f.started = Instant::now();
                f.progress = None;
                if mode == 0 && f.push {
                    fx.push(Effect::Cloud(CloudReq::PushProject { name, root }));
                } else {
                    let m = if mode == 0 {
                        ProjectMode::Cloud
                    } else {
                        ProjectMode::Relay
                    };
                    fx.push(Effect::Cloud(CloudReq::CreateProject {
                        name,
                        mode: m,
                        link: Some(root),
                    }));
                }
            }
        }
    }

    fn flow_key(&mut self, k: KeyEvent, fx: &mut Fx) -> bool {
        let Some(f) = self.flow.as_mut() else {
            return false;
        };
        if k.kind == KeyEventKind::Release {
            return false;
        }
        let repeat = k.kind == KeyEventKind::Repeat;
        match f.step {
            Step::Folder | Step::Name => {
                let input = if f.step == Step::Folder {
                    &mut f.folder
                } else {
                    &mut f.name
                };
                match input.key(k) {
                    Out::Submit => f.next(),
                    Out::Cancel => {
                        if !f.back() {
                            self.flow = None;
                        }
                    }
                    Out::Changed => f.error = None,
                    Out::Idle => return false,
                }
                true
            }
            Step::Mode => {
                match k.code {
                    KeyCode::Up | KeyCode::Char('k') => {
                        f.mode = if f.signed_in { (f.mode + 2) % 3 } else { 2 }
                    }
                    KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                        f.mode = if f.signed_in { (f.mode + 1) % 3 } else { 2 }
                    }
                    KeyCode::Enter if !repeat => f.next(),
                    KeyCode::Esc if !repeat => {
                        f.back();
                    }
                    _ => return false,
                }
                true
            }
            Step::Push => {
                match k.code {
                    KeyCode::Char(' ') | KeyCode::Left | KeyCode::Right | KeyCode::Char('x') => {
                        if f.mode == 0 {
                            f.push = !f.push;
                        } else {
                            f.host_now = !f.host_now;
                        }
                    }
                    KeyCode::Enter if !repeat => f.next(),
                    KeyCode::Esc if !repeat => {
                        f.back();
                    }
                    _ => return false,
                }
                true
            }
            Step::Review => match k.code {
                KeyCode::Enter if !repeat => {
                    self.finish_flow(fx);
                    true
                }
                KeyCode::Esc if !repeat => {
                    f.back();
                    true
                }
                _ => false,
            },
            Step::Working => {
                if matches!(k.code, KeyCode::Esc) && !repeat {
                    // the request keeps running; its answer is ignored once the flow is gone
                    self.flow = None;
                    return true;
                }
                false
            }
        }
    }

    fn on_cloud(&mut self, r: &CloudResp, ui: &Ui, fx: &mut Fx) -> bool {
        if self.login.apply(r) || self.dash.on_cloud(r, ui, fx) {
            return true;
        }
        match r {
            CloudResp::NotSignedIn => {
                self.signed_in = Some(false);
                self.loading = None;
                true
            }
            CloudResp::Overview(s) => {
                self.signed_in = Some(true);
                self.loading = None;
                self.fetched = Some(ui.wall_ms / 1000);
                self.errors = s.errors.clone();
                self.dash.set_snapshot(s, ui);
                true
            }
            CloudResp::Done { what } => {
                fx.toast(Toast::Ok(format!("{what} done")));
                self.fetch(ui, fx);
                true
            }
            CloudResp::LoggedIn(_) => {
                self.login.stop();
                self.signed_in = None;
                self.fetch(ui, fx);
                fx.toast(Toast::Ok("signed in".into()));
                true
            }
            CloudResp::LoggedOut => {
                self.signed_in = Some(false);
                true
            }
            CloudResp::Pushing { done, total, bytes } => {
                if let Some(f) = self.flow.as_mut() {
                    f.progress = Some((*done, *total, *bytes));
                }
                self.flow.is_some()
            }
            CloudResp::Created(p) | CloudResp::Pushed { project: p, .. } => {
                let Some(f) = self.flow.take() else {
                    return false;
                };
                let root = f.path();
                self.links.push((p.id.clone(), root.clone()));
                self.index_local();
                fx.push(Effect::OpenProject(ProjectRef {
                    id: Some(p.id.clone()),
                    name: p.name.clone(),
                    root: Some(root.clone()),
                    mode: Some(p.mode.clone()),
                }));
                if f.mode == 1 && f.host_now && p.mode == "relay" {
                    fx.push(Effect::StartCloud(CloudStart::Host {
                        root,
                        name: p.name.clone(),
                    }));
                }
                if let CloudResp::Pushed {
                    files,
                    bytes,
                    refused,
                    hook_samples,
                    ..
                } = r
                {
                    let pushed = format!("pushed {files} files ({})", fmt_bytes(*bytes));
                    let hooks = (*hook_samples > 0).then(|| {
                        format!(
                            "{hook_samples} git hook samples were left out: git never runs them"
                        )
                    });
                    if refused.is_empty() {
                        fx.toast(Toast::Ok(match &hooks {
                            Some(h) => format!("{pushed}; {h}"),
                            None => pushed,
                        }));
                    } else {
                        let n = refused.len();
                        let what = if n == 1 { "path was" } else { "paths were" };
                        fx.toast(Toast::Warn(format!("{pushed}, {n} refused")));
                        let mut lines = vec![format!(
                            "{pushed}, but {n} {what} refused by the project and not uploaded. the rest of the push stands."
                        )];
                        lines.extend(hooks);
                        fx.push(Effect::Modal(Modal::List {
                            title: format!("{n} refused"),
                            lines,
                            items: refused.clone(),
                        }));
                    }
                }
                true
            }
            CloudResp::Failed { what, err }
                if self.flow.as_ref().is_some_and(|f| f.step == Step::Working)
                    && matches!(*what, "create project" | "push project") =>
            {
                if let Some(f) = self.flow.as_mut() {
                    f.step = Step::Review;
                    f.error = Some(err.clone());
                }
                true
            }
            CloudResp::Failed { what, err } if *what != "sign in" => {
                self.loading = None;
                fx.toast(Toast::Err(format!("{what}: {err}")));
                true
            }
            _ => false,
        }
    }

    // ---- drawing ----

    // the first error of the last refresh takes the bottom row, so the panels above it still tile what is left
    fn draw_signed_in(&mut self, f: &mut Frame, area: Rect, ui: &Ui, map: &mut HitMap) {
        let note = self
            .errors
            .first()
            .cloned()
            .filter(|_| !self.dash.detail_open() && area.height > 4);
        let body = Rect::new(
            area.x,
            area.y,
            area.width,
            area.height - u16::from(note.is_some()),
        );
        self.dash.draw(f, body, ui, map);
        if let Some(e) = note {
            let t = &ui.theme;
            let y = area.bottom() - 1;
            let x = area.x + ds::INSET;
            put(
                f.buffer_mut(),
                x,
                y,
                &ellipsize(&e, usize::from(area.right().saturating_sub(x))),
                area.right(),
                t.warn,
            );
        }
    }

    // signed out: the large logo, one line of what proj is, the two ways in, then recent local projects
    fn draw_welcome(&mut self, f: &mut Frame, area: Rect, ui: &Ui, map: &mut HitMap) {
        let t = &ui.theme;
        let buf = f.buffer_mut();
        let centre = |buf: &mut Buffer, y: u16, s: &str, st: Style| {
            let s = ellipsize(s, usize::from(area.width));
            put(
                buf,
                area.x + area.width.saturating_sub(str_width(&s) as u16) / 2,
                y,
                &s,
                area.right(),
                st,
            );
        };
        let (lw, lh) = logo_size(LogoSize::Large, t.ascii);
        let big = area.height >= 22 && area.width >= lw + 4;
        let mut y = area.y + 1;
        if big {
            logo(
                buf,
                area.x + (area.width - lw) / 2,
                y,
                area.right(),
                LogoSize::Large,
                t,
            );
            map.part(Rect::new(area.x, y, area.width, lh));
            y += lh + 1;
        } else {
            centre(buf, y, "Welcome to proj", t.bold);
            y += 1;
        }
        centre(
            buf,
            y,
            "sync a project between your machines, on your network or through proj cloud",
            t.dim,
        );
        centre(
            buf,
            y + 2,
            "l  sign in to proj cloud        n  new local project",
            t.key,
        );
        centre(buf, y + 3, "or run  proj login  in a shell", t.faint);
        if let Some(e) = &self.login.error {
            centre(buf, y + 4, e, t.err);
        }
        let top = y + 6;
        if area.bottom() < top + 4 {
            return;
        }
        let panel = Rect::new(area.x, top, area.width, area.bottom() - top);
        map.part(panel);
        map.push(panel, HitId::Scroll(0));
        let mut frame = Panel::new("Recent projects").focused(true);
        if !self.recent.is_empty() {
            frame = frame.count(self.recent.len());
        }
        let inner = frame.draw(f.buffer_mut(), panel, t);
        if self.recent.is_empty() {
            ds::empty(
                f.buffer_mut(),
                inner,
                "No recent projects",
                "n creates one, or open a folder with proj host",
                t,
            );
            return;
        }
        let cols = [Col::flex("NAME", 10), Col::fixed("FOLDER", 40, 1)];
        let rows: Vec<Vec<Txt>> = self
            .recent
            .iter()
            .map(|r| {
                vec![
                    Txt::new(clean(&r.name, 48), t.text),
                    Txt::new(short_path(&r.path, 40), t.dim),
                ]
            })
            .collect();
        let shown = table(
            f.buffer_mut(),
            inner,
            &cols,
            &rows,
            TableView {
                top: self.recent_nav.top,
                bar_row: Some(self.recent_nav.bar(ui.now)),
                focused: true,
            },
            t,
        );
        for i in 0..shown {
            map.push(
                Rect::new(inner.x, inner.y + 1 + i as u16, inner.width, 1),
                HitId::Row {
                    list: 0,
                    index: self.recent_nav.top + i,
                },
            );
        }
    }

    fn draw_flow(&mut self, f: &mut Frame, area: Rect, ui: &Ui, map: &mut HitMap) {
        let t = &ui.theme;
        let Some(fl) = self.flow.as_mut() else { return };
        let total = fl.steps().len();
        let title = format!("New project · step {} of {}", fl.index().min(total), total);
        let w = area.width.saturating_sub(4).clamp(36, 64);
        let inner = card(f, area, w, 12.min(area.height), &title, t);
        let buf = f.buffer_mut();
        let r = inner.right();
        let label = |buf: &mut Buffer, s: &str| {
            put_fit(buf, inner.x, inner.y, s, r, t.dim);
        };
        match fl.step {
            Step::Folder | Step::Name => {
                label(
                    buf,
                    if fl.step == Step::Folder {
                        "Folder to share"
                    } else {
                        "Project name"
                    },
                );
                put(buf, inner.x, inner.y + 1, "›", r, t.accent);
                let field = Rect::new(inner.x + 2, inner.y + 1, inner.width.saturating_sub(2), 1);
                let (input, hint) = if fl.step == Step::Folder {
                    (&mut fl.folder, "path of an existing folder")
                } else {
                    (&mut fl.name, "what guests and machines will call it")
                };
                map.cursor = input.draw(buf, field, t, true, hint);
            }
            Step::Mode => {
                label(buf, "How should it sync");
                for (i, (name, why)) in MODES.iter().enumerate() {
                    let y = inner.y + 1 + i as u16;
                    let on = fl.mode == i;
                    let usable = fl.signed_in || i == 2;
                    let st = if !usable {
                        t.faint
                    } else if on {
                        t.accent
                    } else {
                        t.text
                    };
                    let x = put(buf, inner.x, y, if on { "● " } else { "○ " }, r, st);
                    let x = put(buf, x, y, &format!("{name:<6}"), r, st);
                    put(
                        buf,
                        x + 1,
                        y,
                        &ellipsize(why, usize::from(r.saturating_sub(x + 1))),
                        r,
                        t.dim,
                    );
                }
                if !fl.signed_in {
                    put_fit(
                        buf,
                        inner.x,
                        inner.y + 5,
                        "sign in (l on the home screen) to use cloud or relay",
                        r,
                        t.faint,
                    );
                }
            }
            Step::Push if fl.mode == 1 => {
                label(buf, "Host the folder now");
                let on = if fl.host_now { "[x]" } else { "[ ]" };
                put_fit(
                    buf,
                    inner.x,
                    inner.y + 1,
                    &format!("{on} serve this folder through proj cloud once the project exists"),
                    r,
                    t.text,
                );
                put_fit(
                    buf,
                    inner.x,
                    inner.y + 2,
                    "the same as  proj host --cloud  in that folder",
                    r,
                    t.faint,
                );
            }
            Step::Push => {
                label(buf, "Upload the folder now");
                let on = if fl.push { "[x]" } else { "[ ]" };
                put_fit(
                    buf,
                    inner.x,
                    inner.y + 1,
                    &format!("{on} push the current files to the new cloud project"),
                    r,
                    t.text,
                );
                put_fit(
                    buf,
                    inner.x,
                    inner.y + 2,
                    "you can also push later with  proj cloud push",
                    r,
                    t.faint,
                );
            }
            Step::Review => {
                label(buf, "Ready to create");
                let name = fl.name.text().trim();
                let then = match fl.mode {
                    0 if fl.push => "upload the folder",
                    1 if fl.host_now => "host it through proj cloud",
                    _ => "nothing else",
                };
                let rows = [
                    ("name", name.to_owned()),
                    ("folder", short_path(&fl.path(), 40)),
                    ("mode", MODES[fl.mode].0.to_owned()),
                    ("then", then.to_owned()),
                ];
                for (i, (k, v)) in rows.iter().enumerate() {
                    crate::tui::widgets::kv(
                        buf,
                        inner.x,
                        inner.y + 1 + i as u16,
                        r,
                        KvRow {
                            label: k,
                            label_w: 7,
                            value: v,
                            style: t.text,
                        },
                        t,
                    );
                }
            }
            Step::Working => {
                label(
                    buf,
                    if fl.mode == 0 && fl.push {
                        "Uploading"
                    } else {
                        "Creating"
                    },
                );
                let track = Rect::new(inner.x, inner.y + 2, inner.width, 1);
                match fl.progress {
                    Some((done, tot, bytes)) if tot > 0 => {
                        bar(buf, track, done as f64 / tot as f64, t, &Fill::Gradient);
                        put_fit(
                            buf,
                            inner.x,
                            inner.y + 3,
                            &format!("{done} of {tot} entries · {}", fmt_bytes(bytes)),
                            r,
                            t.dim,
                        );
                    }
                    _ => {
                        let phase =
                            ui.now.saturating_duration_since(fl.started).as_secs_f32() / 1.8;
                        crate::tui::widgets::sweep(buf, track, phase, t);
                    }
                }
            }
        }
        if let Some(e) = &fl.error {
            put(
                buf,
                inner.x,
                inner.bottom().saturating_sub(2),
                &ellipsize(e, usize::from(inner.width)),
                r,
                t.err,
            );
        }
        let keys = match fl.step {
            Step::Working => "esc stop watching",
            Step::Review => "enter create   esc back",
            Step::Folder => "enter next   esc cancel",
            _ => "enter next   esc back",
        };
        put_fit(
            buf,
            inner.x,
            inner.bottom().saturating_sub(1),
            keys,
            r,
            t.dim,
        );
    }
}

impl HomeView {
    // the session of this console, wherever it belongs, as one line over the dashboard; returns the room left
    fn draw_session(f: &mut Frame, area: Rect, ui: &Ui) -> Rect {
        let Some(o) = ui.sess.own() else { return area };
        if area.height < 8 {
            return area;
        }
        let t = &ui.theme;
        let m = ds::MARGIN.min(area.width / 8);
        let (x0, right) = (area.x + m, area.right().saturating_sub(m));
        let st = o.state();
        let buf = f.buffer_mut();
        let x = put(buf, x0, area.y, ds::glyphs(t).on, right, st.tone().style(t));
        let role = match o.snap.role {
            crate::proto::hs::Role::Host => "hosting",
            crate::proto::hs::Role::Guest | crate::proto::hs::Role::Peer => "joined",
        };
        let via = crate::tui::app::session::link_of(&o.snap)
            .map(|l| format!(" on {}", l.word()))
            .unwrap_or_default();
        let text = format!(
            "{} {}: {role}{via}",
            clean(&o.label(), 40),
            st.detail(ui.wall_ms)
        );
        let room = usize::from(right.saturating_sub(x + 1));
        // the keys go when the sentence would be cut for them
        let keys =
            room >= SESSION_KEYS_W + SESSION_TEXT_MIN || str_width(&text) + SESSION_KEYS_W <= room;
        let text_room = if keys { room - SESSION_KEYS_W } else { room };
        let x = put_fit(buf, x + 1, area.y, &text, x + 1 + text_room as u16, t.text);
        if keys {
            let x = put(buf, x + 3, area.y, "2", right, t.key);
            put(
                buf,
                x + 1,
                area.y,
                "shows it, s there stops it",
                right,
                t.dim,
            );
        }
        Rect::new(area.x, area.y + 2, area.width, area.height - 2)
    }
}

impl View for HomeView {
    fn update(&mut self, msg: &Msg, ui: &Ui, fx: &mut Fx) -> bool {
        match msg {
            Msg::Shown => {
                self.load_local();
                if self.stale(ui) && self.login.code.is_none() {
                    self.fetch(ui, fx);
                }
                true
            }
            Msg::Focus(on) => {
                if *on && self.stale(ui) && self.signed_in.is_some() {
                    self.fetch(ui, fx);
                }
                *on
            }
            Msg::Data(Data::Cloud(_, r)) => self.on_cloud(r, ui, fx),
            Msg::Paste(s) => {
                let Some(f) = self.flow.as_mut() else {
                    return self.signed_in() && self.dash.paste(s, ui);
                };
                match f.step {
                    Step::Folder => f.folder.paste(s) == Out::Changed,
                    Step::Name => f.name.paste(s) == Out::Changed,
                    _ => false,
                }
            }
            Msg::Mouse(m, id) => {
                if self.flow.is_some() || self.login.active {
                    return false;
                }
                if self.signed_in() {
                    let out = self.dash.mouse(m, *id, ui, fx);
                    return self.dash_out(out, ui, fx);
                }
                let Some(HitId::Row { index, .. }) =
                    id.filter(|_| matches!(m.kind, MouseEventKind::Down(MouseButton::Left)))
                else {
                    return match m.kind {
                        MouseEventKind::ScrollDown => {
                            self.step_nav(1, ui);
                            true
                        }
                        MouseEventKind::ScrollUp => {
                            self.step_nav(-1, ui);
                            true
                        }
                        _ => false,
                    };
                };
                // selecting only: the shell turns a double click into enter, which opens
                let (len, h) = (
                    self.recent.len(),
                    usize::from(ui.area.height.saturating_sub(4)).max(1),
                );
                self.recent_nav.set(index, len, h, ui.now, ui.motion);
                true
            }
            Msg::Key(k) => {
                if k.kind == KeyEventKind::Release {
                    return false;
                }
                if self.login.active {
                    match self.login.key(*k) {
                        LoginKey::Open => {
                            if let Some(c) = &self.login.code {
                                fx.push(Effect::OpenUrl(c.open_url().to_owned()));
                            }
                        }
                        LoginKey::Cancel => self.login.stop(),
                        LoginKey::None => return false,
                    }
                    return true;
                }
                if self.flow.is_some() {
                    return self.flow_key(*k, fx);
                }
                let plain = !k
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
                let repeat = k.kind == KeyEventKind::Repeat;
                if self.signed_in() {
                    let out = self.dash.key(*k, ui, fx);
                    if out != dashboard::Out::Ignored {
                        return self.dash_out(out, ui, fx);
                    }
                    return match k.code {
                        _ if self.dash.detail_open() || repeat || !plain => false,
                        KeyCode::Char('r' | 'R') => {
                            self.fetch(ui, fx);
                            true
                        }
                        KeyCode::Char('N') => {
                            self.start_flow(ui);
                            true
                        }
                        _ => false,
                    };
                }
                match k.code {
                    KeyCode::Up | KeyCode::Char('k') => self.step_nav(-1, ui),
                    KeyCode::Down | KeyCode::Char('j') => self.step_nav(1, ui),
                    KeyCode::PageUp => self.step_nav(-8, ui),
                    KeyCode::PageDown => self.step_nav(8, ui),
                    KeyCode::Home => self.step_nav(isize::MIN / 2, ui),
                    KeyCode::End => self.step_nav(isize::MAX / 2, ui),
                    KeyCode::Enter if !repeat && plain && !self.signed_in() => {
                        return self.open_selected(fx);
                    }
                    KeyCode::Char('n' | 'N') if !repeat && plain => self.start_flow(ui),
                    KeyCode::Char('l' | 'L')
                        if !repeat && plain && self.signed_in == Some(false) =>
                    {
                        self.login.start(ui.now);
                        fx.push(Effect::Cloud(CloudReq::Login));
                    }
                    KeyCode::Char('r' | 'R') if !repeat && plain => self.fetch(ui, fx),
                    _ => return false,
                }
                true
            }
            _ => false,
        }
    }

    fn draw(&mut self, f: &mut Frame, area: Rect, ui: &Ui) -> HitMap {
        let mut map = HitMap::default();
        let t: &Theme = &ui.theme;
        if self.login.active {
            self.login.draw(f, area, t, ui.now);
            return map;
        }
        let area = Self::draw_session(f, area, ui);
        match self.signed_in {
            None => {
                let mut c =
                    LoadCard::new("Loading your account", self.loading.unwrap_or(self.started));
                c.steps = vec![("contacting proj cloud", StepState::Active)];
                c.done = u64::from(self.loading.is_some());
                c.unit = "request in flight";
                c.draw(f, area, t, ui.now);
            }
            Some(true) => self.draw_signed_in(f, area, ui, &mut map),
            Some(false) => self.draw_welcome(f, area, ui, &mut map),
        }
        self.draw_flow(f, area, ui, &mut map);
        map
    }

    fn deadline(&self, ui: &Ui) -> Option<Instant> {
        if !ui.focused {
            return None;
        }
        let now = ui.now;
        let mut next: Vec<Instant> = Vec::new();
        if self.recent_nav.moving(now) {
            next.push(now + crate::tui::anim::FRAME);
        }
        if self.signed_in() {
            next.extend(self.dash.deadline(ui));
        }
        if let Some(d) = self.login.deadline(now, true) {
            next.push(d);
        }
        if self.signed_in.is_none() {
            next.push(crate::tui::anim::next_spin(
                self.loading.unwrap_or(self.started),
                now,
                crate::tui::anim::SPIN,
            ));
        }
        if self.flow.as_ref().is_some_and(|f| f.step == Step::Working) {
            next.push(now + crate::tui::anim::FRAME);
        }
        next.into_iter().min()
    }

    fn hint(&self, _ui: &Ui) -> Hint {
        if self.login.active {
            return Hint {
                keys: vec![("o", "open page"), ("esc", "cancel")],
                mouse: false,
                captures_text: false,
                busy: true,
            };
        }
        if let Some(f) = &self.flow {
            let keys = match f.step {
                Step::Working => vec![("esc", "stop watching")],
                Step::Review => vec![("enter", "create"), ("esc", "back")],
                _ => vec![("enter", "next"), ("esc", "back")],
            };
            return Hint {
                keys,
                mouse: false,
                captures_text: f.text_step(),
                busy: f.step == Step::Working,
            };
        }
        let typing = self.signed_in() && self.dash.captures_text();
        let keys = match self.signed_in {
            Some(true) => {
                let mut k = self.dash.hint_keys();
                if !self.dash.detail_open() && !typing {
                    k.push(("r", "refresh"));
                }
                k
            }
            Some(false) => vec![
                ("enter", "open"),
                ("n", "new local project"),
                ("l", "sign in"),
            ],
            None => vec![],
        };
        Hint {
            keys,
            mouse: true,
            captures_text: typing,
            busy: self.loading.is_some(),
        }
    }

    fn status(&self, ui: &Ui, _up: Option<Duration>) -> HeaderStatus {
        let mut s = HeaderStatus::default();
        let Some(snap) = self.dash.snapshot().filter(|_| self.signed_in()) else {
            return s;
        };
        let n = snap.machines.len();
        if n > 0 {
            let clock = ui.wall_ms / 1000;
            let on = snap
                .machines
                .iter()
                .filter(|m| online(m.last_seen_at.as_deref(), clock))
                .count();
            let tone = if on == 0 {
                Tone::Err
            } else if on < n {
                Tone::Accent
            } else {
                Tone::Ok
            };
            s.top
                .push(Seg::kv("machines", tone, format!("{on} of {n} online")));
        }
        s.top.push(match self.dash.syncing() {
            0 => Seg::kv("syncing", Tone::Text, "nothing"),
            1 => Seg::kv("syncing", Tone::Ok, "1 project"),
            n => Seg::kv("syncing", Tone::Ok, format!("{n} projects")),
        });
        s.sub_key = Some("account");
        if !snap.who.email.is_empty() {
            s.sub.push(clean(&snap.who.email, 60));
        }
        if let Some(plan) = snap.me.as_ref().and_then(|m| m.plan.name.as_deref()) {
            s.sub.push(format!("{} plan", clean(plan, 20)));
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        cloud::api::{MachineInfo, Me, PlanInfo, ProjectSummary, Usage, UserInfo},
        settings::{Motion, Theme as ThemePref, UiPrefs},
        tui::{
            app::{cloud::Snapshot, msg::Modal, route::Scope, settings::Settings},
            theme::Depth,
        },
    };
    use ratatui::{Terminal, backend::TestBackend, crossterm::event::KeyEventState};
    use std::time::Duration;

    // past every entrance, so the screen shows what the data says
    const SETTLED: Duration = Duration::from_secs(5);

    struct Env {
        settings: Settings,
        scope: Scope,
        runs: crate::run::RunManager,
        epoch: Instant,
    }

    fn env() -> Env {
        let (ev, _r) = crossbeam_channel::bounded(1);
        let (wk, _w) = crossbeam_channel::bounded(1);
        Env {
            settings: Settings::resolve(
                UiPrefs {
                    motion: Motion::Full,
                    theme: ThemePref::Dark,
                },
                Depth::True,
                None,
                true,
            ),
            scope: Scope::default(),
            runs: crate::run::RunManager::new(
                Dirs::under(&std::env::temp_dir().join("proj-home-test")),
                ev,
                wk,
            ),
            epoch: Instant::now(),
        }
    }

    fn ui<'a>(e: &'a Env, area: Rect) -> Ui<'a> {
        Ui {
            theme: Theme::new(Depth::True),
            now: e.epoch,
            wall_ms: 2_000_000_000_000,
            focused: true,
            epoch: e.epoch,
            motion: Motion::Full,
            settings: &e.settings,
            snap: None,
            sess: &crate::tui::app::session::NONE,
            scope: &e.scope,
            runs: &e.runs,
            area,
        }
    }

    fn key(c: KeyCode) -> Msg {
        Msg::Key(KeyEvent {
            code: c,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        })
    }

    fn typed(v: &mut HomeView, s: &str, u: &Ui, fx: &mut Fx) {
        for c in s.chars() {
            v.update(&key(KeyCode::Char(c)), u, fx);
        }
    }

    fn snapshot() -> Snapshot {
        let project = |id: &str, name: &str, mode: &str, role: &str| ProjectSummary {
            id: id.into(),
            name: name.into(),
            mode: mode.into(),
            role: role.into(),
            owner_email: "zak@example.com".into(),
            storage_bytes: 2 << 30,
            host_online: id == "p1",
            created_at: String::new(),
        };
        Snapshot {
            who: crate::tui::app::cloud::AccountInfo {
                email: "zak@example.com".into(),
                url: "https://proj.sh".into(),
                machine_id: "m1".into(),
            },
            me: Some(Me {
                user: UserInfo {
                    id: "u".into(),
                    email: "zak@example.com".into(),
                    name: "Zak".into(),
                },
                plan: PlanInfo {
                    name: Some("pro".into()),
                    state: "active".into(),
                    read_only_until: None,
                },
                usage: Usage {
                    storage_bytes: 2 << 30,
                    storage_quota: 10 << 30,
                    cache_bytes: 1 << 29,
                    cache_quota: 5 << 30,
                },
            }),
            machines: vec![MachineInfo {
                id: "m1".into(),
                name: "mac".into(),
                os: "macos".into(),
                arch: "arm64".into(),
                created_at: String::new(),
                last_seen_at: None,
                current: true,
            }],
            projects: vec![
                project("p1", "myapp", "cloud", "owner"),
                project("p2", "site", "relay", "editor"),
            ],
            invites: Vec::new(),
            errors: Vec::new(),
        }
    }

    fn screen(v: &mut HomeView, u: &Ui, w: u16, h: u16) -> String {
        let later = Ui {
            now: u.now + SETTLED,
            ..*u
        };
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| {
            v.draw(f, f.area(), &later);
        })
        .unwrap();
        let b = term.backend().buffer();
        (0..h)
            .map(|y| {
                (0..w)
                    .map(|x| b[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn shown_asks_the_cloud_once_and_a_not_signed_in_answer_turns_the_welcome_on() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 80, 20));
        let mut v = HomeView::new(e.epoch);
        let mut fx = Fx::new(1);
        v.update(&Msg::Shown, &u, &mut fx);
        assert!(
            fx.list
                .iter()
                .any(|e| matches!(e, Effect::Cloud(CloudReq::Overview)))
        );
        assert!(
            fx.list
                .iter()
                .any(|e| matches!(e, Effect::Cloud(CloudReq::Activity(14)))),
            "the dashboard asks for activity with the account"
        );
        assert!(screen(&mut v, &u, 80, 20).contains("Loading your account"));
        assert!(v.update(
            &Msg::Data(Data::Cloud(1, CloudResp::NotSignedIn)),
            &u,
            &mut fx
        ));
        let s = screen(&mut v, &u, 80, 20);
        assert!(
            s.contains("Welcome to proj") && s.contains("Recent projects"),
            "{s}"
        );
        assert_eq!(v.hint(&u).keys.last(), Some(&("l", "sign in")));
    }

    fn signed_in(e: &Env, w: u16, h: u16) -> (HomeView, Fx) {
        let u = ui(e, Rect::new(0, 0, w, h));
        let mut v = HomeView::new(e.epoch);
        let mut fx = Fx::new(1);
        v.update(
            &Msg::Data(Data::Cloud(1, CloudResp::Overview(Box::new(snapshot())))),
            &u,
            &mut fx,
        );
        (v, fx)
    }

    #[test]
    fn full_home_shows_the_hero_and_every_panel_with_its_title_count_and_meta() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 160, 50));
        let (mut v, _) = signed_in(&e, 160, 50);
        let s = screen(&mut v, &u, 160, 50);
        for want in [
            "Welcome back",
            "pro plan",
            "0 of 1 machines online",
            "1 project syncing",
            "STORAGE",
            "2.0 GiB",
            "20%",
            "SYNCING NOW",
            "Projects 2",
            "/ filter",
            "myapp",
            "● syncing",
            "site",
            "idle",
            "Activity",
            "14 days",
            "Machines 1",
            "0 online",
            "mac  this machine",
            "Invites",
            "No invites waiting",
        ] {
            assert!(s.contains(want), "{want} missing:\n{s}");
        }
        assert!(
            s.lines().any(|l| l.contains('╭') && l.contains("Projects")),
            "sections are boxes with the title in the top border:\n{s}"
        );
    }

    #[test]
    fn compact_home_collapses_the_hero_to_a_line_and_stacks_the_panels() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 100, 24));
        let (mut v, _) = signed_in(&e, 100, 24);
        let s = screen(&mut v, &u, 100, 24);
        let first = s.lines().next().unwrap();
        for want in [
            "Zak",
            "pro plan",
            "storage 2.0 GiB of 10 GiB",
            "build cache",
        ] {
            assert!(
                first.contains(want),
                "{want} missing from the hero line:\n{s}"
            );
        }
        for want in [
            "Projects 2",
            "myapp",
            "● syncing",
            "Activity",
            "Machines 1",
            "mac  this machine",
        ] {
            assert!(s.contains(want), "{want} missing:\n{s}");
        }
        assert!(
            !s.contains("Welcome back") && !s.contains("Invites"),
            "no banner, and no invites panel while none wait:\n{s}"
        );
    }

    #[test]
    fn compact_home_shows_invites_only_while_some_wait_and_tab_skips_the_hidden_panel() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 100, 30));
        let (mut v, mut fx) = signed_in(&e, 100, 30);
        screen(&mut v, &u, 100, 30);
        for _ in 0..3 {
            v.update(&key(KeyCode::Tab), &u, &mut fx);
        }
        assert_eq!(
            v.dash.focused(),
            dashboard::Tile::Projects,
            "Invites is not on screen, so the third tab wraps from Machines to Projects"
        );
        let mut s = snapshot();
        s.invites.push(crate::cloud::api::Invite {
            id: "i1".into(),
            project_id: "p9".into(),
            project_name: "ios-app".into(),
            role: "editor".into(),
            invited_by: "priya".into(),
            created_at: String::new(),
            expires_at: String::new(),
        });
        v.update(
            &Msg::Data(Data::Cloud(2, CloudResp::Overview(Box::new(s)))),
            &u,
            &mut fx,
        );
        let text = screen(&mut v, &u, 100, 30);
        assert!(
            text.contains("Invites 1") && text.contains("priya → ios-app (editor)"),
            "{text}"
        );
    }

    #[test]
    fn slash_filters_the_projects_and_enter_opens_the_match() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 100, 24));
        let mut v = HomeView::new(e.epoch);
        let mut fx = Fx::new(1);
        v.update(
            &Msg::Data(Data::Cloud(1, CloudResp::Overview(Box::new(snapshot())))),
            &u,
            &mut fx,
        );
        v.update(&key(KeyCode::Char('/')), &u, &mut fx);
        assert!(v.hint(&u).captures_text, "the filter takes printable keys");
        typed(&mut v, "si", &u, &mut fx);
        let s = screen(&mut v, &u, 100, 24);
        assert!(
            s.contains("Projects 1 of 2") && s.contains("site") && !s.contains("myapp"),
            "{s}"
        );
        v.update(&key(KeyCode::Enter), &u, &mut fx);
        assert!(
            !v.hint(&u).captures_text,
            "enter keeps the filter and gives the keys back"
        );
        fx.list.clear();
        v.update(&key(KeyCode::Enter), &u, &mut fx);
        assert!(
            matches!(fx.list.pop(), Some(Effect::OpenProject(p)) if p.id.as_deref() == Some("p2"))
        );
        v.update(&key(KeyCode::Esc), &u, &mut fx);
        assert!(
            screen(&mut v, &u, 100, 24).contains("myapp"),
            "esc clears the filter"
        );
    }

    #[test]
    fn a_accepts_the_selected_invite_from_its_strip() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 120, 40));
        let mut v = HomeView::new(e.epoch);
        let mut fx = Fx::new(1);
        let mut s = snapshot();
        s.invites.push(crate::cloud::api::Invite {
            id: "i1".into(),
            project_id: "p9".into(),
            project_name: "ios-app".into(),
            role: "editor".into(),
            invited_by: "priya".into(),
            created_at: String::new(),
            expires_at: String::new(),
        });
        v.update(
            &Msg::Data(Data::Cloud(1, CloudResp::Overview(Box::new(s)))),
            &u,
            &mut fx,
        );
        let text = screen(&mut v, &u, 120, 40);
        assert!(
            text.contains("Invites 1")
                && text.contains("priya → ios-app (editor)")
                && text.contains("a accept"),
            "{text}"
        );
        assert!(
            text.contains("1 invite waiting"),
            "the hero sentence counts it: {text}"
        );
        fx.list.clear();
        v.update(&key(KeyCode::Char('a')), &u, &mut fx);
        assert!(
            matches!(fx.list.pop(), Some(Effect::Cloud(CloudReq::AcceptInvite(id))) if id == "i1")
        );
    }

    #[test]
    fn enter_opens_the_selected_project_with_its_linked_folder() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 100, 24));
        let mut v = HomeView::new(e.epoch);
        let mut fx = Fx::new(1);
        v.update(
            &Msg::Data(Data::Cloud(1, CloudResp::Overview(Box::new(snapshot())))),
            &u,
            &mut fx,
        );
        v.links.push(("p2".into(), PathBuf::from("/src/site")));
        v.index_local();
        v.update(&key(KeyCode::Down), &u, &mut fx);
        assert!(v.update(&key(KeyCode::Enter), &u, &mut fx));
        match fx.list.pop() {
            Some(Effect::OpenProject(p)) => assert_eq!(
                (p.id.as_deref(), p.name.as_str(), p.root.as_deref()),
                (Some("p2"), "site", Some(Path::new("/src/site")))
            ),
            _ => panic!("enter should open the project"),
        }
    }

    #[test]
    fn a_refresh_keeps_the_highlight_on_the_same_project() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 100, 24));
        let mut v = HomeView::new(e.epoch);
        let mut fx = Fx::new(1);
        v.update(
            &Msg::Data(Data::Cloud(1, CloudResp::Overview(Box::new(snapshot())))),
            &u,
            &mut fx,
        );
        v.update(&key(KeyCode::Down), &u, &mut fx);
        let mut s = snapshot();
        s.projects.insert(0, s.projects[0].clone());
        s.projects[0].id = "p0".into();
        s.projects[0].name = "new".into();
        v.update(
            &Msg::Data(Data::Cloud(2, CloudResp::Overview(Box::new(s)))),
            &u,
            &mut fx,
        );
        fx.list.clear();
        v.update(&key(KeyCode::Enter), &u, &mut fx);
        assert!(
            matches!(fx.list.pop(), Some(Effect::OpenProject(p)) if p.id.as_deref() == Some("p2")),
            "p2 moved down one row and the selection went with it"
        );
    }

    fn activity(days: &[u64], recent: usize) -> crate::cloud::api::Activity {
        use crate::cloud::api::{Activity, ActivityDay, ActivityEvent};
        Activity {
            days: days
                .iter()
                .enumerate()
                .map(|(i, n)| ActivityDay {
                    date: format!("2026-11-{:02}", 16 + i),
                    edits: *n,
                })
                .collect(),
            recent: (0..recent)
                .map(|i| ActivityEvent {
                    project_id: "p1".into(),
                    project_name: "myapp".into(),
                    version_id: 100 - i as i64,
                    created_at: "2033-05-18T03:00:00Z".into(),
                    author: Some("Zak".into()),
                    change_count: 3,
                })
                .collect(),
        }
    }

    #[test]
    fn the_hero_is_the_big_banner_with_room_and_one_line_when_compact_or_short() {
        let e = env();
        for depth in [Depth::True, Depth::Ansi16, Depth::Mono] {
            for (w, h) in [(80u16, 24u16), (120, 40), (160, 50), (220, 60)] {
                let mut u = ui(&e, Rect::new(0, 0, w, h));
                u.theme = Theme::new(depth);
                let mut v = HomeView::new(e.epoch);
                let mut fx = Fx::new(1);
                let mut s = snapshot();
                s.projects[1].name =
                    "a-project-name-long-enough-to-need-an-ellipsis-in-any-column-width-at-all"
                        .into();
                v.update(
                    &Msg::Data(Data::Cloud(1, CloudResp::Overview(Box::new(s)))),
                    &u,
                    &mut fx,
                );
                v.update(
                    &Msg::Data(Data::Cloud(
                        2,
                        CloudResp::Activity(Box::new(activity(
                            &[0, 2, 5, 1, 0, 0, 3, 4, 0, 1, 2, 0, 6, 1],
                            3,
                        ))),
                    )),
                    &u,
                    &mut fx,
                );
                let text = screen(&mut v, &u, w, h);
                let area = Rect::new(0, 0, w, h);
                let lay = v.dash.layout(area, area, u.theme.ascii);
                assert_eq!(lay.bp, ds::Breakpoint::of(w, h), "{w}x{h}");
                assert!(
                    text.contains('…'),
                    "{w}x{h}: overflow ends in an ellipsis\n{text}"
                );
                assert!(
                    text.contains("Projects")
                        && text.contains("Activity")
                        && text.contains("Machines"),
                    "{w}x{h}\n{text}"
                );
                assert_eq!(
                    text.contains("Invites"),
                    lay.bp != ds::Breakpoint::Compact,
                    "{w}x{h}: the compact column leaves out an empty invites panel\n{text}"
                );
                match lay.kind {
                    dashboard::Hero::Big { side } => {
                        assert!(h >= 26 && lay.bp != ds::Breakpoint::Compact, "{w}x{h}");
                        assert!(side, "{w}x{h}: wide enough for the meters beside the name");
                        assert!(
                            text.contains("Welcome back")
                                && text.contains("STORAGE")
                                && text.contains("of 10 GiB")
                                && text.contains("SYNCING NOW"),
                            "{w}x{h}\n{text}"
                        );
                    }
                    dashboard::Hero::Line => {
                        assert!(h < 26 || lay.bp == ds::Breakpoint::Compact, "{w}x{h}");
                        assert!(
                            text.contains("storage 2.0 GiB of 10 GiB"),
                            "{w}x{h}: the usage folds into the hero line\n{text}"
                        );
                    }
                }
            }
        }
    }

    // every cell of the body belongs to exactly one panel
    fn assert_tiles_the_body(lay: &dashboard::Layout, what: &str) {
        let body = lay.body;
        let mut seen = vec![0u8; usize::from(body.width) * usize::from(body.height)];
        for (tile, r) in &lay.tiles {
            assert!(
                r.x >= body.x
                    && r.y >= body.y
                    && r.right() <= body.right()
                    && r.bottom() <= body.bottom(),
                "{what}: {tile:?} {r:?} leaves {body:?}"
            );
            for y in r.y..r.bottom() {
                for x in r.x..r.right() {
                    seen[usize::from(y - body.y) * usize::from(body.width)
                        + usize::from(x - body.x)] += 1;
                }
            }
        }
        assert!(
            seen.iter().all(|n| *n == 1),
            "{what}: panels leave a gap or overlap in {body:?}: {:?}",
            lay.tiles
        );
    }

    #[test]
    fn the_panels_tile_the_whole_body_at_every_breakpoint_with_invites_waiting_or_not() {
        let e = env();
        for (w, h) in [
            (100u16, 24u16),
            (109, 40),
            (110, 30),
            (135, 62),
            (159, 50),
            (160, 40),
            (180, 32),
            (220, 60),
        ] {
            for invites in [0usize, 2] {
                let u = ui(&e, Rect::new(0, 0, w, h));
                let mut v = HomeView::new(e.epoch);
                let mut fx = Fx::new(1);
                let mut s = snapshot();
                for i in 0..invites {
                    s.invites.push(crate::cloud::api::Invite {
                        id: format!("i{i}"),
                        project_id: "p9".into(),
                        project_name: "ios-app".into(),
                        role: "editor".into(),
                        invited_by: "priya".into(),
                        created_at: String::new(),
                        expires_at: String::new(),
                    });
                }
                v.update(
                    &Msg::Data(Data::Cloud(1, CloudResp::Overview(Box::new(s)))),
                    &u,
                    &mut fx,
                );
                let area = Rect::new(0, 0, w, h);
                let lay = v.dash.layout(area, area, false);
                assert_tiles_the_body(&lay, &format!("{w}x{h} with {invites} invites"));
                assert_eq!(
                    lay.body.bottom(),
                    h,
                    "{w}x{h}: the panels run to the foot of the page"
                );
                let names: Vec<_> = lay.tiles.iter().map(|(t, _)| *t).collect();
                assert_eq!(
                    names.contains(&dashboard::Tile::Invites),
                    lay.bp != ds::Breakpoint::Compact || invites > 0,
                    "{w}x{h} {invites}: {names:?}"
                );
            }
        }
    }

    #[test]
    fn two_column_home_gives_projects_and_activity_three_fifths_and_machines_a_real_share() {
        let e = env();
        let area = Rect::new(0, 0, 135, 62);
        let (v, _) = signed_in(&e, 135, 62);
        let lay = v.dash.layout(area, area, false);
        assert_eq!(lay.bp, ds::Breakpoint::Two);
        let at = |t: dashboard::Tile| {
            lay.tiles
                .iter()
                .find(|(x, _)| *x == t)
                .map(|(_, r)| *r)
                .unwrap()
        };
        let (p, a) = (at(dashboard::Tile::Projects), at(dashboard::Tile::Activity));
        let (m, i) = (at(dashboard::Tile::Machines), at(dashboard::Tile::Invites));
        assert_eq!(
            (p.y, p.height),
            (a.y, a.height),
            "projects and activity share the top"
        );
        assert_eq!(
            (m.y, m.height),
            (i.y, i.height),
            "machines and invites share the bottom"
        );
        assert_eq!(
            p.width,
            135 * 3 / 5,
            "the left column is three fifths of the width"
        );
        assert_eq!(m.x, p.x);
        assert_eq!(i.x, a.x);
        assert!(
            p.height.abs_diff(lay.body.height * 3 / 5) <= 2,
            "the top takes three fifths of the height: {p:?} of {:?}",
            lay.body
        );
        assert!(
            m.height >= 20,
            "machines are not squeezed into a row at the foot: {m:?}"
        );
        assert_eq!(
            ds::Panel::inner(m).height,
            m.height - 2,
            "the machines list may use every row inside its box"
        );
    }

    #[test]
    fn full_home_puts_projects_activity_and_machines_over_invites_in_three_columns() {
        let e = env();
        let area = Rect::new(0, 0, 180, 50);
        let (v, _) = signed_in(&e, 180, 50);
        let lay = v.dash.layout(area, area, false);
        assert_eq!(lay.bp, ds::Breakpoint::Full);
        let at = |t: dashboard::Tile| {
            lay.tiles
                .iter()
                .find(|(x, _)| *x == t)
                .map(|(_, r)| *r)
                .unwrap()
        };
        let (p, a) = (at(dashboard::Tile::Projects), at(dashboard::Tile::Activity));
        let (m, i) = (at(dashboard::Tile::Machines), at(dashboard::Tile::Invites));
        assert_eq!(p.width, 180 * 2 / 5);
        assert_eq!(a.width, 180 * 10 / 30);
        assert_eq!(m.width, 180 - p.width - a.width);
        assert!([p.height, a.height].iter().all(|h| *h == lay.body.height));
        assert_eq!(m.height + i.height, lay.body.height);
        assert!(m.height.abs_diff(i.height) <= 1, "{m:?} {i:?}");
        assert_eq!((m.x, i.x), (a.right(), a.right()));
    }

    #[test]
    fn panel_rows_are_hit_targets_inside_the_panel_boxes() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 135, 62));
        let (mut v, _) = signed_in(&e, 135, 62);
        let later = Ui {
            now: u.now + SETTLED,
            ..u
        };
        let mut term = Terminal::new(TestBackend::new(135, 62)).unwrap();
        let mut map = HitMap::default();
        term.draw(|f| {
            map = v.draw(f, f.area(), &later);
        })
        .unwrap();
        let area = Rect::new(0, 0, 135, 62);
        let lay = v.dash.layout(area, area, false);
        let projects = lay
            .tiles
            .iter()
            .find(|(t, _)| *t == dashboard::Tile::Projects)
            .map(|(_, r)| *r)
            .unwrap();
        let inner = ds::Panel::inner(projects);
        let first = map.at(inner.x + 4, inner.y);
        assert!(
            matches!(first, Some(HitId::Row { list: 40, index: 0 })),
            "the first project row sits at the top of the panel's inner rect: {first:?}"
        );
        let border = map.at(projects.x, projects.y);
        assert!(
            matches!(border, Some(HitId::Scroll(40))),
            "the box itself focuses the panel: {border:?}"
        );
    }

    #[test]
    fn activity_lists_recent_versions_with_the_edit_count_or_a_designed_empty_state() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 220, 60));
        let mut v = HomeView::new(e.epoch);
        let mut fx = Fx::new(1);
        v.update(
            &Msg::Data(Data::Cloud(1, CloudResp::Overview(Box::new(snapshot())))),
            &u,
            &mut fx,
        );
        assert!(screen(&mut v, &u, 220, 60).contains("Loading activity"));
        v.update(
            &Msg::Data(Data::Cloud(
                2,
                CloudResp::Activity(Box::new(activity(&[0; 14], 0))),
            )),
            &u,
            &mut fx,
        );
        assert!(screen(&mut v, &u, 220, 60).contains("No activity in the last 14 days"));
        v.update(
            &Msg::Data(Data::Cloud(
                3,
                CloudResp::Activity(Box::new(activity(
                    &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14],
                    2,
                ))),
            )),
            &u,
            &mut fx,
        );
        let s = screen(&mut v, &u, 220, 60);
        assert!(
            s.contains("3 changes · Zak") && s.contains("105 edits · 14 days"),
            "{s}"
        );
        assert!(
            s.contains("last change"),
            "the hero sentence says when the newest version landed: {s}"
        );
        v.update(
            &Msg::Data(Data::Cloud(
                4,
                CloudResp::Failed {
                    what: "activity",
                    err: "a paid plan is required".into(),
                },
            )),
            &u,
            &mut fx,
        );
        assert!(
            fx.list.iter().all(|x| !matches!(x, Effect::Toast(_))),
            "a missing activity endpoint is shown in place, not toasted"
        );
    }

    #[test]
    fn motion_off_shows_final_values_at_once_and_settled_dashboards_sleep() {
        let e = env();
        let mut u = ui(&e, Rect::new(0, 0, 160, 50));
        u.motion = Motion::Off;
        let mut v = HomeView::new(e.epoch);
        let mut fx = Fx::new(1);
        v.update(
            &Msg::Data(Data::Cloud(1, CloudResp::Overview(Box::new(snapshot())))),
            &u,
            &mut fx,
        );
        v.update(
            &Msg::Data(Data::Cloud(
                2,
                CloudResp::Activity(Box::new(activity(&[3; 14], 1))),
            )),
            &u,
            &mut fx,
        );
        assert_eq!(v.deadline(&u), None, "motion off schedules nothing");
        let mut term = Terminal::new(TestBackend::new(160, 50)).unwrap();
        term.draw(|f| {
            v.draw(f, f.area(), &u);
        })
        .unwrap();
        let b = term.backend().buffer();
        let text: String = (0..50)
            .map(|y| (0..160).map(|x| b[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains("2.0 GiB")
                && text.contains("of 10 GiB")
                && text.contains("▰▰▱▱▱▱▱▱▱▱  20%")
                && text.contains("myapp"),
            "{text}"
        );
        let mut full = ui(&e, Rect::new(0, 0, 160, 50));
        full.motion = Motion::Full;
        let mut w = HomeView::new(e.epoch);
        w.update(
            &Msg::Data(Data::Cloud(1, CloudResp::Overview(Box::new(snapshot())))),
            &full,
            &mut fx,
        );
        assert!(
            w.deadline(&full).is_some(),
            "the entrance animates at full motion"
        );
        let late = Ui {
            now: e.epoch + SETTLED,
            ..full
        };
        assert_eq!(
            w.deadline(&late),
            None,
            "and asks for nothing once it lands"
        );
        let unfocused = Ui {
            focused: false,
            ..full
        };
        assert_eq!(w.deadline(&unfocused), None);
    }

    #[test]
    fn tab_moves_focus_and_enter_on_a_machine_opens_its_card_with_revoke() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 160, 50));
        let mut v = HomeView::new(e.epoch);
        let mut fx = Fx::new(1);
        v.update(
            &Msg::Data(Data::Cloud(1, CloudResp::Overview(Box::new(snapshot())))),
            &u,
            &mut fx,
        );
        screen(&mut v, &u, 160, 50);
        let mut opened = false;
        for _ in 0..8 {
            v.update(&key(KeyCode::Tab), &u, &mut fx);
            fx.list.clear();
            v.update(&key(KeyCode::Enter), &u, &mut fx);
            if screen(&mut v, &u, 160, 50).contains("e rename   D revoke") {
                opened = true;
                break;
            }
            v.update(&key(KeyCode::Esc), &u, &mut fx);
        }
        assert!(
            opened,
            "one of the sections is the machines list and enter opens the card"
        );
        v.update(&key(KeyCode::Char('D')), &u, &mut fx);
        assert!(
            matches!(fx.list.pop(), Some(Effect::Modal(Modal::Confirm { .. }))),
            "D asks before revoking"
        );
        v.update(&key(KeyCode::Esc), &u, &mut fx);
        assert!(!screen(&mut v, &u, 160, 50).contains("e rename   D revoke"));
    }

    #[test]
    fn quick_actions_link_the_folder_and_open_the_web_dashboard() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 120, 40));
        let mut v = HomeView::new(e.epoch);
        let mut fx = Fx::new(1);
        v.update(
            &Msg::Data(Data::Cloud(1, CloudResp::Overview(Box::new(snapshot())))),
            &u,
            &mut fx,
        );
        fx.list.clear();
        v.update(&key(KeyCode::Char('w')), &u, &mut fx);
        assert!(
            matches!(fx.list.pop(), Some(Effect::OpenUrl(u)) if u == "https://proj.sh/dashboard")
        );
        v.update(&key(KeyCode::Char('f')), &u, &mut fx);
        match fx.list.pop() {
            Some(Effect::Modal(Modal::Confirm { yes, .. })) => assert!(
                matches!(*yes, Effect::Cloud(CloudReq::LinkFolder { ref id, .. }) if id == "p1")
            ),
            _ => panic!("f confirms the link"),
        }
        v.update(
            &Msg::Data(Data::Cloud(
                3,
                CloudResp::Linked {
                    id: "p1".into(),
                    root: PathBuf::from("/src/myapp"),
                },
            )),
            &u,
            &mut fx,
        );
        assert!(
            screen(&mut v, &u, 120, 40).contains("/src/myapp"),
            "the linked folder shows in the projects list"
        );
    }

    #[test]
    fn the_new_project_flow_walks_folder_name_mode_and_ends_in_open_project() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 100, 24));
        let mut v = HomeView::new(e.epoch);
        let mut fx = Fx::new(1);
        v.update(
            &Msg::Data(Data::Cloud(1, CloudResp::NotSignedIn)),
            &u,
            &mut fx,
        );
        let dir = std::env::temp_dir().join(format!("proj-home-flow-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        v.update(&key(KeyCode::Char('n')), &u, &mut fx);
        assert!(v.hint(&u).captures_text);
        v.flow
            .as_mut()
            .unwrap()
            .folder
            .set_text(&dir.to_string_lossy());
        v.update(&key(KeyCode::Enter), &u, &mut fx);
        assert_eq!(v.flow.as_ref().unwrap().step, Step::Name);
        let want = crate::tui::app::cloud::default_name(&dir);
        assert_eq!(
            v.flow.as_ref().unwrap().name.text(),
            want,
            "the folder name is the default"
        );
        v.update(&key(KeyCode::Enter), &u, &mut fx);
        assert_eq!(v.flow.as_ref().unwrap().step, Step::Mode);
        assert_eq!(
            v.flow.as_ref().unwrap().mode,
            2,
            "signed out can only do local"
        );
        v.update(&key(KeyCode::Down), &u, &mut fx);
        assert_eq!(v.flow.as_ref().unwrap().mode, 2);
        v.update(&key(KeyCode::Enter), &u, &mut fx);
        assert_eq!(v.flow.as_ref().unwrap().step, Step::Review);
        v.update(&key(KeyCode::Enter), &u, &mut fx);
        let _ = fs::remove_dir_all(&dir);
        assert!(v.flow.is_none());
        assert!(
            matches!(fx.list.pop(), Some(Effect::OpenProject(p)) if p.id.is_none() && p.name == want)
        );
    }

    #[test]
    fn the_new_project_card_ends_a_line_that_does_not_fit_in_an_ellipsis() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 40, 14));
        let mut v = HomeView::new(e.epoch);
        let mut fx = Fx::new(1);
        v.update(
            &Msg::Data(Data::Cloud(1, CloudResp::NotSignedIn)),
            &u,
            &mut fx,
        );
        v.update(&key(KeyCode::Char('n')), &u, &mut fx);
        v.flow.as_mut().unwrap().step = Step::Mode;
        let s = screen(&mut v, &u, 40, 14);
        assert!(
            s.lines()
                .any(|l| l.contains("sign in (l on the") && l.contains('…')),
            "{s}"
        );
    }

    #[test]
    fn the_flow_rejects_a_missing_folder_and_an_empty_name_and_esc_walks_back_then_out() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 100, 24));
        let mut v = HomeView::new(e.epoch);
        let mut fx = Fx::new(1);
        v.update(
            &Msg::Data(Data::Cloud(1, CloudResp::NotSignedIn)),
            &u,
            &mut fx,
        );
        v.update(&key(KeyCode::Char('n')), &u, &mut fx);
        v.flow
            .as_mut()
            .unwrap()
            .folder
            .set_text("/definitely/not/a/folder");
        v.update(&key(KeyCode::Enter), &u, &mut fx);
        let f = v.flow.as_ref().unwrap();
        assert_eq!(
            (f.step, f.error.as_deref()),
            (Step::Folder, Some("no such folder"))
        );
        typed(&mut v, "x", &u, &mut fx);
        assert!(
            v.flow.as_ref().unwrap().error.is_none(),
            "typing clears the error"
        );
        v.update(&key(KeyCode::Esc), &u, &mut fx);
        assert!(v.flow.is_none(), "esc on the first step leaves the flow");
    }

    #[test]
    fn a_signed_in_cloud_project_with_an_upload_runs_through_push_and_finishes_with_the_new_project()
     {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 100, 24));
        let mut v = HomeView::new(e.epoch);
        let mut fx = Fx::new(1);
        v.update(
            &Msg::Data(Data::Cloud(1, CloudResp::Overview(Box::new(snapshot())))),
            &u,
            &mut fx,
        );
        let dir = std::env::temp_dir().join(format!("proj-home-push-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        v.update(&key(KeyCode::Char('n')), &u, &mut fx);
        v.flow
            .as_mut()
            .unwrap()
            .folder
            .set_text(&dir.to_string_lossy());
        for _ in 0..2 {
            v.update(&key(KeyCode::Enter), &u, &mut fx);
        }
        assert_eq!(
            v.flow.as_ref().unwrap().mode,
            0,
            "signed in defaults to cloud"
        );
        v.update(&key(KeyCode::Enter), &u, &mut fx);
        assert_eq!(v.flow.as_ref().unwrap().step, Step::Push);
        v.update(&key(KeyCode::Char(' ')), &u, &mut fx);
        v.update(&key(KeyCode::Enter), &u, &mut fx);
        v.update(&key(KeyCode::Enter), &u, &mut fx);
        let _ = fs::remove_dir_all(&dir);
        assert!(matches!(
            fx.list.pop(),
            Some(Effect::Cloud(CloudReq::PushProject { .. }))
        ));
        assert!(screen(&mut v, &u, 100, 24).contains("Uploading"));
        v.update(
            &Msg::Data(Data::Cloud(
                3,
                CloudResp::Pushing {
                    done: 5,
                    total: 10,
                    bytes: 2048,
                },
            )),
            &u,
            &mut fx,
        );
        assert!(screen(&mut v, &u, 100, 24).contains("5 of 10 entries"));
        let p = snapshot().projects[0].clone();
        let refused = vec![
            ".git/hooks/pre-commit".to_owned(),
            "secrets/.env".to_owned(),
        ];
        v.update(
            &Msg::Data(Data::Cloud(
                3,
                CloudResp::Pushed {
                    project: p,
                    files: 10,
                    bytes: 2048,
                    notes: Vec::new(),
                    refused: refused.clone(),
                    hook_samples: 3,
                },
            )),
            &u,
            &mut fx,
        );
        assert!(v.flow.is_none());
        assert!(
            fx.list
                .iter()
                .any(|e| matches!(e, Effect::OpenProject(p) if p.id.as_deref() == Some("p1")))
        );
        assert!(
            fx.list
                .iter()
                .any(|e| matches!(e, Effect::Toast(Toast::Warn(w)) if w.contains("2 refused"))),
            "refusals are a warning, not a success"
        );
        assert!(
            !fx.list
                .iter()
                .any(|e| matches!(e, Effect::Toast(Toast::Ok(_))))
        );
        assert!(fx.list.iter().any(|e| matches!(e, Effect::Modal(Modal::List { title, lines, items }) if title == "2 refused" && *items == refused && lines.iter().any(|l| l.contains("3 git hook samples")))), "the refused paths can be read");
    }

    #[test]
    fn a_new_relay_project_starts_hosting_the_folder_through_proj_cloud_unless_unticked() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 100, 24));
        let dir = std::env::temp_dir().join(format!("proj-home-relay-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        for host_now in [true, false] {
            let mut v = HomeView::new(e.epoch);
            let mut fx = Fx::new(1);
            v.update(
                &Msg::Data(Data::Cloud(1, CloudResp::Overview(Box::new(snapshot())))),
                &u,
                &mut fx,
            );
            v.update(&key(KeyCode::Char('n')), &u, &mut fx);
            v.flow
                .as_mut()
                .unwrap()
                .folder
                .set_text(&dir.to_string_lossy());
            for _ in 0..2 {
                v.update(&key(KeyCode::Enter), &u, &mut fx);
            }
            v.update(&key(KeyCode::Down), &u, &mut fx);
            assert_eq!(v.flow.as_ref().unwrap().mode, 1);
            v.update(&key(KeyCode::Enter), &u, &mut fx);
            assert_eq!(
                v.flow.as_ref().unwrap().step,
                Step::Push,
                "relay asks whether to host now"
            );
            assert!(screen(&mut v, &u, 100, 24).contains("Host the folder now"));
            if !host_now {
                v.update(&key(KeyCode::Char(' ')), &u, &mut fx);
            }
            v.update(&key(KeyCode::Enter), &u, &mut fx);
            v.update(&key(KeyCode::Enter), &u, &mut fx);
            assert!(matches!(
                fx.list.pop(),
                Some(Effect::Cloud(CloudReq::CreateProject {
                    mode: ProjectMode::Relay,
                    ..
                }))
            ));
            let mut p = snapshot().projects[0].clone();
            p.mode = "relay".into();
            fx.list.clear();
            v.update(
                &Msg::Data(Data::Cloud(2, CloudResp::Created(p))),
                &u,
                &mut fx,
            );
            let started = fx.list.iter().any(
                |x| matches!(x, Effect::StartCloud(CloudStart::Host { root, .. }) if *root == dir),
            );
            assert_eq!(started, host_now);
            assert!(fx.list.iter().any(|x| matches!(x, Effect::OpenProject(_))));
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_push_returns_to_the_review_with_the_reason() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 100, 24));
        let mut v = HomeView::new(e.epoch);
        let mut fx = Fx::new(1);
        let mut nf = NewProject::new(Path::new("/tmp"), true, e.epoch);
        nf.step = Step::Working;
        v.flow = Some(nf);
        v.update(
            &Msg::Data(Data::Cloud(
                1,
                CloudResp::Failed {
                    what: "push project",
                    err: "plan required".into(),
                },
            )),
            &u,
            &mut fx,
        );
        let f = v.flow.as_ref().unwrap();
        assert_eq!(
            (f.step, f.error.as_deref()),
            (Step::Review, Some("plan required"))
        );
    }

    #[test]
    fn l_starts_the_device_login_only_when_signed_out_and_the_code_card_takes_the_screen() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 80, 24));
        let mut v = HomeView::new(e.epoch);
        let mut fx = Fx::new(1);
        v.update(&key(KeyCode::Char('l')), &u, &mut fx);
        assert!(fx.list.is_empty(), "unknown login state does nothing");
        v.update(
            &Msg::Data(Data::Cloud(1, CloudResp::NotSignedIn)),
            &u,
            &mut fx,
        );
        v.update(&key(KeyCode::Char('l')), &u, &mut fx);
        assert!(matches!(
            fx.list.pop(),
            Some(Effect::Cloud(CloudReq::Login))
        ));
        assert!(
            !v.hint(&u).mouse,
            "mouse capture is off while the code is shown"
        );
        assert!(screen(&mut v, &u, 80, 24).contains("Sign in to proj cloud"));
        v.update(&key(KeyCode::Esc), &u, &mut fx);
        assert!(!v.login.active);
    }

    #[test]
    fn every_state_lays_out_at_every_size_without_panicking() {
        let e = env();
        for (w, h) in [(80, 24), (100, 30), (120, 40), (160, 50), (36, 8), (60, 12)] {
            let u = ui(&e, Rect::new(0, 0, w, h));
            for signed in [None, Some(false), Some(true)] {
                let mut v = HomeView::new(e.epoch);
                let mut fx = Fx::new(1);
                match signed {
                    Some(true) => {
                        v.update(
                            &Msg::Data(Data::Cloud(1, CloudResp::Overview(Box::new(snapshot())))),
                            &u,
                            &mut fx,
                        );
                    }
                    Some(false) => {
                        v.update(
                            &Msg::Data(Data::Cloud(1, CloudResp::NotSignedIn)),
                            &u,
                            &mut fx,
                        );
                    }
                    None => {}
                }
                screen(&mut v, &u, w, h);
                v.update(&key(KeyCode::Char('n')), &u, &mut fx);
                screen(&mut v, &u, w, h);
            }
        }
    }

    #[test]
    fn nothing_is_scheduled_while_idle_or_unfocused() {
        let e = env();
        let mut u = ui(&e, Rect::new(0, 0, 80, 20));
        let mut v = HomeView::new(e.epoch);
        let mut fx = Fx::new(1);
        v.update(
            &Msg::Data(Data::Cloud(1, CloudResp::Overview(Box::new(snapshot())))),
            &u,
            &mut fx,
        );
        u.now += SETTLED;
        assert_eq!(
            v.deadline(&u),
            None,
            "a loaded, still home screen sleeps once its entrance lands"
        );
        u.focused = false;
        v.update(&key(KeyCode::Down), &u, &mut fx);
        assert_eq!(v.deadline(&u), None);
    }
}
