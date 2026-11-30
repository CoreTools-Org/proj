use super::common::{
    online, parse_rfc3339, ratio, rel_time, rename_machine, revoke_machine, seen_text, short_date,
    short_path,
};
use crate::{
    cloud::api::{Activity, ProjectSummary},
    settings::Motion,
    tui::{
        anim::{FRAME, Tween},
        app::{
            attach::LocalIndex,
            cloud::{CloudReq, CloudResp, Snapshot},
            input::{Out as InputOut, TextInput},
            msg::{Effect, Fx, HitId, HitMap, Modal, Toast, Ui},
            nav::ListNav,
            route::ProjectRef,
        },
        ds::{
            self, Col, Enter, FocusLine, GUTTER, HERO_ROWS, INSET, ITEM_GAP, KvRow, LogoSize,
            MARGIN, METER_ROWS, Meter, Page, ROW_GAP, Row, TableView, Txt, blocks, caps_rule,
            caps_section, empty, fit, glyphs, hero_text, hero_width, mark_only, mark_size, meter4,
            place, put, rows_table, str_width,
        },
        theme::Theme,
        view::{clean, fmt_bytes},
    },
};
use ratatui::{
    Frame,
    buffer::Buffer,
    crossterm::event::{
        KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    },
    layout::Rect,
};
use std::{collections::HashMap, path::PathBuf, time::Instant};

pub const ACTIVITY_DAYS: u32 = 14;
// hit ids at and above these belong to the dashboard, clear of the ids the account sections use
const TILE_ID: u8 = 40;
const LIST_ID: u8 = 40;
const BUTTON_ID: u8 = 40;
const BIG_HERO_MIN_H: u16 = 26;
// the compact hero: the logo and greeting, the sentence, the meters on one line
const SMALL_HERO: u16 = 3;
// between the mark, the name and the meters of the hero
const HERO_GAP: u16 = 2 * GUTTER;
const METER_MIN: u16 = 16;
const METER_MAX: u16 = 24;
// blocks of a meter that shares one line with others
const LINE_BLOCKS: u16 = 6;
// the least rows a list section takes: its label, its rule and three rows
const LIST_MIN: u16 = 5;
// side by side needs at least this many terminal columns
const WIDE_MIN: u16 = 100;
const SYNCING_SHOWN: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Tile {
    // the hero's name, which opens the account settings on the web
    Account,
    // the hero's storage and cache meters, which open the usage page on the web
    Usage,
    Projects,
    Activity,
    Machines,
    Invites,
}

// the sections tab moves through, in order
const FOCUS: [Tile; 4] = [
    Tile::Projects,
    Tile::Activity,
    Tile::Machines,
    Tile::Invites,
];

impl Tile {
    fn index(self) -> usize {
        FOCUS.iter().position(|t| *t == self).unwrap_or(0)
    }

    // the selectable list inside the section
    fn list(self) -> Option<usize> {
        match self {
            Tile::Projects => Some(0),
            Tile::Machines => Some(1),
            Tile::Invites => Some(2),
            Tile::Activity => Some(3),
            Tile::Account | Tile::Usage => None,
        }
    }

    fn of_list(l: usize) -> Tile {
        match l {
            0 => Tile::Projects,
            1 => Tile::Machines,
            2 => Tile::Invites,
            _ => Tile::Activity,
        }
    }
}

// what the owning view has to do after a key or click
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Out {
    Ignored,
    Handled,
    NewProject,
    // the account and usage parts of the hero open their full page in the owner
    Detail(Tile),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hero {
    // the large mark and the name in the hero face; `side` puts the meters beside the name, else on a line under it
    Big { side: bool },
    Small,
}

pub struct Layout {
    pub hero: Rect,
    pub kind: Hero,
    // projects and activity side by side, machines and invites under them
    pub wide: bool,
    // where the sections show on screen
    pub view: Rect,
    // sections in canvas coordinates: x as on screen, y from the top of the deck
    pub tiles: Vec<(Tile, Rect)>,
    pub total: u16,
    name_x: u16,
    // x of the first meter and the width of each, when they sit beside the name
    meters: Option<(u16, u16)>,
}

// the first name for the hero, when the hero face has every letter of it
fn first_name(name: &str) -> Option<String> {
    let f = name.split_whitespace().next()?;
    ds::font::supports(f).then(|| f.to_owned())
}

// how long ago, in the fewest columns: now, 4m, 3h, 2d, 1w, 1mo
fn short_age(then: u64, now: u64) -> String {
    let d = now.saturating_sub(then);
    match d {
        0..=59 => "now".to_owned(),
        60..=3_599 => format!("{}m", d / 60),
        3_600..=86_399 => format!("{}h", d / 3_600),
        86_400..=604_799 => format!("{}d", d / 86_400),
        604_800..=2_591_999 => format!("{}w", d / 604_800),
        _ => format!("{}mo", d / 2_592_000),
    }
}

// items laid along lines from the text inset: each one's (x offset, line), and how many lines they take
fn flow(widths: &[u16], width: u16) -> (Vec<(u16, u16)>, u16) {
    let room = width.saturating_sub(INSET).max(1);
    let (mut x, mut line) = (0u16, 0u16);
    let mut out = Vec::with_capacity(widths.len());
    for &w in widths {
        if x > 0 && x + w > room {
            x = 0;
            line += 1;
        }
        out.push((x, line));
        x += w + ITEM_GAP;
    }
    (out, line + 1)
}

fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

pub struct Dashboard {
    snap: Option<Snapshot>,
    activity: Option<Activity>,
    activity_note: Option<String>,
    pub local: LocalIndex,
    cwd: PathBuf,
    focus: Tile,
    navs: [ListNav; 4],
    storage: Tween,
    cache: Tween,
    enter: Enter,
    line: FocusLine,
    page: Page,
    follow: bool,
    // the machine whose detail card is open
    detail: Option<String>,
    // sections as last drawn, in canvas coordinates, for spatial moves
    placed: Vec<(Tile, Rect)>,
    list_rows: [usize; 4],
    // wall-clock seconds of the frame, for "last seen" and "online"
    clock: u64,
    filter: TextInput,
    filtering: bool,
}

impl Dashboard {
    pub fn new(now: Instant) -> Self {
        Self {
            snap: None,
            activity: None,
            activity_note: None,
            local: LocalIndex::default(),
            cwd: std::env::current_dir().unwrap_or_default(),
            focus: Tile::Projects,
            navs: [
                ListNav::new(now),
                ListNav::new(now),
                ListNav::new(now),
                ListNav::new(now),
            ],
            storage: Tween::new(0.0, now),
            cache: Tween::new(0.0, now),
            enter: Enter::default(),
            line: FocusLine::new(now),
            page: Page::new(now),
            follow: false,
            detail: None,
            placed: Vec::new(),
            list_rows: [8; 4],
            clock: 0,
            filter: TextInput::single(),
            filtering: false,
        }
    }

    pub fn snapshot(&self) -> Option<&Snapshot> {
        self.snap.as_ref()
    }

    pub fn fetch(fx: &mut Fx) {
        fx.push(Effect::Cloud(CloudReq::Activity(ACTIVITY_DAYS)));
    }

    fn is_live(&self, p: &ProjectSummary) -> bool {
        p.host_online || self.local.live.contains(&p.name)
    }

    // indices of the projects the filter lets through
    fn shown_idx(&self) -> Vec<usize> {
        let Some(s) = &self.snap else {
            return Vec::new();
        };
        let q = self.filter.text().trim().to_lowercase();
        (0..s.projects.len())
            .filter(|&i| q.is_empty() || s.projects[i].name.to_lowercase().contains(&q))
            .collect()
    }

    fn project_at(&self, sel: usize) -> Option<&ProjectSummary> {
        let i = *self.shown_idx().get(sel)?;
        self.snap.as_ref()?.projects.get(i)
    }

    fn keys(&self, l: usize) -> Vec<String> {
        let Some(s) = &self.snap else {
            return Vec::new();
        };
        match l {
            0 => self
                .shown_idx()
                .into_iter()
                .map(|i| s.projects[i].id.clone())
                .collect(),
            1 => s.machines.iter().map(|m| m.id.clone()).collect(),
            2 => s.invites.iter().map(|v| v.id.clone()).collect(),
            _ => self
                .activity
                .as_ref()
                .map(|a| a.recent.iter().map(|e| e.version_id.to_string()).collect())
                .unwrap_or_default(),
        }
    }

    fn len(&self, l: usize) -> usize {
        self.keys(l).len()
    }

    pub fn set_snapshot(&mut self, s: &Snapshot, ui: &Ui) {
        let now = ui.now;
        self.clock = ui.wall_ms / 1000;
        self.snap = Some(s.clone());
        for l in 0..4 {
            let keys = self.keys(l);
            self.navs[l].restore(&keys, self.list_rows[l].max(1), now, ui.motion);
        }
        if let Some(me) = &s.me {
            let (st, ca) = (
                ratio(me.usage.storage_bytes, me.usage.storage_quota),
                ratio(me.usage.cache_bytes, me.usage.cache_quota),
            );
            if ui.motion == Motion::Full {
                self.storage.set(st, now);
                self.cache.set(ca, now);
            } else {
                self.storage = Tween::new(st, now);
                self.cache = Tween::new(ca, now);
            }
        }
        self.enter.begin(now);
        if self
            .detail
            .as_ref()
            .is_some_and(|id| !s.machines.iter().any(|m| &m.id == id))
        {
            self.detail = None;
        }
    }

    // answers the dashboard itself consumes; the owner handles the rest
    pub fn on_cloud(&mut self, r: &CloudResp, ui: &Ui, fx: &mut Fx) -> bool {
        match r {
            CloudResp::Activity(a) => {
                self.activity = Some((**a).clone());
                self.activity_note = None;
                let keys = self.keys(3);
                self.navs[3].restore(&keys, self.list_rows[3].max(1), ui.now, ui.motion);
                true
            }
            CloudResp::Failed {
                what: "activity",
                err,
            } => {
                self.activity_note = Some(err.clone());
                true
            }
            CloudResp::Linked { id, root } => {
                self.local.by_id.insert(id.clone(), root.clone());
                fx.toast(Toast::Ok(format!("linked {}", short_path(root, 40))));
                true
            }
            CloudResp::Failed {
                what: "link folder",
                err,
            } => {
                fx.toast(Toast::Err(format!("link folder: {err}")));
                true
            }
            _ => false,
        }
    }

    fn project_ref(&self, p: &ProjectSummary) -> ProjectRef {
        ProjectRef {
            id: Some(p.id.clone()),
            name: p.name.clone(),
            root: self.local.path_of(&p.id, &p.name).cloned(),
            mode: Some(p.mode.clone()),
        }
    }

    fn set_focus(&mut self, t: Tile) {
        if self.focus != t {
            self.focus = t;
            self.follow = true;
        }
    }

    // the nearest section in a direction from the focused one, by the last drawn layout
    fn neighbour(&self, dx: i32, dy: i32) -> Option<Tile> {
        let cur = self
            .placed
            .iter()
            .find(|(t, _)| *t == self.focus)
            .map(|(_, r)| *r)?;
        let c = |r: &Rect| {
            (
                i32::from(r.x) + i32::from(r.width) / 2,
                i32::from(r.y) + i32::from(r.height) / 2,
            )
        };
        let (cx, cy) = c(&cur);
        self.placed
            .iter()
            .filter(|(t, _)| *t != self.focus)
            .filter(|(_, r)| match (dx, dy) {
                (1, _) => r.x >= cur.right(),
                (-1, _) => r.right() <= cur.x,
                (_, 1) => r.y >= cur.bottom(),
                _ => r.bottom() <= cur.y,
            })
            .min_by_key(|(_, r)| {
                let (x, y) = c(r);
                if dx != 0 {
                    ((x - cx).abs(), (y - cy).abs())
                } else {
                    ((y - cy).abs(), (x - cx).abs())
                }
            })
            .map(|(t, _)| *t)
    }

    fn cycle(&mut self, d: isize) {
        let i = FOCUS.iter().position(|t| *t == self.focus).unwrap_or(0) as isize;
        self.set_focus(FOCUS[(i + d).rem_euclid(FOCUS.len() as isize) as usize]);
    }

    fn step(&mut self, l: usize, d: isize, ui: &Ui) {
        let (len, h) = (self.len(l), self.list_rows[l].max(1));
        self.navs[l].step(d, len, h, ui.now, ui.motion);
        let keys = self.keys(l);
        self.navs[l].remember(&keys);
    }

    // after the filter changed: the same project stays selected while it still shows
    fn refilter(&mut self, ui: &Ui) {
        let keys = self.keys(0);
        self.navs[0].restore(&keys, self.list_rows[0].max(1), ui.now, ui.motion);
    }

    fn link_folder(&self, fx: &mut Fx) {
        let Some(p) = self.project_at(self.navs[0].sel) else {
            fx.toast(Toast::Warn(
                "select a project first, then f links this folder to it".into(),
            ));
            return;
        };
        if self.local.by_id.get(&p.id) == Some(&self.cwd) {
            fx.toast(Toast::Ok(format!(
                "this folder is already linked to {}",
                clean(&p.name, 40)
            )));
            return;
        }
        let here = short_path(&self.cwd, 60);
        fx.push(Effect::Modal(Modal::Confirm {
            title: "Link this folder".into(),
            body: format!("link {here} to {} on this machine? proj run in that folder then works on this project.", clean(&p.name, 40)),
            yes: Box::new(Effect::Cloud(CloudReq::LinkFolder { root: self.cwd.clone(), id: p.id.clone(), name: p.name.clone() })),
        }));
    }

    fn open_web(&self, fx: &mut Fx) -> Out {
        let Some(s) = &self.snap else {
            return Out::Ignored;
        };
        fx.push(Effect::OpenUrl(format!(
            "{}/dashboard",
            s.who.url.trim_end_matches('/')
        )));
        Out::Handled
    }

    fn accept_invite(&self, fx: &mut Fx) -> Out {
        match self
            .snap
            .as_ref()
            .and_then(|s| s.invites.get(self.navs[2].sel))
        {
            Some(v) => {
                fx.push(Effect::Cloud(CloudReq::AcceptInvite(v.id.clone())));
                Out::Handled
            }
            None => Out::Ignored,
        }
    }

    fn open(&mut self, fx: &mut Fx) -> Out {
        let Some(s) = self.snap.clone() else {
            return Out::Ignored;
        };
        match self.focus {
            Tile::Projects => match self.project_at(self.navs[0].sel) {
                Some(p) => {
                    fx.push(Effect::OpenProject(self.project_ref(p)));
                    Out::Handled
                }
                None => Out::Ignored,
            },
            Tile::Machines => match s.machines.get(self.navs[1].sel) {
                Some(m) => {
                    self.detail = Some(m.id.clone());
                    Out::Handled
                }
                None => Out::Ignored,
            },
            Tile::Invites => self.accept_invite(fx),
            Tile::Activity => {
                let Some(e) = self
                    .activity
                    .as_ref()
                    .and_then(|a| a.recent.get(self.navs[3].sel))
                else {
                    return Out::Ignored;
                };
                let r = match s.projects.iter().find(|p| p.id == e.project_id) {
                    Some(p) => self.project_ref(p),
                    None => ProjectRef {
                        id: Some(e.project_id.clone()),
                        name: e.project_name.clone(),
                        root: None,
                        mode: None,
                    },
                };
                fx.push(Effect::OpenProject(r));
                Out::Handled
            }
            t @ (Tile::Account | Tile::Usage) => Out::Detail(t),
        }
    }

    // hosts the selected relay project from its folder here through proj cloud, or mounts the selected project
    fn cloud(&self, join: bool, fx: &mut Fx) -> Out {
        let Some(p) = self.project_at(self.navs[0].sel) else {
            return Out::Ignored;
        };
        super::account::start_for(p, &self.local, join, fx);
        Out::Handled
    }

    pub fn detail_open(&self) -> bool {
        self.detail.is_some()
    }

    pub fn focused(&self) -> Tile {
        self.focus
    }

    // the project filter takes printable keys while it is being typed
    pub fn captures_text(&self) -> bool {
        self.filtering
    }

    pub fn paste(&mut self, text: &str, ui: &Ui) -> bool {
        if !self.filtering {
            return false;
        }
        let changed = self.filter.paste(text) == InputOut::Changed;
        if changed {
            self.refilter(ui);
        }
        changed
    }

    pub fn key(&mut self, k: KeyEvent, ui: &Ui, fx: &mut Fx) -> Out {
        if k.kind == KeyEventKind::Release || self.snap.is_none() {
            return Out::Ignored;
        }
        let repeat = k.kind == KeyEventKind::Repeat;
        if self.filtering {
            match self.filter.key(k) {
                InputOut::Submit => self.filtering = false,
                InputOut::Cancel => {
                    self.filtering = false;
                    self.filter.set_text("");
                }
                InputOut::Changed => {}
                InputOut::Idle => match k.code {
                    KeyCode::Up => self.step(0, -1, ui),
                    KeyCode::Down => self.step(0, 1, ui),
                    _ => {}
                },
            }
            self.refilter(ui);
            return Out::Handled;
        }
        if k.modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Out::Ignored;
        }
        if let Some(id) = self.detail.clone() {
            let m = self
                .snap
                .as_ref()
                .and_then(|s| s.machines.iter().find(|m| m.id == id))
                .cloned();
            match (k.code, m) {
                (KeyCode::Esc | KeyCode::Enter, _) if !repeat => self.detail = None,
                (KeyCode::Char('e'), Some(m)) if !repeat => fx.push(rename_machine(&m)),
                (KeyCode::Char('D'), Some(m)) if !repeat => fx.push(revoke_machine(&m)),
                _ => return Out::Ignored,
            }
            return Out::Handled;
        }
        let list = self.focus.list();
        match k.code {
            KeyCode::Char('/') if !repeat => {
                self.set_focus(Tile::Projects);
                self.filtering = true;
            }
            KeyCode::Esc if !repeat && !self.filter.is_empty() => {
                self.filter.set_text("");
                self.refilter(ui);
            }
            KeyCode::Tab => self.cycle(1),
            KeyCode::BackTab => self.cycle(-1),
            KeyCode::Left => {
                if let Some(t) = self.neighbour(-1, 0) {
                    self.set_focus(t);
                }
            }
            KeyCode::Right => {
                if let Some(t) = self.neighbour(1, 0) {
                    self.set_focus(t);
                }
            }
            KeyCode::Up | KeyCode::Char('k') => match list {
                Some(l) if self.navs[l].sel > 0 => self.step(l, -1, ui),
                _ => match self.neighbour(0, -1) {
                    Some(t) => self.set_focus(t),
                    None => return Out::Ignored,
                },
            },
            KeyCode::Down | KeyCode::Char('j') => match list {
                Some(l) if self.navs[l].sel + 1 < self.len(l) => self.step(l, 1, ui),
                _ => match self.neighbour(0, 1) {
                    Some(t) => self.set_focus(t),
                    None => return Out::Ignored,
                },
            },
            KeyCode::PageUp | KeyCode::PageDown => {
                let Some(l) = list else { return Out::Ignored };
                let (len, h) = (self.len(l), self.list_rows[l].max(1));
                self.navs[l].page(k.code == KeyCode::PageDown, len, h, ui.now, ui.motion);
                let keys = self.keys(l);
                self.navs[l].remember(&keys);
            }
            KeyCode::Home | KeyCode::End => {
                let Some(l) = list else { return Out::Ignored };
                self.step(
                    l,
                    if k.code == KeyCode::Home {
                        isize::MIN / 2
                    } else {
                        isize::MAX / 2
                    },
                    ui,
                );
            }
            KeyCode::Enter if !repeat => return self.open(fx),
            KeyCode::Char('a') if !repeat => return self.accept_invite(fx),
            KeyCode::Char('c') if !repeat && self.focus == Tile::Projects => {
                return self.cloud(false, fx);
            }
            KeyCode::Char('M') if !repeat && self.focus == Tile::Projects => {
                return self.cloud(true, fx);
            }
            KeyCode::Char('n') if !repeat => return Out::NewProject,
            KeyCode::Char('f') if !repeat => {
                self.link_folder(fx);
                return Out::Handled;
            }
            KeyCode::Char('w') if !repeat => return self.open_web(fx),
            _ => return Out::Ignored,
        }
        Out::Handled
    }

    pub fn mouse(&mut self, m: &MouseEvent, id: Option<HitId>, ui: &Ui, _fx: &mut Fx) -> Out {
        if self.snap.is_none() || self.detail.is_some() {
            return Out::Ignored;
        }
        match (m.kind, id) {
            (MouseEventKind::Down(MouseButton::Left), Some(HitId::Row { list, index }))
                if list >= LIST_ID =>
            {
                let l = usize::from(list - LIST_ID);
                self.set_focus(Tile::of_list(l));
                let (len, h) = (self.len(l), self.list_rows[l].max(1));
                self.navs[l].set(index, len, h, ui.now, ui.motion);
                let keys = self.keys(l);
                self.navs[l].remember(&keys);
                // selecting only: the shell turns a double click into enter, which opens
                Out::Handled
            }
            (MouseEventKind::Down(MouseButton::Left), Some(HitId::Button(b))) if b == BUTTON_ID => {
                Out::Detail(Tile::Usage)
            }
            (MouseEventKind::Down(MouseButton::Left), Some(HitId::Button(b)))
                if b == BUTTON_ID + 1 =>
            {
                Out::Detail(Tile::Account)
            }
            (MouseEventKind::Down(MouseButton::Left), Some(HitId::Scroll(s))) if s >= TILE_ID => {
                if let Some(t) = FOCUS.get(usize::from(s - TILE_ID)) {
                    self.set_focus(*t);
                }
                Out::Handled
            }
            (MouseEventKind::ScrollDown | MouseEventKind::ScrollUp, hit) => {
                let down = m.kind == MouseEventKind::ScrollDown;
                let tile = match hit {
                    Some(HitId::Scroll(s)) if s >= TILE_ID => {
                        FOCUS.get(usize::from(s - TILE_ID)).copied()
                    }
                    Some(HitId::Row { list, .. }) if list >= LIST_ID => {
                        Some(Tile::of_list(usize::from(list - LIST_ID)))
                    }
                    _ => None,
                };
                match tile.and_then(Tile::list) {
                    // a long list scrolls its window under the pointer; a strip moves its selection
                    Some(l @ (0 | 3)) => {
                        let (len, h) = (self.len(l), self.list_rows[l].max(1));
                        self.navs[l].scroll(if down { 3 } else { -3 }, len, h, ui.now, ui.motion);
                        let keys = self.keys(l);
                        self.navs[l].remember(&keys);
                    }
                    Some(l) => self.step(l, if down { 1 } else { -1 }, ui),
                    None => {
                        self.page.wheel(m.kind, ui.now, ui.motion);
                    }
                }
                Out::Handled
            }
            _ => Out::Ignored,
        }
    }

    pub fn hint_keys(&self) -> Vec<(&'static str, &'static str)> {
        if self.detail.is_some() {
            return vec![("e", "rename"), ("D", "revoke"), ("esc", "close")];
        }
        if self.filtering {
            return vec![("enter", "keep filter"), ("esc", "clear")];
        }
        match self.focus {
            Tile::Projects => vec![
                ("enter", "open"),
                ("/", "filter"),
                ("c", "host"),
                ("M", "mount"),
                ("n", "new project"),
                ("f", "link folder"),
                ("w", "web"),
            ],
            Tile::Machines => vec![
                ("enter", "details"),
                ("tab", "next"),
                ("n", "new project"),
                ("w", "web"),
            ],
            Tile::Invites => vec![
                ("a", "accept"),
                ("tab", "next"),
                ("n", "new project"),
                ("w", "web"),
            ],
            _ => vec![
                ("enter", "open"),
                ("tab", "next"),
                ("n", "new project"),
                ("f", "link folder"),
                ("w", "web"),
            ],
        }
    }

    pub fn deadline(&self, ui: &Ui) -> Option<Instant> {
        if !ui.focused {
            return None;
        }
        let now = ui.now;
        let moving = self.enter.moving(FOCUS.len() + 1, now, ui.motion)
            || self.storage.moving(now)
            || self.cache.moving(now)
            || self.line.moving(now)
            || self.page.moving(now)
            || self.navs.iter().any(|n| n.moving(now));
        moving.then_some(now + FRAME)
    }

    // ---- layout ----

    fn hero_word(&self) -> String {
        self.snap
            .as_ref()
            .and_then(|s| s.me.as_ref())
            .and_then(|m| first_name(&clean(&m.user.name, 60)))
            .unwrap_or_else(|| "proj".to_owned())
    }

    // (name, what to show beside it, whether it is online) for every machine
    fn machine_items(&self) -> Vec<(String, String, bool)> {
        let Some(s) = &self.snap else {
            return Vec::new();
        };
        s.machines
            .iter()
            .map(|m| {
                let on = online(m.last_seen_at.as_deref(), self.clock);
                let seen = seen_text(m.last_seen_at.as_deref(), self.clock);
                let what = if m.current {
                    "this machine".to_owned()
                } else if on {
                    format!("seen {seen}")
                } else {
                    format!("last seen {seen}")
                };
                (clean(&m.name, 40), what, on)
            })
            .collect()
    }

    fn machine_widths(&self) -> Vec<u16> {
        self.machine_items()
            .iter()
            .map(|(n, w, _)| (2 + str_width(n) + 2 + str_width(w)) as u16)
            .collect()
    }

    fn deck(&self, view: Rect, wide: bool, width: u16) -> (Vec<(Tile, Rect)>, u16) {
        let cols = if wide { 3 } else { 1 };
        let colw = ds::columns(view.x, width, cols, GUTTER);
        let strip_w = if wide {
            ds::span(&colw, 0, 2, 0, 1).width
        } else {
            width
        };
        let machines = 2 + if self.machine_widths().is_empty() {
            1
        } else {
            flow(&self.machine_widths(), strip_w).1
        };
        let invites = 2 + self.snap.as_ref().map_or(0, |s| s.invites.len()).max(1) as u16;
        let r = |cells: Vec<(Tile, usize)>, min: u16, grow: u16| Row { cells, min, grow };
        let rows = if wide {
            vec![
                r(vec![(Tile::Projects, 2), (Tile::Activity, 1)], LIST_MIN, 1),
                r(
                    vec![(Tile::Machines, 2), (Tile::Invites, 1)],
                    machines.max(invites),
                    0,
                ),
            ]
        } else {
            vec![
                r(vec![(Tile::Projects, 1)], LIST_MIN, 2),
                r(vec![(Tile::Activity, 1)], LIST_MIN, 1),
                r(vec![(Tile::Machines, 1)], machines, 0),
                r(vec![(Tile::Invites, 1)], invites, 0),
            ]
        };
        let (placed, total) = place(view.x, 0, width, cols, &rows, view.height);
        (
            placed.into_iter().map(|p| (p.tile, p.rect)).collect(),
            total,
        )
    }

    pub fn layout(&self, area: Rect, ascii: bool) -> Layout {
        let m = MARGIN.min(area.width / 8);
        let page = Rect::new(
            area.x + m,
            area.y,
            area.width.saturating_sub(2 * m),
            area.height,
        );
        let air = u16::from(area.height >= 30) * ROW_GAP;
        let word = self.hero_word();
        let (mw, mh) = mark_size(LogoSize::Large, ascii);
        let name_x = page.x + INSET + mw + HERO_GAP;
        let name_w = hero_width(&word).unwrap_or(0);
        let big = area.height >= BIG_HERO_MIN_H && name_w > 0 && name_x + name_w <= page.right();
        let each = (page.width / 6).clamp(METER_MIN, METER_MAX);
        let zone = 3 * each + 2 * GUTTER;
        let side = big && name_x + name_w + GUTTER + zone <= page.right();
        let kind = if big { Hero::Big { side } } else { Hero::Small };
        let hh = match kind {
            Hero::Big { side: true } => mh.max(2 + HERO_ROWS),
            Hero::Big { side: false } => 3 + HERO_ROWS,
            Hero::Small => SMALL_HERO,
        };
        let hero = Rect::new(page.x, page.y + air, page.width, hh).intersection(page);
        let top = (hero.bottom() + ROW_GAP + air).min(page.bottom());
        let view = Rect::new(page.x, top, page.width, page.bottom() - top);
        let wide = area.width >= WIDE_MIN;
        let (mut tiles, mut total) = self.deck(view, wide, view.width);
        if total > view.height {
            (tiles, total) = self.deck(view, wide, Page::inner_width(view, total));
        }
        Layout {
            hero,
            kind,
            wide,
            view,
            tiles,
            total,
            name_x,
            meters: side.then(|| (page.right() - zone, each)),
        }
    }

    // ---- drawing ----

    pub fn draw(&mut self, f: &mut Frame, area: Rect, ui: &Ui, map: &mut HitMap) {
        let Some(s) = self.snap.clone() else { return };
        let t = ui.theme;
        let (now, motion) = (ui.now, ui.motion);
        self.clock = ui.wall_ms / 1000;
        let lay = self.layout(area, t.ascii);
        self.placed.clone_from(&lay.tiles);
        let mut canvas = Buffer::empty(Rect::new(
            lay.view.x,
            0,
            lay.view.width.max(1),
            lay.total.max(1),
        ));
        let last = self.last_change();
        let mut cursor = None;
        let mut targets: Vec<(Rect, HitId)> = Vec::new();
        for (tile, r) in &lay.tiles {
            let focused = *tile == self.focus;
            match tile {
                Tile::Projects => {
                    cursor =
                        self.draw_projects(&mut canvas, *r, &s, &last, focused, ui, &mut targets)
                }
                Tile::Activity => {
                    self.draw_activity(&mut canvas, *r, &s, focused, ui, &mut targets)
                }
                Tile::Machines => {
                    self.draw_machines(&mut canvas, *r, &s, focused, &t, &mut targets)
                }
                Tile::Invites => self.draw_invites(&mut canvas, *r, &s, focused, &t, &mut targets),
                Tile::Account | Tile::Usage => {}
            }
        }
        self.page.measure(lay.view.height, lay.total, now);
        if self.follow {
            if let Some((_, r)) = lay.tiles.iter().find(|(tl, _)| *tl == self.focus) {
                self.page.follow(r.y, r.bottom(), now, motion);
            }
            self.follow = false;
        }
        self.draw_hero(f.buffer_mut(), &lay, &s, ui, map);
        map.part(lay.hero);
        let buf = f.buffer_mut();
        self.page.blit(buf, lay.view, &canvas, now, &t);
        for (tile, r) in &lay.tiles {
            if let Some(sr) = self.page.on_screen(*r, lay.view, now) {
                map.part(sr);
                map.push(sr, HitId::Scroll(TILE_ID + tile.index() as u8));
            }
        }
        for (r, id) in targets {
            if let Some(sr) = self.page.on_screen(r, lay.view, now) {
                map.push(sr, id);
            }
        }
        if let Some((cx, cy)) = cursor {
            map.cursor = self
                .page
                .on_screen(Rect::new(cx, cy, 1, 1), lay.view, now)
                .map(|r| (r.x, r.y));
        }
        if let Some((_, r)) = lay.tiles.iter().find(|(tl, _)| *tl == self.focus)
            && let Some(sr) = self.page.on_screen(caps_rule(*r), lay.view, now)
        {
            self.line.to(sr, now, motion);
        }
        self.line.draw(buf, lay.view, now, &t);
        ds::appear(buf, lay.hero, self.enter.at(0, now, motion), motion, &t);
        for (k, (_, r)) in lay.tiles.iter().enumerate() {
            if let Some(sr) = self.page.on_screen(*r, lay.view, now) {
                ds::appear(buf, sr, self.enter.at(k + 1, now, motion), motion, &t);
            }
        }
        if self.detail.is_some() {
            self.draw_detail(f, area, ui);
        }
    }

    // the newest version time of each project in the activity feed
    fn last_change(&self) -> HashMap<String, u64> {
        let mut out: HashMap<String, u64> = HashMap::new();
        for e in self.activity.iter().flat_map(|a| &a.recent) {
            if let Some(ts) = parse_rfc3339(&e.created_at) {
                let v = out.entry(e.project_id.clone()).or_default();
                *v = (*v).max(ts);
            }
        }
        out
    }

    fn sentence(&self, s: &Snapshot, t: &Theme) -> String {
        let mut v = Vec::new();
        let n = s.machines.len();
        let on = s
            .machines
            .iter()
            .filter(|m| online(m.last_seen_at.as_deref(), self.clock))
            .count();
        v.push(if n == 0 {
            "no machines yet".to_owned()
        } else {
            format!("{on} of {n} machines online")
        });
        let syncing = s.projects.iter().filter(|p| self.is_live(p)).count();
        v.push(if syncing == 0 {
            "nothing syncing".to_owned()
        } else {
            plural(syncing, "project syncing", "projects syncing")
        });
        if let Some(ts) = self.last_change().values().max() {
            v.push(format!("last change {}", rel_time(*ts, self.clock)));
        }
        if !s.invites.is_empty() {
            v.push(plural(s.invites.len(), "invite waiting", "invites waiting"));
        }
        v.join(glyphs(t).sep)
    }

    // the plan after the greeting, and a read-only notice in the warning colour
    fn put_plan(&self, buf: &mut Buffer, x: u16, y: u16, right: u16, s: &Snapshot, t: &Theme) {
        let Some(me) = &s.me else { return };
        let sep = glyphs(t).sep;
        let plan = me.plan.name.clone().map_or_else(
            || "no plan".to_owned(),
            |p| format!("{} plan", clean(&p, 24)),
        );
        let x = put(buf, x, y, &format!("{sep}{plan}"), right, t.dim);
        if me.plan.state == "read_only" {
            let until = me
                .plan
                .read_only_until
                .as_deref()
                .and_then(|u| u.get(..10))
                .map(|d| format!("read-only until {}", short_date(d)))
                .unwrap_or_else(|| "read-only".into());
            put(buf, x, y, &format!("{sep}{until}"), right, t.warn);
        }
    }

    fn draw_hero(&self, buf: &mut Buffer, lay: &Layout, s: &Snapshot, ui: &Ui, map: &mut HitMap) {
        let t = ui.theme;
        let r = lay.hero;
        if r.height == 0 || r.width <= INSET {
            return;
        }
        let right = r.right();
        let sentence = self.sentence(s, &t);
        let full =
            s.me.as_ref()
                .map(|m| clean(&m.user.name, 60))
                .filter(|n| !n.trim().is_empty());
        match lay.kind {
            Hero::Big { .. } => {
                mark_only(buf, r.x + INSET, r.y, right, LogoSize::Large, &t);
                let nx = lay.name_x;
                let limit = lay
                    .meters
                    .map_or(right, |(mx, _)| mx.saturating_sub(GUTTER));
                let greet = match &full {
                    Some(n) if first_name(n).is_none() => format!("Welcome back, {n}"),
                    _ => "Welcome back".to_owned(),
                };
                let x = put(
                    buf,
                    nx,
                    r.y,
                    &fit(&t, &greet, usize::from(limit.saturating_sub(nx))),
                    limit,
                    t.dim,
                );
                self.put_plan(buf, x, r.y, limit, s, &t);
                hero_text(buf, nx, r.y + 1, &self.hero_word(), limit, &t, -1.0);
                map.push(
                    Rect::new(nx, r.y, limit.saturating_sub(nx), 1 + HERO_ROWS).intersection(r),
                    HitId::Button(BUTTON_ID + 1),
                );
                let sy = r.y + 1 + HERO_ROWS;
                if sy < r.bottom() {
                    put(
                        buf,
                        nx,
                        sy,
                        &fit(&t, &sentence, usize::from(right.saturating_sub(nx))),
                        right,
                        t.dim,
                    );
                }
                match lay.meters {
                    Some((mx, each)) => self.draw_meters(
                        buf,
                        Rect::new(mx, r.y, right - mx, METER_ROWS.min(r.height)),
                        each,
                        s,
                        ui,
                        map,
                    ),
                    None if sy + 1 < r.bottom() => {
                        self.meter_line(buf, Rect::new(nx, sy + 1, right - nx, 1), s, ui, map)
                    }
                    None => {}
                }
            }
            Hero::Small => {
                let x = ds::logo(buf, r.x + INSET, r.y, right, LogoSize::Compact, &t) + 2;
                let greet = match full
                    .as_deref()
                    .map(|n| n.split_whitespace().next().unwrap_or(n).to_owned())
                {
                    Some(n) => format!("Welcome back, {n}"),
                    None => "Welcome back".to_owned(),
                };
                let gx = put(
                    buf,
                    x,
                    r.y,
                    &fit(&t, &greet, usize::from(right.saturating_sub(x))),
                    right,
                    t.bold,
                );
                self.put_plan(buf, gx, r.y, right, s, &t);
                map.push(
                    Rect::new(x, r.y, gx.saturating_sub(x), 1),
                    HitId::Button(BUTTON_ID + 1),
                );
                let sx = r.x + INSET;
                if r.height > 1 {
                    put(
                        buf,
                        sx,
                        r.y + 1,
                        &fit(&t, &sentence, usize::from(right - sx)),
                        right,
                        t.dim,
                    );
                }
                if r.height > 2 {
                    self.meter_line(buf, Rect::new(sx, r.y + 2, right - sx, 1), s, ui, map);
                }
            }
        }
    }

    // storage and build cache as (label, used, quota, ratio this frame), when the account has usage
    fn usage(&self, s: &Snapshot, now: Instant) -> Vec<(&'static str, u64, u64, f64)> {
        let Some(me) = &s.me else { return Vec::new() };
        let u = &me.usage;
        vec![
            (
                "storage",
                u.storage_bytes,
                u.storage_quota,
                self.storage.value(now),
            ),
            (
                "build cache",
                u.cache_bytes,
                u.cache_quota,
                self.cache.value(now),
            ),
        ]
    }

    // the headline meters beside the name, right-aligned so the hero spans the page
    fn draw_meters(
        &self,
        buf: &mut Buffer,
        r: Rect,
        each: u16,
        s: &Snapshot,
        ui: &Ui,
        map: &mut HitMap,
    ) {
        let t = ui.theme;
        let usage = self.usage(s, ui.now);
        let n = usage.len() as u16 + 1;
        let mut x = r
            .right()
            .saturating_sub(n * each + (n - 1) * GUTTER)
            .max(r.x);
        let start = x;
        for &(label, used, quota, at) in &usage {
            let under = if quota > 0 {
                format!("of {}", fmt_bytes(quota))
            } else {
                "no quota".to_owned()
            };
            let value = fmt_bytes(used);
            meter4(
                buf,
                Rect::new(x, r.y, each, r.height),
                &Meter {
                    label,
                    value: &value,
                    ratio: (quota > 0).then_some(at),
                    under: &under,
                },
                &t,
            );
            x += each + GUTTER;
        }
        if !usage.is_empty() {
            map.push(
                Rect::new(start, r.y, x - GUTTER - start, r.height),
                HitId::Button(BUTTON_ID),
            );
        }
        self.draw_syncing(
            buf,
            Rect::new(x, r.y, each.min(r.right().saturating_sub(x)), r.height),
            s,
            &t,
        );
    }

    fn draw_syncing(&self, buf: &mut Buffer, r: Rect, s: &Snapshot, t: &Theme) {
        if r.height == 0 || r.width == 0 {
            return;
        }
        let right = r.right();
        let w = usize::from(r.width);
        let live: Vec<&ProjectSummary> = s.projects.iter().filter(|p| self.is_live(p)).collect();
        put(buf, r.x, r.y, &fit(t, "SYNCING NOW", w), right, t.dim);
        if r.height > 1 {
            let value = if live.is_empty() {
                "nothing".to_owned()
            } else {
                plural(live.len(), "project", "projects")
            };
            put(buf, r.x, r.y + 1, &fit(t, &value, w), right, t.bold);
        }
        let g = glyphs(t);
        let rows = usize::from(r.height.saturating_sub(2)).min(SYNCING_SHOWN);
        for k in 0..rows.min(live.len()) {
            let y = r.y + 2 + k as u16;
            if k + 1 == rows && live.len() > rows {
                put(
                    buf,
                    r.x,
                    y,
                    &format!("+{} more", live.len() - k),
                    right,
                    t.dim,
                );
                break;
            }
            let x = put(buf, r.x, y, g.on, right, t.ok);
            put(
                buf,
                x + 1,
                y,
                &fit(t, &clean(&live[k].name, 40), w.saturating_sub(2)),
                right,
                t.text,
            );
        }
    }

    // the meters on one line: whole parts only, as many as fit
    fn meter_line(&self, buf: &mut Buffer, r: Rect, s: &Snapshot, ui: &Ui, map: &mut HitMap) {
        let t = ui.theme;
        let right = r.right();
        let mut x = r.x;
        for (label, used, quota, at) in self.usage(s, ui.now) {
            let value = fmt_bytes(used);
            let pct = format!("{:.0}%", ratio(used, quota) * 100.0);
            let need = (str_width(label)
                + 1
                + str_width(&value)
                + if quota > 0 {
                    1 + usize::from(LINE_BLOCKS) + 1 + str_width(&pct)
                } else {
                    0
                }) as u16;
            if x + need > right {
                return;
            }
            let x0 = x;
            x = put(buf, x, r.y, &label.to_uppercase(), right, t.dim);
            x = put(buf, x + 1, r.y, &value, right, t.bold);
            if quota > 0 {
                x = blocks(buf, x + 1, r.y, LINE_BLOCKS, at, right, &t);
                x = put(buf, x + 1, r.y, &pct, right, t.dim);
            }
            map.push(Rect::new(x0, r.y, x - x0, 1), HitId::Button(BUTTON_ID));
            x += GUTTER;
        }
        let n = s.projects.iter().filter(|p| self.is_live(p)).count();
        let value = if n == 0 {
            "nothing".to_owned()
        } else {
            plural(n, "project", "projects")
        };
        if x + (8 + str_width(&value)) as u16 <= right {
            x = put(buf, x, r.y, "SYNCING", right, t.dim);
            put(buf, x + 1, r.y, &value, right, t.bold);
        }
    }

    // a list without a header whose window glides between rows, its edges fading where the list goes on
    #[allow(clippy::too_many_arguments)]
    fn list(
        &self,
        buf: &mut Buffer,
        r: Rect,
        cols: &[Col],
        rows: &[Vec<Txt>],
        l: usize,
        focused: bool,
        ui: &Ui,
        targets: &mut Vec<(Rect, HitId)>,
    ) {
        let t = ui.theme;
        let nav = &self.navs[l];
        let top = nav.top_at(ui.now).min(rows.len().saturating_sub(1));
        let shown = rows_table(
            buf,
            r,
            cols,
            rows,
            TableView {
                top,
                bar_row: Some(nav.bar(ui.now)),
                focused,
            },
            &t,
        );
        ds::list_edges(buf, r, top, shown, rows.len(), Some(nav.sel), &t);
        for k in 0..shown {
            targets.push((
                Rect::new(r.x, r.y + k as u16, r.width, 1),
                HitId::Row {
                    list: LIST_ID + l as u8,
                    index: top + k,
                },
            ));
        }
    }

    fn inset(r: Rect) -> Rect {
        let d = INSET.min(r.width);
        Rect::new(r.x + d, r.y, r.width - d, r.height)
    }

    // returns where the terminal cursor goes while the filter is typed, in canvas coordinates
    #[allow(clippy::too_many_arguments)]
    fn draw_projects(
        &mut self,
        buf: &mut Buffer,
        r: Rect,
        s: &Snapshot,
        last: &HashMap<String, u64>,
        focused: bool,
        ui: &Ui,
        targets: &mut Vec<(Rect, HitId)>,
    ) -> Option<(u16, u16)> {
        let t = ui.theme;
        let idx = self.shown_idx();
        let editing = self.filtering || !self.filter.is_empty();
        let count = if self.filter.is_empty() {
            s.projects.len().to_string()
        } else {
            format!("{} of {}", idx.len(), s.projects.len())
        };
        let body = caps_section(
            buf,
            r,
            "Projects",
            &count,
            if editing { "" } else { "/ filter" },
            &t,
        );
        let mut cursor = None;
        if editing && r.width > 30 {
            let fw = (r.width / 3).clamp(14, 30);
            let fx = put(buf, r.right() - fw, r.y, "/ ", r.right(), t.key);
            cursor = self.filter.draw(
                buf,
                Rect::new(fx, r.y, r.right() - fx, 1),
                &t,
                self.filtering,
                "filter",
            );
        }
        self.list_rows[0] = usize::from(body.height).max(1);
        if body.height == 0 {
            return cursor;
        }
        if s.projects.is_empty() {
            empty(
                buf,
                Self::inset(body),
                "No projects yet",
                "n creates one from a folder",
                &t,
            );
            return cursor;
        }
        if idx.is_empty() {
            empty(
                buf,
                Self::inset(body),
                "No project matches",
                "esc clears the filter",
                &t,
            );
            return cursor;
        }
        let g = glyphs(&t);
        let rows: Vec<Vec<Txt>> = idx
            .iter()
            .map(|&i| {
                let p = &s.projects[i];
                let live = self.is_live(p);
                let local = self
                    .local
                    .path_of(&p.id, &p.name)
                    .map_or("-".to_owned(), |l| short_path(l, 28));
                vec![
                    Txt::new(clean(&p.name, 64), t.text),
                    Txt::new(clean(&p.mode, 8), t.dim),
                    Txt::new(
                        if live {
                            format!("{} syncing", g.on)
                        } else {
                            "  idle".to_owned()
                        },
                        if live { t.ok } else { t.dim },
                    ),
                    Txt::new(clean(&p.role, 8), t.dim),
                    Txt::new(local, t.dim),
                    Txt::new(fmt_bytes(p.storage_bytes), t.dim),
                    Txt::new(
                        last.get(&p.id)
                            .map_or_else(|| "-".to_owned(), |ts| short_age(*ts, self.clock)),
                        t.dim,
                    ),
                ]
            })
            .collect();
        let cols = [
            Col::flex("NAME", 10),
            Col::fixed("MODE", 5, 3),
            Col::fixed("STATE", 9, 1),
            Col::fixed("ROLE", 6, 5),
            Col::fixed("FOLDER", 22, 4),
            Col::fixed("STORAGE", 8, 6).right(),
            Col::fixed("LAST", 4, 2).right(),
        ];
        self.list(buf, body, &cols, &rows, 0, focused, ui, targets);
        cursor
    }

    fn draw_activity(
        &mut self,
        buf: &mut Buffer,
        r: Rect,
        s: &Snapshot,
        focused: bool,
        ui: &Ui,
        targets: &mut Vec<(Rect, HitId)>,
    ) {
        let t = ui.theme;
        let meta = self.activity.as_ref().map_or_else(
            || format!("{ACTIVITY_DAYS} days"),
            |a| {
                format!(
                    "{} edits · {ACTIVITY_DAYS} days",
                    a.days.iter().map(|d| d.edits).sum::<u64>()
                )
            },
        );
        let body = caps_section(buf, r, "Activity", "", &meta, &t);
        self.list_rows[3] = usize::from(body.height).max(1);
        let Some(a) = &self.activity else {
            let (msg, hint) = match &self.activity_note {
                Some(e) => ("Activity is not available", e.as_str()),
                None => ("Loading activity", ""),
            };
            return empty(buf, Self::inset(body), msg, hint, &t);
        };
        if a.recent.is_empty() {
            return empty(
                buf,
                Self::inset(body),
                &format!("No activity in the last {ACTIVITY_DAYS} days"),
                "edits to any of your projects show up here",
                &t,
            );
        }
        let rows: Vec<Vec<Txt>> = a
            .recent
            .iter()
            .map(|e| {
                let when = parse_rfc3339(&e.created_at)
                    .map_or_else(|| "-".to_owned(), |ts| short_age(ts, self.clock));
                let name = s
                    .projects
                    .iter()
                    .find(|p| p.id == e.project_id)
                    .map_or_else(|| clean(&e.project_name, 48), |p| clean(&p.name, 48));
                let what = match e.author.as_deref() {
                    Some(by) => format!(
                        "{}{}{}",
                        plural(e.change_count as usize, "change", "changes"),
                        glyphs(&t).sep,
                        clean(by, 40)
                    ),
                    None => plural(e.change_count as usize, "change", "changes"),
                };
                vec![
                    Txt::new(when, t.faint),
                    Txt::new(name, t.text),
                    Txt::new(what, t.dim),
                ]
            })
            .collect();
        let cols = [
            Col::fixed("WHEN", 4, 0),
            Col::fixed("PROJECT", 12, 1),
            Col::flex("WHAT", 8),
        ];
        self.list(buf, body, &cols, &rows, 3, focused, ui, targets);
    }

    // the selection mark of a strip: the bar before the item, in the accent while the strip has focus
    fn strip_bar(buf: &mut Buffer, x: u16, y: u16, focused: bool, t: &Theme) {
        if x >= 2 {
            put(
                buf,
                x - 2,
                y,
                glyphs(t).bar_lead,
                x,
                if focused { t.accent } else { t.dim },
            );
        }
    }

    fn draw_machines(
        &mut self,
        buf: &mut Buffer,
        r: Rect,
        s: &Snapshot,
        focused: bool,
        t: &Theme,
        targets: &mut Vec<(Rect, HitId)>,
    ) {
        let on = s
            .machines
            .iter()
            .filter(|m| online(m.last_seen_at.as_deref(), self.clock))
            .count();
        let body = caps_section(
            buf,
            r,
            "Machines",
            &s.machines.len().to_string(),
            &format!("{on} online"),
            t,
        );
        self.list_rows[1] = s.machines.len().max(1);
        if body.height == 0 {
            return;
        }
        if s.machines.is_empty() {
            return empty(
                buf,
                Self::inset(body),
                "No machines yet",
                "proj login on a machine adds it here",
                t,
            );
        }
        let g = glyphs(t);
        let items = self.machine_items();
        let widths = self.machine_widths();
        let (pos, _) = flow(&widths, body.width);
        let right = body.right();
        for (i, (((name, what, live), (dx, line)), w)) in
            items.iter().zip(pos).zip(widths).enumerate()
        {
            let (x, y) = (body.x + INSET + dx, body.y + line);
            if y >= body.bottom() {
                break;
            }
            let sel = i == self.navs[1].sel;
            if sel {
                Self::strip_bar(buf, x, y, focused, t);
            }
            let cx = put(
                buf,
                x,
                y,
                if *live { g.on } else { g.off },
                right,
                if *live { t.ok } else { t.faint },
            );
            let cx = put(
                buf,
                cx + 1,
                y,
                name,
                right,
                if sel && focused {
                    t.bold
                } else if *live {
                    t.text
                } else {
                    t.dim
                },
            );
            put(buf, cx + 2, y, what, right, t.dim);
            targets.push((
                Rect::new(x, y, w.min(right.saturating_sub(x)), 1),
                HitId::Row {
                    list: LIST_ID + 1,
                    index: i,
                },
            ));
        }
    }

    fn draw_invites(
        &mut self,
        buf: &mut Buffer,
        r: Rect,
        s: &Snapshot,
        focused: bool,
        t: &Theme,
        targets: &mut Vec<(Rect, HitId)>,
    ) {
        let count = if s.invites.is_empty() {
            String::new()
        } else {
            s.invites.len().to_string()
        };
        let body = caps_section(buf, r, "Invites", &count, "", t);
        self.list_rows[2] = s.invites.len().max(1);
        if body.height == 0 {
            return;
        }
        if s.invites.is_empty() {
            return empty(
                buf,
                Self::inset(body),
                "No invites waiting",
                "projects shared with you show up here",
                t,
            );
        }
        let right = body.right();
        let x = body.x + INSET;
        let arrow = if t.ascii { "->" } else { "→" };
        for (i, v) in s.invites.iter().enumerate() {
            let y = body.y + i as u16;
            if y >= body.bottom() {
                break;
            }
            let sel = i == self.navs[2].sel;
            if sel {
                Self::strip_bar(buf, x, y, focused, t);
            }
            let keys = "a accept";
            let kw = str_width(keys) as u16;
            let limit = right.saturating_sub(kw + 2);
            let text = format!(
                "{} {arrow} {} ({})",
                clean(&v.invited_by, 32),
                clean(&v.project_name, 40),
                clean(&v.role, 8)
            );
            put(
                buf,
                x,
                y,
                &fit(t, &text, usize::from(limit.saturating_sub(x))),
                limit,
                if sel && focused { t.bold } else { t.text },
            );
            if right >= x + kw {
                let kx = put(buf, right - kw, y, "a", right, t.key);
                put(buf, kx, y, " accept", right, t.dim);
            }
            targets.push((
                Rect::new(body.x, y, body.width, 1),
                HitId::Row {
                    list: LIST_ID + 2,
                    index: i,
                },
            ));
        }
    }

    fn draw_detail(&self, f: &mut Frame, area: Rect, ui: &Ui) {
        let t = ui.theme;
        let Some(m) = self
            .detail
            .as_ref()
            .and_then(|id| self.snap.as_ref()?.machines.iter().find(|m| &m.id == id))
        else {
            return;
        };
        let unix = self.clock;
        let inner = ds::card(
            f,
            area,
            area.width.saturating_sub(4).clamp(30, 56),
            10.min(area.height),
            &clean(&m.name, 40),
            &t,
        );
        let buf = f.buffer_mut();
        let right = inner.right();
        let on = online(m.last_seen_at.as_deref(), unix);
        let rows = [
            (
                "status",
                if on {
                    "online".to_owned()
                } else {
                    "offline".to_owned()
                },
                if on { t.ok } else { t.dim },
            ),
            (
                "system",
                format!("{} / {}", clean(&m.os, 16), clean(&m.arch, 16)),
                t.text,
            ),
            (
                "last seen",
                seen_text(m.last_seen_at.as_deref(), unix),
                t.text,
            ),
            (
                "added",
                m.created_at
                    .get(..10)
                    .map_or_else(|| "-".to_owned(), short_date),
                t.text,
            ),
            (
                "this machine",
                if m.current {
                    "yes".to_owned()
                } else {
                    "no".to_owned()
                },
                t.text,
            ),
        ];
        for (i, (k, v, st)) in rows.iter().enumerate() {
            ds::kv(
                buf,
                inner.x,
                inner.y + i as u16,
                right,
                KvRow {
                    label: k,
                    label_w: 13,
                    value: v,
                    style: *st,
                },
                &t,
            );
        }
        let keys = "e rename   D revoke   esc close";
        put(
            buf,
            inner.x,
            inner.bottom().saturating_sub(1),
            keys,
            right,
            t.dim,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_take_the_fewest_columns() {
        assert_eq!(short_age(100, 130), "now");
        assert_eq!(short_age(0, 4 * 60), "4m");
        assert_eq!(short_age(0, 3 * 3_600), "3h");
        assert_eq!(short_age(0, 2 * 86_400), "2d");
        assert_eq!(short_age(0, 8 * 86_400), "1w");
        assert_eq!(short_age(0, 40 * 86_400), "1mo");
    }

    #[test]
    fn strip_items_wrap_onto_new_lines_from_the_inset() {
        let (pos, lines) = flow(&[10, 10, 10], 2 + 10 + ITEM_GAP + 10);
        assert_eq!(pos, [(0, 0), (10 + ITEM_GAP, 0), (0, 1)]);
        assert_eq!(lines, 2);
        assert_eq!(
            flow(&[], 40).1,
            1,
            "an empty strip still keeps a line for its message"
        );
    }
}
