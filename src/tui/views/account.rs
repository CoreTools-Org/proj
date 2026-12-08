use super::{
    View,
    boot::{LoadCard, StepState},
    common::{
        LoginKey, LoginPane, ask_folder, now_unix, online, ratio, rename_machine, revoke_machine,
        seen_text, short_path, usage_text,
    },
};
use crate::cloud::api::ProjectMode;
use crate::{
    cloud::api::{CacheToken, Member},
    tui::{
        anim::{FRAME, SPIN, next_spin},
        app::{
            attach::{CloudStart, LocalIndex},
            chrome::{HeaderStatus, Seg, Tone, wrap},
            cloud::{CacheUsage, CloudReq, CloudResp, Snapshot},
            folder::Purpose,
            msg::{Data, Effect, Fx, Hint, HitId, HitMap, Modal, Msg, Toast, Ui},
            nav::ListNav,
            route::ProjectRef,
        },
        dash::SessionRow,
        ds::{Panel, empty, list_edges, panel::rows as split_rows},
        theme::Theme,
        view::{clean, fmt_bytes},
        widgets::{Col, KvRow, TableView, Txt, card, ellipsize, gauge, kv, put, table},
    },
};
use ratatui::{
    Frame,
    crossterm::event::{KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind},
    layout::Rect,
};
use std::time::{Duration, Instant};

const STALE_S: u64 = 60;
// the left column: the identity box over the section list
const NAV_W: u16 = 30;
// the identity box: its border, the email and the plan, and a spare row
const IDENTITY_H: u16 = 6;
const SECTIONS_MIN: u16 = 4;
// a sharing page: the members box over the live sessions box
const MEMBERS_MIN: u16 = 5;
const SESSIONS_MIN: u16 = 4;
// below this the section list goes and the open section takes the page
const SPLIT_MIN_W: u16 = 64;
// the columns a card spends on its border and padding
const CARD_CHROME: u16 = 6;
const ERROR_ROWS: usize = 3;
const SIGN_IN_WHY: &str = "projects, sharing and the build cache need an account";
const SIGN_IN_KEYS: &str = "L sign in   or run  proj login";
const SIGN_IN_KEYS_SPLIT: [&str; 2] = ["L sign in", "or run  proj login"];

// a box with its title and meta in the top border; the focused one's border takes the accent. returns the inside
fn sect(f: &mut Frame, r: Rect, title: &str, meta: &str, focused: bool, t: &Theme) -> Rect {
    Panel::new(title)
        .meta(meta)
        .focused(focused)
        .draw(f.buffer_mut(), r, t)
}

pub fn start_for(
    p: &crate::cloud::api::ProjectSummary,
    local: &LocalIndex,
    join: bool,
    fx: &mut Fx,
) {
    let r = ProjectRef {
        id: Some(p.id.clone()),
        name: p.name.clone(),
        root: local.path_of(&p.id, &p.name).cloned(),
        mode: Some(p.mode.clone()),
    };
    if join {
        fx.push(ask_folder(Purpose::Mount, &r));
        return;
    }
    match (&r.root, p.mode == "relay") {
        (Some(root), true) => fx.push(Effect::StartCloud(CloudStart::Host {
            root: root.clone(),
            name: p.name.clone(),
        })),
        (None, true) => fx.push(ask_folder(Purpose::Host, &r)),
        (_, false) => fx.toast(Toast::Warn(format!(
            "{} is stored on proj cloud: mount it instead",
            clean(&p.name, 40)
        ))),
    }
}
const SECTIONS: [&str; 5] = [
    "Projects",
    "Machines",
    "Invites",
    "Build cache",
    "Plan & usage",
];

pub fn keymap() -> &'static [(&'static str, &'static str, &'static str)] {
    &[
        (
            "Account",
            "up down",
            "choose a page: projects, machines, invites, build cache, plan",
        ),
        ("Account", "tab", "move between the pages and the list"),
        ("Account", "enter", "open a project, or accept an invite"),
        (
            "Account",
            "s",
            "share the selected project: members and live sessions",
        ),
        (
            "Account",
            "c / m",
            "host the selected relay project from a folder here, or mount it from proj cloud",
        ),
        ("Account", "n / N", "new cloud or relay project"),
        ("Account", "e", "rename the selected machine"),
        (
            "Account",
            "D",
            "revoke a machine, remove a member or revoke a cache token",
        ),
        (
            "Account",
            "p / P",
            "purge the selected build cache namespace, or all of it",
        ),
        ("Account", "O", "open the pricing page"),
        ("Account", "L", "sign in when signed out"),
    ]
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Focus {
    Nav,
    Content,
}

struct Sharing {
    id: String,
    name: String,
    members: Vec<Member>,
    sessions: Vec<SessionRow>,
    nav: ListNav,
}

pub struct AccountView {
    snap: Option<Snapshot>,
    signed: Option<bool>,
    fetched: Option<u64>,
    loading: Option<Instant>,
    started: Instant,
    section: usize,
    nav: ListNav,
    focus: Focus,
    lists: [ListNav; 3],
    ns: ListNav,
    tok: ListNav,
    tokens_focus: bool,
    usage: Option<CacheUsage>,
    tokens: Option<Vec<CacheToken>>,
    cache_note: Option<String>,
    sharing: Option<Sharing>,
    local: LocalIndex,
    login: LoginPane,
    pricing: Option<String>,
}

impl AccountView {
    pub fn new(now: Instant) -> Self {
        Self {
            snap: None,
            signed: None,
            fetched: None,
            loading: None,
            started: now,
            section: 0,
            nav: ListNav::new(now),
            focus: Focus::Nav,
            lists: [ListNav::new(now), ListNav::new(now), ListNav::new(now)],
            ns: ListNav::new(now),
            tok: ListNav::new(now),
            tokens_focus: false,
            usage: None,
            tokens: None,
            cache_note: None,
            sharing: None,
            local: LocalIndex::default(),
            login: LoginPane::default(),
            pricing: None,
        }
    }

    pub fn signed_in(&self) -> bool {
        self.signed == Some(true)
    }

    pub fn set_local(&mut self, ix: LocalIndex) -> bool {
        if self.local == ix {
            return false;
        }
        self.local = ix;
        true
    }

    fn fetch(&mut self, ui: &Ui, fx: &mut Fx) {
        self.loading.get_or_insert(ui.now);
        fx.push(Effect::Cloud(CloudReq::Overview));
    }

    fn stale(&self, ui: &Ui) -> bool {
        self.fetched
            .is_none_or(|t| (ui.wall_ms / 1000).saturating_sub(t) > STALE_S)
    }

    fn ask_cache(&self, fx: &mut Fx) {
        fx.push(Effect::Cloud(CloudReq::CacheUsage));
        fx.push(Effect::Cloud(CloudReq::CacheTokens));
    }

    fn list_len(&self, i: usize) -> usize {
        self.snap.as_ref().map_or(0, |s| match i {
            0 => s.projects.len(),
            1 => s.machines.len(),
            _ => s.invites.len(),
        })
    }

    fn keys_of(&self, i: usize) -> Vec<String> {
        self.snap.as_ref().map_or(Vec::new(), |s| match i {
            0 => s.projects.iter().map(|p| p.id.clone()).collect(),
            1 => s.machines.iter().map(|m| m.id.clone()).collect(),
            _ => s.invites.iter().map(|v| v.id.clone()).collect(),
        })
    }

    // the rows a list has inside its box: the border and the table header take three
    fn rows_h(ui: &Ui) -> usize {
        usize::from(ui.area.height.saturating_sub(3)).max(1)
    }

    // a resize changes how many rows show: every list keeps its selection in view
    fn refit_lists(&mut self, ui: &Ui) {
        let (h, now, motion) = (Self::rows_h(ui), ui.now, ui.motion);
        for i in 0..self.lists.len() {
            let len = self.list_len(i);
            self.lists[i].refit(len, h, now, motion);
        }
        let ns = self.usage.as_ref().map_or(0, |u| u.namespaces.len());
        self.ns.refit(ns, h, now, motion);
        let tok = self.tokens.as_ref().map_or(0, Vec::len);
        self.tok.refit(tok, h, now, motion);
        if let Some(s) = self.sharing.as_mut() {
            s.nav.refit(s.members.len(), h, now, motion);
        }
    }

    fn goto(&mut self, section: usize, ui: &Ui, fx: &mut Fx) {
        self.section = section.min(SECTIONS.len() - 1);
        let keys: Vec<String> = SECTIONS.iter().map(|s| (*s).to_owned()).collect();
        self.nav.set(
            self.section,
            SECTIONS.len(),
            SECTIONS.len(),
            ui.now,
            ui.motion,
        );
        self.nav.remember(&keys);
        self.sharing = None;
        if self.section == 3 && self.signed_in() {
            self.ask_cache(fx);
        }
    }

    fn set_focus(&mut self, f: Focus) {
        self.focus = f;
    }

    fn cur(&mut self) -> &mut ListNav {
        if let Some(s) = self.sharing.as_mut() {
            return &mut s.nav;
        }
        match self.section {
            0..=2 => &mut self.lists[self.section],
            3 if self.tokens_focus => &mut self.tok,
            _ => &mut self.ns,
        }
    }

    fn cur_len(&self) -> usize {
        if let Some(s) = &self.sharing {
            return s.members.len();
        }
        match self.section {
            0..=2 => self.list_len(self.section),
            3 if self.tokens_focus => self.tokens.as_ref().map_or(0, Vec::len),
            3 => self.usage.as_ref().map_or(0, |u| u.namespaces.len()),
            _ => 0,
        }
    }

    fn step(&mut self, d: isize, ui: &Ui) {
        let (len, h) = (self.cur_len(), Self::rows_h(ui));
        self.cur().step(d, len, h, ui.now, ui.motion);
        if self.sharing.is_none() && self.section < 3 {
            let keys = self.keys_of(self.section);
            self.lists[self.section].remember(&keys);
        }
    }

    fn selected_project(&self) -> Option<&crate::cloud::api::ProjectSummary> {
        self.snap
            .as_ref()
            .and_then(|s| s.projects.get(self.lists[0].sel))
    }

    fn open_project(&self, fx: &mut Fx) -> bool {
        let Some(p) = self.selected_project() else {
            return false;
        };
        let root = self.local.path_of(&p.id, &p.name).cloned();
        fx.push(Effect::OpenProject(ProjectRef {
            id: Some(p.id.clone()),
            name: p.name.clone(),
            root,
            mode: Some(p.mode.clone()),
        }));
        true
    }

    fn new_project(&self, relay: bool, fx: &mut Fx) {
        let mode = if relay {
            ProjectMode::Relay
        } else {
            ProjectMode::Cloud
        };
        let what = if relay { "relay" } else { "cloud" };
        fx.push(Effect::Modal(Modal::Text {
            title: format!("New {what} project"),
            label: "name".into(),
            initial: String::new(),
            submit: Box::new(move |name| {
                if name.is_empty() {
                    Effect::Toast(Toast::Warn("a project needs a name".into()))
                } else {
                    Effect::Cloud(CloudReq::CreateProject {
                        name,
                        mode,
                        link: None,
                    })
                }
            }),
        }));
    }

    fn share_prompt(&self, id: String, fx: &mut Fx) {
        fx.push(Effect::Modal(Modal::Text {
            title: "Share project".into(),
            label: "email, then owner, editor or viewer (default viewer)".into(),
            initial: String::new(),
            submit: Box::new(move |text| {
                let mut it = text.split_whitespace();
                let (Some(email), role) = (it.next(), it.next().unwrap_or("viewer")) else {
                    return Effect::Toast(Toast::Warn("type an email address".into()));
                };
                if !matches!(role, "owner" | "editor" | "viewer") {
                    return Effect::Toast(Toast::Warn(
                        "the role is owner, editor or viewer".into(),
                    ));
                }
                Effect::Cloud(CloudReq::AddMember {
                    id: id.clone(),
                    email: email.to_owned(),
                    role: role.to_owned(),
                })
            }),
        }));
    }

    fn revoke_machine(&self, fx: &mut Fx) {
        let Some(m) = self
            .snap
            .as_ref()
            .and_then(|s| s.machines.get(self.lists[1].sel))
        else {
            return;
        };
        fx.push(revoke_machine(m));
    }

    fn open_sharing(&mut self, ui: &Ui, fx: &mut Fx) -> bool {
        let Some(p) = self.selected_project().cloned() else {
            return false;
        };
        self.sharing = Some(Sharing {
            id: p.id.clone(),
            name: p.name.clone(),
            members: Vec::new(),
            sessions: Vec::new(),
            nav: ListNav::new(ui.now),
        });
        fx.push(Effect::Cloud(CloudReq::Members(p.id.clone())));
        fx.push(Effect::Cloud(CloudReq::Sessions(p.id)));
        true
    }

    fn on_cloud(&mut self, r: &CloudResp, ui: &Ui, fx: &mut Fx) -> bool {
        if self.login.apply(r) {
            return true;
        }
        match r {
            CloudResp::NotSignedIn => {
                self.signed = Some(false);
                self.snap = None;
                self.loading = None;
                true
            }
            CloudResp::Overview(s) => {
                self.signed = Some(true);
                self.loading = None;
                self.fetched = Some(ui.wall_ms / 1000);
                self.pricing = Some(format!("{}/pricing", s.who.url.trim_end_matches('/')));
                self.snap = Some((**s).clone());
                let h = Self::rows_h(ui);
                for i in 0..3 {
                    let keys = self.keys_of(i);
                    self.lists[i].restore(&keys, h, ui.now, ui.motion);
                }
                true
            }
            CloudResp::LoggedIn(_) => {
                self.login.stop();
                self.signed = None;
                self.fetch(ui, fx);
                fx.toast(Toast::Ok("signed in".into()));
                true
            }
            CloudResp::LoggedOut => {
                self.signed = Some(false);
                self.snap = None;
                true
            }
            CloudResp::CacheUsage(u) => {
                self.cache_note = None;
                let h = Self::rows_h(ui);
                self.ns.restore(&u.namespaces, h, ui.now, ui.motion);
                self.usage = Some(u.clone());
                true
            }
            CloudResp::CacheTokens(t) => {
                let keys: Vec<String> = t.iter().map(|x| x.id.clone()).collect();
                self.tok.restore(&keys, Self::rows_h(ui), ui.now, ui.motion);
                self.tokens = Some(t.clone());
                true
            }
            CloudResp::Members(id, m) => match self.sharing.as_mut().filter(|s| &s.id == id) {
                Some(s) => {
                    let keys: Vec<String> = m.iter().map(|x| x.user_id.clone()).collect();
                    s.nav.restore(&keys, Self::rows_h(ui), ui.now, ui.motion);
                    s.members = m.clone();
                    true
                }
                None => false,
            },
            CloudResp::Sessions(id, rows) => match self.sharing.as_mut().filter(|s| &s.id == id) {
                Some(s) => {
                    s.sessions = rows.clone();
                    true
                }
                None => false,
            },
            CloudResp::Created(p) => {
                fx.toast(Toast::Ok(format!("created {}", clean(&p.name, 40))));
                self.fetch(ui, fx);
                true
            }
            CloudResp::Done { what } => {
                fx.toast(Toast::Ok(format!("{what} done")));
                match *what {
                    "purge build cache" | "revoke cache token" => self.ask_cache(fx),
                    "share" | "unshare" => {
                        if let Some(s) = &self.sharing {
                            fx.push(Effect::Cloud(CloudReq::Members(s.id.clone())));
                        }
                    }
                    _ => self.fetch(ui, fx),
                }
                true
            }
            CloudResp::Failed { what, err } if *what != "sign in" => {
                self.loading = None;
                if matches!(*what, "build cache usage" | "build cache tokens") {
                    self.cache_note = Some(format!("{what}: {err}"));
                    return true;
                }
                fx.toast(Toast::Err(format!("{what}: {err}")));
                true
            }
            _ => false,
        }
    }

    // `host --cloud` for the selected relay project from its folder here, or `join --cloud` to mount it
    fn cloud_start(&self, join: bool, fx: &mut Fx) -> bool {
        let Some(p) = self
            .snap
            .as_ref()
            .and_then(|s| s.projects.get(self.lists[0].sel))
        else {
            return false;
        };
        start_for(p, &self.local, join, fx);
        true
    }

    // ---- drawing ----

    // the sign-in card: its height follows the wrapped text, and what cannot fit on a short screen goes before the key line
    fn draw_signed_out(&self, f: &mut Frame, area: Rect, t: &Theme) {
        let w = area.width.saturating_sub(4).clamp(30, 56).min(area.width);
        let text_w = usize::from(w.saturating_sub(CARD_CHROME)).max(1);
        let mut body = wrap(SIGN_IN_WHY, text_w);
        let mut errors = self.login.error.as_deref().map_or_else(Vec::new, |e| {
            wrap(&clean(e, 200), text_w)
                .into_iter()
                .take(ERROR_ROWS)
                .collect()
        });
        let keys: Vec<&str> = if SIGN_IN_KEYS.chars().count() <= text_w {
            vec![SIGN_IN_KEYS]
        } else {
            SIGN_IN_KEYS_SPLIT.to_vec()
        };
        let fixed = 1 + 1 + keys.len();
        let room = usize::from(area.height.saturating_sub(2)).saturating_sub(fixed);
        let have = body.len() + errors.len();
        if have > room {
            let err_keep = errors.len().min(room);
            errors.truncate(err_keep);
            let body_keep = room - err_keep;
            if body.len() > body_keep {
                body.truncate(body_keep);
                if let Some(last) = body.last_mut() {
                    *last = ellipsize(&format!("{last}…"), text_w);
                }
            }
        }
        let h = (2 + fixed + body.len() + errors.len()) as u16;
        let inner = card(f, area, w, h, "Account", t);
        let mut rows = vec![("Sign in to proj cloud", t.bold)];
        rows.extend(body.iter().map(|l| (l.as_str(), t.dim)));
        rows.extend(errors.iter().map(|l| (l.as_str(), t.err)));
        rows.push(("", t.text));
        rows.extend(keys.iter().map(|k| (*k, t.key)));
        let buf = f.buffer_mut();
        for (i, (s, st)) in rows.into_iter().take(usize::from(inner.height)).enumerate() {
            put(buf, inner.x, inner.y + i as u16, s, inner.right(), st);
        }
    }

    // who is signed in, and the plan with its state
    fn draw_identity(&self, f: &mut Frame, r: Rect, ui: &Ui, map: &mut HitMap) {
        let t = &ui.theme;
        let inner = sect(f, r, "Account", "", false, t);
        map.part(r);
        let Some(s) = self.snap.as_ref().filter(|_| inner.height > 0) else {
            return;
        };
        let buf = f.buffer_mut();
        let rr = inner.right();
        put(
            buf,
            inner.x,
            inner.y,
            &ellipsize(&clean(&s.who.email, 60), usize::from(inner.width)),
            rr,
            t.bold,
        );
        if let Some(me) = s.me.as_ref().filter(|_| inner.height > 1) {
            let plan = me.plan.name.clone().unwrap_or_else(|| "no plan".into());
            let state = match me.plan.state.as_str() {
                "active" => t.ok,
                "read_only" => t.warn,
                _ => t.dim,
            };
            let x = put(
                buf,
                inner.x,
                inner.y + 1,
                &ellipsize(&format!("{plan} · "), usize::from(inner.width)),
                rr,
                t.dim,
            );
            put(
                buf,
                x,
                inner.y + 1,
                &ellipsize(&me.plan.state, usize::from(rr.saturating_sub(x))),
                rr,
                state,
            );
        }
    }

    // the section list, which is the focused box until a section is entered
    fn draw_sections(&self, f: &mut Frame, r: Rect, ui: &Ui, map: &mut HitMap) {
        let t = &ui.theme;
        let inner = sect(f, r, "Sections", "", self.focus == Focus::Nav, t);
        map.part(r);
        map.push(r, HitId::Scroll(0));
        let buf = f.buffer_mut();
        let rr = inner.right();
        let counts = [self.list_len(0), self.list_len(1), self.list_len(2)];
        for (i, name) in SECTIONS.iter().enumerate() {
            let y = inner.y + i as u16;
            if y >= inner.bottom() {
                break;
            }
            let on = i == self.nav.bar(ui.now).round().max(0.0) as usize;
            if on {
                for x in inner.x..rr {
                    buf[(x, y)].set_style(t.sel);
                }
                put(
                    buf,
                    inner.x,
                    y,
                    "▌",
                    rr,
                    t.sel.patch(if self.focus == Focus::Nav {
                        t.accent
                    } else {
                        t.dim
                    }),
                );
            }
            let st = if on { t.sel.patch(t.bold) } else { t.text };
            put(buf, inner.x + 2, y, name, rr, st);
            if i < 3 && self.snap.is_some() {
                let c = counts[i].to_string();
                put(
                    buf,
                    rr.saturating_sub(c.len() as u16),
                    y,
                    &c,
                    rr,
                    if on { t.sel.patch(t.dim) } else { t.dim },
                );
            }
            map.push(
                Rect::new(inner.x, y, inner.width, 1),
                HitId::Button(i as u8),
            );
        }
    }

    fn draw_projects(&self, f: &mut Frame, r: Rect, ui: &Ui, map: &mut HitMap) {
        let t = &ui.theme;
        let Some(s) = &self.snap else { return };
        let inner = sect(
            f,
            r,
            "Projects",
            &format!("{} · c host · m mount", s.projects.len()),
            self.focus == Focus::Content,
            t,
        );
        map.part(r);
        map.push(r, HitId::Scroll(1));
        if s.projects.is_empty() {
            empty(
                f.buffer_mut(),
                inner,
                "No projects yet",
                "n creates a cloud project, N a relay one",
                t,
            );
            return;
        }
        let cols = [
            Col::flex("NAME", 10),
            Col::fixed("MODE", 5, 4),
            Col::fixed("ROLE", 6, 3),
            Col::fixed("STORAGE", 9, 2).right(),
            Col::fixed("HOST", 4, 5),
            Col::fixed("LOCAL", 22, 1),
        ];
        let rows: Vec<Vec<Txt>> = s
            .projects
            .iter()
            .map(|p| {
                let live = self.local.live.contains(&p.name);
                let local = self
                    .local
                    .path_of(&p.id, &p.name)
                    .map_or("-".to_owned(), |l| short_path(l, 22));
                vec![
                    Txt::new(clean(&p.name, 48), t.text),
                    Txt::new(clean(&p.mode, 8), t.dim),
                    Txt::new(clean(&p.role, 8), t.dim),
                    Txt::new(fmt_bytes(p.storage_bytes), t.dim),
                    Txt::new(
                        if p.host_online || live { "●" } else { "○" },
                        if p.host_online || live { t.ok } else { t.faint },
                    ),
                    Txt::new(local, t.dim),
                ]
            })
            .collect();
        let top = self.lists[0].top_at(ui.now);
        let n = table(
            f.buffer_mut(),
            inner,
            &cols,
            &rows,
            TableView {
                top,
                bar_row: Some(self.lists[0].bar(ui.now)),
                focused: self.focus == Focus::Content,
            },
            t,
        );
        list_edges(
            f.buffer_mut(),
            Rect::new(
                inner.x,
                inner.y + 1,
                inner.width,
                inner.height.saturating_sub(1),
            ),
            top,
            n,
            rows.len(),
            Some(self.lists[0].sel),
            t,
        );
        for i in 0..n {
            map.push(
                Rect::new(inner.x, inner.y + 1 + i as u16, inner.width, 1),
                HitId::Row {
                    list: 0,
                    index: top + i,
                },
            );
        }
    }

    fn draw_sharing(&self, f: &mut Frame, r: Rect, ui: &Ui, map: &mut HitMap) {
        let t = &ui.theme;
        let Some(sh) = &self.sharing else { return };
        let title = format!("Sharing · {}", clean(&sh.name, 40));
        let split = split_rows(r, &[(MEMBERS_MIN, 3), (SESSIONS_MIN, 2)]);
        let (top, bot) = if r.height >= MEMBERS_MIN + SESSIONS_MIN {
            (split[0], Some(split[1]))
        } else {
            (r, None)
        };
        let inner = sect(
            f,
            top,
            &title,
            &format!("{} members", sh.members.len()),
            self.focus == Focus::Content,
            t,
        );
        map.part(top);
        map.push(top, HitId::Scroll(1));
        let cols = [Col::flex("MEMBER", 10), Col::fixed("ROLE", 7, 1)];
        let rows: Vec<Vec<Txt>> = sh
            .members
            .iter()
            .map(|m| {
                vec![
                    Txt::new(
                        clean(
                            if m.email.is_empty() {
                                &m.name
                            } else {
                                &m.email
                            },
                            60,
                        ),
                        t.text,
                    ),
                    Txt::new(clean(&m.role, 8), t.dim),
                ]
            })
            .collect();
        let n = table(
            f.buffer_mut(),
            inner,
            &cols,
            &rows,
            TableView {
                top: sh.nav.top,
                bar_row: (!rows.is_empty()).then(|| sh.nav.bar(ui.now)),
                focused: true,
            },
            t,
        );
        for i in 0..n {
            map.push(
                Rect::new(inner.x, inner.y + 1 + i as u16, inner.width, 1),
                HitId::Row {
                    list: 3,
                    index: sh.nav.top + i,
                },
            );
        }
        if let Some(bot) = bot {
            let inner = sect(
                f,
                bot,
                "Live sessions",
                &format!("{} connected", sh.sessions.len()),
                false,
                t,
            );
            map.part(bot);
            if sh.sessions.is_empty() {
                empty(
                    f.buffer_mut(),
                    inner,
                    "No one is connected",
                    "sessions show here with their path and latency",
                    t,
                );
                return;
            }
            let cols = [
                Col::flex("MACHINE", 8),
                Col::fixed("USER", 20, 3),
                Col::fixed("ROLE", 7, 2),
                Col::fixed("VIA", 7, 1),
                Col::fixed("RTT", 8, 4).right(),
                Col::fixed("GIT", 4, 5),
            ];
            let rows: Vec<Vec<Txt>> = sh
                .sessions
                .iter()
                .map(|s| {
                    vec![
                        Txt::new(clean(&s.machine, 40), t.text),
                        Txt::new(clean(&s.user, 40), t.dim),
                        Txt::new(clean(&s.role, 12), t.dim),
                        Txt::new(
                            clean(&s.via, 12),
                            if s.via == "direct" { t.ok } else { t.info },
                        ),
                        Txt::new(
                            s.rtt_us
                                .map_or("-".to_owned(), |u| format!("{} ms", u / 1000)),
                            t.dim,
                        ),
                        Txt::new(if s.git_claim { "git" } else { "" }, t.warn),
                    ]
                })
                .collect();
            table(
                f.buffer_mut(),
                inner,
                &cols,
                &rows,
                TableView {
                    top: 0,
                    bar_row: None,
                    focused: false,
                },
                t,
            );
        }
    }

    fn draw_machines(&self, f: &mut Frame, r: Rect, ui: &Ui, map: &mut HitMap) {
        let t = &ui.theme;
        let Some(s) = &self.snap else { return };
        let unix = now_unix();
        let up = s
            .machines
            .iter()
            .filter(|m| online(m.last_seen_at.as_deref(), unix))
            .count();
        let inner = sect(
            f,
            r,
            "Machines",
            &format!("{up} of {} online", s.machines.len()),
            self.focus == Focus::Content,
            t,
        );
        map.part(r);
        map.push(r, HitId::Scroll(1));
        let cols = [
            Col::flex("NAME", 10),
            Col::fixed("SYSTEM", 14, 2),
            Col::fixed("LAST SEEN", 12, 1),
        ];
        let rows: Vec<Vec<Txt>> = s
            .machines
            .iter()
            .map(|m| {
                let on = online(m.last_seen_at.as_deref(), unix);
                vec![
                    Txt::new(
                        format!(
                            "{} {}{}",
                            if on { "●" } else { "○" },
                            clean(&m.name, 40),
                            if m.current { " (this machine)" } else { "" }
                        ),
                        if on { t.text } else { t.dim },
                    ),
                    Txt::new(format!("{}/{}", clean(&m.os, 8), clean(&m.arch, 8)), t.dim),
                    Txt::new(seen_text(m.last_seen_at.as_deref(), unix), t.dim),
                ]
            })
            .collect();
        let n = table(
            f.buffer_mut(),
            inner,
            &cols,
            &rows,
            TableView {
                top: self.lists[1].top,
                bar_row: (!rows.is_empty()).then(|| self.lists[1].bar(ui.now)),
                focused: self.focus == Focus::Content,
            },
            t,
        );
        for i in 0..n {
            map.push(
                Rect::new(inner.x, inner.y + 1 + i as u16, inner.width, 1),
                HitId::Row {
                    list: 1,
                    index: self.lists[1].top + i,
                },
            );
        }
    }

    fn draw_invites(&self, f: &mut Frame, r: Rect, ui: &Ui, map: &mut HitMap) {
        let t = &ui.theme;
        let Some(s) = &self.snap else { return };
        let inner = sect(f, r, "Invites", "", self.focus == Focus::Content, t);
        map.part(r);
        map.push(r, HitId::Scroll(1));
        if s.invites.is_empty() {
            empty(
                f.buffer_mut(),
                inner,
                "no pending invites",
                "projects shared with you show up here",
                t,
            );
            return;
        }
        let cols = [
            Col::flex("PROJECT", 10),
            Col::fixed("ROLE", 7, 1),
            Col::fixed("FROM", 24, 2),
        ];
        let rows: Vec<Vec<Txt>> = s
            .invites
            .iter()
            .map(|v| {
                vec![
                    Txt::new(clean(&v.project_name, 48), t.text),
                    Txt::new(clean(&v.role, 8), t.dim),
                    Txt::new(clean(&v.invited_by, 40), t.dim),
                ]
            })
            .collect();
        let n = table(
            f.buffer_mut(),
            inner,
            &cols,
            &rows,
            TableView {
                top: self.lists[2].top,
                bar_row: Some(self.lists[2].bar(ui.now)),
                focused: self.focus == Focus::Content,
            },
            t,
        );
        for i in 0..n {
            map.push(
                Rect::new(inner.x, inner.y + 1 + i as u16, inner.width, 1),
                HitId::Row {
                    list: 2,
                    index: self.lists[2].top + i,
                },
            );
        }
    }

    fn draw_cache(&self, f: &mut Frame, r: Rect, ui: &Ui, map: &mut HitMap) {
        let t = &ui.theme;
        let inner = sect(f, r, "Build cache", "", self.focus == Focus::Content, t);
        map.part(r);
        map.push(r, HitId::Scroll(1));
        let right = inner.right();
        let Some(u) = &self.usage else {
            let msg = self
                .cache_note
                .clone()
                .unwrap_or_else(|| "asking proj cloud…".into());
            put(
                f.buffer_mut(),
                inner.x,
                inner.y,
                &ellipsize(&msg, usize::from(inner.width)),
                right,
                t.dim,
            );
            return;
        };
        let buf = f.buffer_mut();
        gauge(
            buf,
            Rect::new(inner.x, inner.y, inner.width, 1),
            "usage",
            9,
            ratio(u.bytes, u.quota),
            &usage_text(u.bytes, u.quota),
            t,
        );
        kv(
            buf,
            inner.x,
            inner.y + 1,
            right,
            KvRow {
                label: "deduped",
                label_w: 9,
                value: &fmt_bytes(u.deduped_bytes),
                style: t.text,
            },
            t,
        );
        kv(
            buf,
            inner.x,
            inner.y + 2,
            right,
            KvRow {
                label: "entries",
                label_w: 9,
                value: &u.entries.to_string(),
                style: t.text,
            },
            t,
        );
        kv(
            buf,
            inner.x,
            inner.y + 3,
            right,
            KvRow {
                label: "last prune",
                label_w: 9,
                value: u.last_prune_at.as_deref().unwrap_or("never"),
                style: t.text,
            },
            t,
        );
        let y0 = inner.y + 5;
        if y0 + 2 >= inner.bottom() {
            return;
        }
        let half = (inner.width / 2).max(1);
        let left = Rect::new(inner.x, y0, half.saturating_sub(1), inner.bottom() - y0);
        let rgt = Rect::new(inner.x + half, y0, inner.width - half, inner.bottom() - y0);
        let nrows: Vec<Vec<Txt>> = u
            .namespaces
            .iter()
            .map(|n| vec![Txt::new(clean(n, 40), t.text)])
            .collect();
        table(
            f.buffer_mut(),
            left,
            &[Col::flex("NAMESPACE", 8)],
            &nrows,
            TableView {
                top: self.ns.top,
                bar_row: (!nrows.is_empty()).then(|| self.ns.bar(ui.now)),
                focused: !self.tokens_focus && self.focus == Focus::Content,
            },
            t,
        );
        let toks = self.tokens.clone().unwrap_or_default();
        let trows: Vec<Vec<Txt>> = toks
            .iter()
            .map(|k| {
                vec![
                    Txt::new(clean(&k.name, 40), t.text),
                    Txt::new(
                        k.last_used_at
                            .as_deref()
                            .map_or("never used".to_owned(), |l| l.chars().take(10).collect()),
                        t.dim,
                    ),
                ]
            })
            .collect();
        table(
            f.buffer_mut(),
            rgt,
            &[Col::flex("TOKEN", 8), Col::fixed("LAST USED", 11, 1)],
            &trows,
            TableView {
                top: self.tok.top,
                bar_row: (!trows.is_empty()).then(|| self.tok.bar(ui.now)),
                focused: self.tokens_focus && self.focus == Focus::Content,
            },
            t,
        );
    }

    fn draw_plan(&self, f: &mut Frame, r: Rect, ui: &Ui, map: &mut HitMap) {
        let t = &ui.theme;
        let Some(me) = self.snap.as_ref().and_then(|s| s.me.as_ref()) else {
            return;
        };
        let inner = sect(f, r, "Plan & usage", "", self.focus == Focus::Content, t);
        map.part(r);
        map.push(r, HitId::Scroll(1));
        let buf = f.buffer_mut();
        let right = inner.right();
        let plan = me.plan.name.clone().unwrap_or_else(|| "no plan".into());
        let state = match me.plan.state.as_str() {
            "active" => t.ok,
            "read_only" => t.warn,
            _ => t.dim,
        };
        kv(
            buf,
            inner.x,
            inner.y,
            right,
            KvRow {
                label: "plan",
                label_w: 9,
                value: &plan,
                style: t.bold,
            },
            t,
        );
        kv(
            buf,
            inner.x,
            inner.y + 1,
            right,
            KvRow {
                label: "state",
                label_w: 9,
                value: &me.plan.state,
                style: state,
            },
            t,
        );
        if let Some(u) = &me.plan.read_only_until {
            kv(
                buf,
                inner.x,
                inner.y + 2,
                right,
                KvRow {
                    label: "read-only",
                    label_w: 9,
                    value: &format!("until {u}"),
                    style: t.warn,
                },
                t,
            );
        }
        let u = &me.usage;
        gauge(
            buf,
            Rect::new(inner.x, inner.y + 4, inner.width, 1),
            "storage",
            9,
            ratio(u.storage_bytes, u.storage_quota),
            &usage_text(u.storage_bytes, u.storage_quota),
            t,
        );
        gauge(
            buf,
            Rect::new(inner.x, inner.y + 5, inner.width, 1),
            "cache",
            9,
            ratio(u.cache_bytes, u.cache_quota),
            &usage_text(u.cache_bytes, u.cache_quota),
            t,
        );
        if let Some(p) = &self.pricing {
            put(
                buf,
                inner.x,
                inner.y + 7,
                &ellipsize(
                    &format!("pricing  {p}   (O opens it)"),
                    usize::from(inner.width),
                ),
                right,
                t.info,
            );
        }
    }
}

impl View for AccountView {
    fn update(&mut self, msg: &Msg, ui: &Ui, fx: &mut Fx) -> bool {
        match msg {
            Msg::Shown => {
                if self.stale(ui) && self.login.code.is_none() {
                    self.fetch(ui, fx);
                }
                if self.section == 3 && self.signed_in() {
                    self.ask_cache(fx);
                }
                true
            }
            Msg::Focus(on) => {
                if *on && self.signed.is_some() && self.stale(ui) {
                    self.fetch(ui, fx);
                }
                *on
            }
            Msg::Data(Data::Cloud(_, r)) => self.on_cloud(r, ui, fx),
            Msg::Mouse(m, id) => {
                if self.login.active || !self.signed_in() {
                    return false;
                }
                // a click selects without opening; opening needs enter or a double click
                match (m.kind, *id) {
                    (MouseEventKind::Down(MouseButton::Left), Some(HitId::Button(i))) => {
                        self.set_focus(Focus::Nav);
                        self.goto(usize::from(i), ui, fx);
                        true
                    }
                    (MouseEventKind::Down(MouseButton::Left), Some(HitId::Scroll(pane))) => {
                        self.set_focus(if pane == 0 {
                            Focus::Nav
                        } else {
                            Focus::Content
                        });
                        true
                    }
                    (MouseEventKind::Down(MouseButton::Left), Some(HitId::Row { list, index })) => {
                        self.set_focus(Focus::Content);
                        if list == 3 {
                            let (len, h) = (self.cur_len(), Self::rows_h(ui));
                            self.cur().set(index, len, h, ui.now, ui.motion);
                            return true;
                        }
                        let li = usize::from(list);
                        if li < 3 && li == self.section {
                            let (len, h) = (self.list_len(li), Self::rows_h(ui));
                            self.lists[li].set(index, len, h, ui.now, ui.motion);
                            let keys = self.keys_of(li);
                            self.lists[li].remember(&keys);
                        }
                        true
                    }
                    (
                        MouseEventKind::ScrollDown | MouseEventKind::ScrollUp,
                        Some(HitId::Scroll(1) | HitId::Row { .. }),
                    ) => {
                        self.step(
                            if m.kind == MouseEventKind::ScrollDown {
                                1
                            } else {
                                -1
                            },
                            ui,
                        );
                        true
                    }
                    _ => false,
                }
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
                if k.modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    || k.kind == KeyEventKind::Repeat
                        && !matches!(
                            k.code,
                            KeyCode::Up | KeyCode::Down | KeyCode::Char('j' | 'k')
                        )
                {
                    return false;
                }
                if self.signed == Some(false) {
                    if matches!(k.code, KeyCode::Char('l' | 'L')) {
                        self.login.start(ui.now);
                        fx.push(Effect::Cloud(CloudReq::Login));
                        return true;
                    }
                    return false;
                }
                if !self.signed_in() {
                    return false;
                }
                let nav = self.focus == Focus::Nav && self.sharing.is_none();
                match k.code {
                    KeyCode::Up | KeyCode::Char('k') if nav => {
                        self.goto(self.section.saturating_sub(1), ui, fx)
                    }
                    KeyCode::Down | KeyCode::Char('j') if nav => {
                        self.goto(self.section + 1, ui, fx)
                    }
                    KeyCode::Up | KeyCode::Char('k') => self.step(-1, ui),
                    KeyCode::Down | KeyCode::Char('j') => self.step(1, ui),
                    KeyCode::PageUp => self.step(-8, ui),
                    KeyCode::PageDown => self.step(8, ui),
                    KeyCode::Tab => {
                        if self.section == 3 && self.focus == Focus::Content && !self.tokens_focus {
                            self.tokens_focus = true;
                        } else {
                            self.tokens_focus = false;
                            self.set_focus(if self.focus == Focus::Nav {
                                Focus::Content
                            } else {
                                Focus::Nav
                            });
                        }
                    }
                    KeyCode::Right if nav => self.set_focus(Focus::Content),
                    KeyCode::Left | KeyCode::Esc if self.sharing.is_some() => self.sharing = None,
                    KeyCode::Left | KeyCode::Esc if self.focus == Focus::Content => {
                        self.set_focus(Focus::Nav)
                    }
                    KeyCode::Enter => match self.section {
                        0 if self.sharing.is_none() && self.focus == Focus::Content => {
                            return self.open_project(fx);
                        }
                        2 if self.focus == Focus::Content => {
                            let Some(v) = self
                                .snap
                                .as_ref()
                                .and_then(|s| s.invites.get(self.lists[2].sel))
                            else {
                                return false;
                            };
                            fx.push(Effect::Cloud(CloudReq::AcceptInvite(v.id.clone())));
                        }
                        _ => self.set_focus(Focus::Content),
                    },
                    KeyCode::Char('s') if self.section == 0 && self.sharing.is_none() => {
                        self.set_focus(Focus::Content);
                        return self.open_sharing(ui, fx);
                    }
                    KeyCode::Char('a') if self.sharing.is_some() => {
                        let id = self
                            .sharing
                            .as_ref()
                            .map(|s| s.id.clone())
                            .unwrap_or_default();
                        self.share_prompt(id, fx);
                    }
                    KeyCode::Char('D') if self.sharing.is_some() => {
                        let Some(s) = &self.sharing else { return false };
                        let Some(m) = s.members.get(s.nav.sel) else {
                            return false;
                        };
                        fx.push(Effect::Modal(Modal::Confirm {
                            title: "Remove member".into(),
                            body: format!(
                                "remove {} from {}?",
                                clean(
                                    if m.email.is_empty() {
                                        &m.name
                                    } else {
                                        &m.email
                                    },
                                    40
                                ),
                                clean(&s.name, 40)
                            ),
                            yes: Box::new(Effect::Cloud(CloudReq::RemoveMember {
                                id: s.id.clone(),
                                user_id: m.user_id.clone(),
                            })),
                        }));
                    }
                    KeyCode::Char('n') if self.section == 0 => self.new_project(false, fx),
                    KeyCode::Char('N') if self.section == 0 => self.new_project(true, fx),
                    KeyCode::Char('c') if self.section == 0 && self.sharing.is_none() => {
                        return self.cloud_start(false, fx);
                    }
                    KeyCode::Char('m') if self.section == 0 && self.sharing.is_none() => {
                        return self.cloud_start(true, fx);
                    }
                    KeyCode::Char('e') if self.section == 1 => {
                        let Some(m) = self
                            .snap
                            .as_ref()
                            .and_then(|s| s.machines.get(self.lists[1].sel))
                        else {
                            return false;
                        };
                        fx.push(rename_machine(m));
                    }
                    KeyCode::Char('D') if self.section == 1 => self.revoke_machine(fx),
                    KeyCode::Char('D') if self.section == 3 && self.tokens_focus => {
                        let Some(tok) = self.tokens.as_ref().and_then(|t| t.get(self.tok.sel))
                        else {
                            return false;
                        };
                        fx.push(Effect::Modal(Modal::Confirm {
                            title: "Revoke cache token".into(),
                            body: format!(
                                "revoke {}? builds using it lose cache access.",
                                clean(&tok.name, 40)
                            ),
                            yes: Box::new(Effect::Cloud(CloudReq::RevokeCacheToken(
                                tok.id.clone(),
                            ))),
                        }));
                    }
                    KeyCode::Char('p') if self.section == 3 => {
                        let Some(ns) = self
                            .usage
                            .as_ref()
                            .and_then(|u| u.namespaces.get(self.ns.sel))
                        else {
                            return false;
                        };
                        fx.push(Effect::Modal(Modal::Confirm {
                            title: "Purge namespace".into(),
                            body: format!("delete everything cached under {}?", clean(ns, 40)),
                            yes: Box::new(Effect::Cloud(CloudReq::CachePurge(Some(ns.clone())))),
                        }));
                    }
                    KeyCode::Char('P') if self.section == 3 => {
                        fx.push(Effect::Modal(Modal::Confirm {
                            title: "Purge build cache".into(),
                            body: "delete every namespace of your build cache? builds start cold until it fills again.".into(),
                            yes: Box::new(Effect::Cloud(CloudReq::CachePurge(None))),
                        }));
                    }
                    KeyCode::Char('O') => match &self.pricing {
                        Some(p) => fx.push(Effect::OpenUrl(p.clone())),
                        None => return false,
                    },
                    KeyCode::Char('r' | 'R') => self.fetch(ui, fx),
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
        match self.signed {
            None => {
                let mut c =
                    LoadCard::new("Loading your account", self.loading.unwrap_or(self.started));
                c.steps = vec![("contacting proj cloud", StepState::Active)];
                c.done = u64::from(self.loading.is_some());
                c.unit = "request in flight";
                c.draw(f, area, t, ui.now);
            }
            Some(false) => self.draw_signed_out(f, area, t),
            Some(true) => {
                self.refit_lists(ui);
                let (nav, body) = if area.width >= SPLIT_MIN_W {
                    (
                        Some(Rect::new(area.x, area.y, NAV_W, area.height)),
                        Rect::new(area.x + NAV_W, area.y, area.width - NAV_W, area.height),
                    )
                } else {
                    (None, area)
                };
                if let Some(n) = nav {
                    let col = split_rows(n, &[(IDENTITY_H, 0), (SECTIONS_MIN, 1)]);
                    self.draw_identity(f, col[0], ui, &mut map);
                    self.draw_sections(f, col[1], ui, &mut map);
                }
                if self.sharing.is_some() {
                    self.draw_sharing(f, body, ui, &mut map);
                } else {
                    match self.section {
                        0 => self.draw_projects(f, body, ui, &mut map),
                        1 => self.draw_machines(f, body, ui, &mut map),
                        2 => self.draw_invites(f, body, ui, &mut map),
                        3 => self.draw_cache(f, body, ui, &mut map),
                        _ => self.draw_plan(f, body, ui, &mut map),
                    }
                }
            }
        }
        map
    }

    fn deadline(&self, ui: &Ui) -> Option<Instant> {
        if !ui.focused {
            return None;
        }
        let now = ui.now;
        let mut v = Vec::new();
        let moving = self.nav.moving(now)
            || self.lists.iter().any(|l| l.moving(now))
            || self.ns.moving(now)
            || self.tok.moving(now)
            || self.sharing.as_ref().is_some_and(|s| s.nav.moving(now));
        if moving {
            v.push(now + FRAME);
        }
        if let Some(d) = self.login.deadline(now, true) {
            v.push(d);
        }
        if self.signed.is_none() {
            v.push(next_spin(self.loading.unwrap_or(self.started), now, SPIN));
        }
        v.into_iter().min()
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
        let keys = match (self.signed, self.sharing.is_some(), self.section) {
            (Some(false), _, _) => vec![("l", "sign in")],
            (Some(true), true, _) => vec![("a", "add member"), ("D", "remove"), ("esc", "back")],
            (Some(true), false, 0) => vec![
                ("enter", "open"),
                ("s", "share"),
                ("c", "host"),
                ("m", "mount"),
                ("n", "new"),
            ],
            (Some(true), false, 1) => vec![("e", "rename"), ("D", "revoke"), ("tab", "pane")],
            (Some(true), false, 2) => vec![("enter", "accept"), ("tab", "pane")],
            (Some(true), false, 3) => vec![
                ("p", "purge"),
                ("P", "purge all"),
                ("D", "revoke token"),
                ("tab", "pane"),
            ],
            (Some(true), false, _) => vec![("O", "pricing"), ("r", "refresh")],
            _ => vec![],
        };
        Hint {
            keys,
            mouse: self.signed == Some(true),
            captures_text: false,
            busy: self.loading.is_some(),
        }
    }

    fn status(&self, _ui: &Ui, _up: Option<Duration>) -> HeaderStatus {
        let mut s = HeaderStatus::default();
        let Some(snap) = self.snap.as_ref().filter(|_| self.signed_in()) else {
            return s;
        };
        if let Some(me) = &snap.me {
            let plan = me
                .plan
                .name
                .as_deref()
                .map_or_else(|| "none".to_owned(), |n| clean(n, 20));
            s.top.push(match me.plan.state.as_str() {
                "active" => Seg::kv("plan", Tone::Ok, plan),
                "read_only" => Seg::kv("plan", Tone::Err, format!("{plan}, read only")),
                other => Seg::kv(
                    "plan",
                    Tone::Accent,
                    format!("{plan}, {}", clean(other, 20)),
                ),
            });
        }
        s.sub_key = Some("account");
        if !snap.who.email.is_empty() {
            s.sub.push(clean(&snap.who.email, 60));
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        cloud::api::{Invite, MachineInfo, Me, PlanInfo, ProjectSummary, Usage, UserInfo},
        config::Dirs,
        settings::{Motion, Theme as ThemePref, UiPrefs},
        tui::{
            app::{route::Scope, settings::Settings},
            theme::Depth,
        },
    };
    use ratatui::{
        Terminal,
        backend::TestBackend,
        crossterm::event::{KeyEvent, KeyEventState},
    };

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
                Dirs::under(&std::env::temp_dir().join("proj-account-test")),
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

    fn snapshot() -> Snapshot {
        let mk = |id: &str, name: &str, current: bool| MachineInfo {
            id: id.into(),
            name: name.into(),
            os: "macos".into(),
            arch: "arm64".into(),
            created_at: String::new(),
            last_seen_at: None,
            current,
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
            machines: vec![mk("m1", "mac", true), mk("m2", "vm-1", false)],
            projects: vec![ProjectSummary {
                id: "p1".into(),
                name: "myapp".into(),
                mode: "cloud".into(),
                role: "owner".into(),
                owner_email: "zak@example.com".into(),
                storage_bytes: 1 << 30,
                host_online: true,
                created_at: String::new(),
            }],
            invites: vec![Invite {
                id: "i1".into(),
                project_id: "p9".into(),
                project_name: "infra".into(),
                role: "viewer".into(),
                invited_by: "ana@example.com".into(),
                created_at: String::new(),
                expires_at: String::new(),
            }],
            errors: Vec::new(),
        }
    }

    fn loaded(e: &Env, w: u16, h: u16) -> (AccountView, Fx) {
        let u = ui(e, Rect::new(0, 0, w, h));
        let mut v = AccountView::new(e.epoch);
        let mut fx = Fx::new(1);
        v.update(
            &Msg::Data(Data::Cloud(1, CloudResp::Overview(Box::new(snapshot())))),
            &u,
            &mut fx,
        );
        (v, fx)
    }

    fn mouse(kind: MouseEventKind, id: HitId) -> Msg {
        Msg::Mouse(
            ratatui::crossterm::event::MouseEvent {
                kind,
                column: 1,
                row: 1,
                modifiers: KeyModifiers::NONE,
            },
            Some(id),
        )
    }

    #[test]
    fn account_is_the_management_area_with_no_dashboard_in_front() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 160, 50));
        let mut v = AccountView::new(e.epoch);
        let mut fx = Fx::new(1);
        v.update(&Msg::Shown, &u, &mut fx);
        assert!(
            fx.list
                .iter()
                .any(|x| matches!(x, Effect::Cloud(CloudReq::Overview)))
        );
        assert!(
            !fx.list
                .iter()
                .any(|x| matches!(x, Effect::Cloud(CloudReq::Activity(_)))),
            "the activity chart belongs to Home"
        );
        v.update(
            &Msg::Data(Data::Cloud(1, CloudResp::Overview(Box::new(snapshot())))),
            &u,
            &mut fx,
        );
        let s = screen(&mut v, &u, 160, 50);
        for want in [
            "Projects",
            "Machines",
            "Invites",
            "Build cache",
            "Plan & usage",
            "myapp",
            "zak@example.com",
        ] {
            assert!(s.contains(want), "{want}:\n{s}");
        }
        for gone in ["Welcome back", "Quick actions", "manage"] {
            assert!(!s.contains(gone), "{gone} is Home's, not Account's:\n{s}");
        }
        assert!(
            !v.update(&key(KeyCode::Esc), &u, &mut fx),
            "esc on the page list climbs the breadcrumb in the shell"
        );
        assert_eq!(v.hint(&u).keys.first(), Some(&("enter", "open")));
    }

    #[test]
    fn a_pane_background_click_focuses_it_and_the_wheel_scrolls_the_pane_under_the_pointer() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 100, 24));
        let (mut v, mut fx) = loaded(&e, 100, 24);
        fx.list.clear();
        assert_eq!(v.focus, Focus::Nav);
        assert!(v.update(
            &mouse(MouseEventKind::Down(MouseButton::Left), HitId::Scroll(1)),
            &u,
            &mut fx
        ));
        assert_eq!(
            v.focus,
            Focus::Content,
            "the background of the list pane focuses it"
        );
        assert!(fx.list.is_empty(), "and opens nothing");
        v.update(
            &mouse(MouseEventKind::Down(MouseButton::Left), HitId::Scroll(0)),
            &u,
            &mut fx,
        );
        assert_eq!(v.focus, Focus::Nav);
        v.goto(1, &u, &mut fx);
        let before = (v.focus, v.section);
        v.update(
            &mouse(MouseEventKind::ScrollDown, HitId::Row { list: 1, index: 0 }),
            &u,
            &mut fx,
        );
        assert_eq!(
            v.lists[1].sel, 1,
            "the wheel over the machines list moves it"
        );
        assert_eq!(
            (v.focus, v.section),
            before,
            "and leaves the focus on the page list"
        );
        assert!(
            !v.update(
                &mouse(MouseEventKind::ScrollDown, HitId::Scroll(0)),
                &u,
                &mut fx
            ),
            "the page list does not scroll the content"
        );
        v.update(
            &mouse(
                MouseEventKind::Down(MouseButton::Left),
                HitId::Row { list: 1, index: 0 },
            ),
            &u,
            &mut fx,
        );
        v.update(
            &mouse(
                MouseEventKind::Down(MouseButton::Left),
                HitId::Row { list: 1, index: 0 },
            ),
            &u,
            &mut fx,
        );
        assert!(
            fx.list.is_empty(),
            "clicks select; the shell turns a double click into enter"
        );
    }

    #[test]
    fn projects_start_cloud_sessions_hosting_only_relay_projects_and_asking_for_folders() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 120, 30));
        let (mut v, mut fx) = loaded(&e, 120, 30);
        fx.list.clear();
        v.update(&key(KeyCode::Char('m')), &u, &mut fx);
        assert!(
            matches!(fx.list.pop(), Some(Effect::Modal(Modal::Folder(ask))) if ask.title() == "Mount myapp where?"),
            "a mount asks where"
        );
        v.update(&key(KeyCode::Char('c')), &u, &mut fx);
        assert!(
            matches!(fx.list.pop(), Some(Effect::Toast(Toast::Warn(w))) if w.contains("stored on proj cloud")),
            "a cloud project is mounted, not hosted"
        );
        if let Some(s) = v.snap.as_mut() {
            s.projects[0].mode = "relay".into();
        }
        v.update(&key(KeyCode::Char('c')), &u, &mut fx);
        assert!(
            matches!(fx.list.pop(), Some(Effect::Modal(Modal::Folder(ask))) if ask.title() == "Host myapp from which folder?"),
            "no folder here yet: it asks"
        );
        v.local.by_id.insert("p1".into(), "/src/myapp".into());
        v.update(&key(KeyCode::Char('c')), &u, &mut fx);
        assert!(
            matches!(fx.list.pop(), Some(Effect::StartCloud(CloudStart::Host { root, name })) if root.ends_with("myapp") && name == "myapp")
        );
        let s = screen(&mut v, &u, 120, 30);
        assert!(
            s.contains("Projects") && s.contains("c host") && s.contains('╭'),
            "open sections: {s}"
        );
    }

    #[test]
    fn the_left_column_stacks_the_identity_over_the_focused_sections_and_the_open_section_fills_the_rest()
     {
        let e = env();
        let (mut v, mut fx) = loaded(&e, 135, 30);
        let u = ui(&e, Rect::new(0, 0, 135, 30));
        let paint = |v: &mut AccountView| {
            let mut term = Terminal::new(TestBackend::new(135, 30)).unwrap();
            term.draw(|f| {
                v.draw(f, f.area(), &u);
            })
            .unwrap();
            term.backend().buffer().clone()
        };
        let b = paint(&mut v);
        let row = |y: u16| (0..135).map(|x| b[(x, y)].symbol()).collect::<String>();
        let t = &u.theme;
        assert!(row(0).starts_with("╭─ Account "), "{}", row(0));
        assert_eq!(
            b[(30, 0)].symbol(),
            "╭",
            "the open section starts after 30 columns"
        );
        assert!(row(0).contains("Projects") && row(0).contains("1 · c host · m mount"));
        assert!(row(6).starts_with("╭─ Sections "), "{}", row(6));
        assert!(row(1).contains("zak@example.com") && row(2).contains("pro · active"));
        assert_eq!(
            b[(29, 29)].symbol(),
            "╯",
            "the left column reaches the foot"
        );
        assert_eq!(
            b[(134, 29)].symbol(),
            "╯",
            "and the open section the far corner"
        );
        assert_eq!(
            b[(0, 6)].fg,
            t.accent.fg.unwrap(),
            "the section list holds focus"
        );
        assert_eq!(b[(30, 0)].fg, t.faint.fg.unwrap());
        assert_eq!(b[(0, 0)].fg, t.faint.fg.unwrap());
        v.update(&key(KeyCode::Tab), &u, &mut fx);
        let b = paint(&mut v);
        assert_eq!(
            b[(30, 0)].fg,
            t.accent.fg.unwrap(),
            "tab hands the focus to the section"
        );
        assert_eq!(b[(0, 6)].fg, t.faint.fg.unwrap());
    }

    #[test]
    fn the_header_status_names_the_plan_and_the_account_as_key_value_pairs() {
        let e = env();
        let (v, _) = loaded(&e, 120, 30);
        let u = ui(&e, Rect::new(0, 0, 120, 30));
        let s = v.status(&u, None);
        assert_eq!(s.top, vec![Seg::kv("plan", Tone::Ok, "pro")]);
        assert_eq!(s.sub_key, Some("account"));
        assert_eq!(s.sub, ["zak@example.com"]);
    }

    fn screen(v: &mut AccountView, u: &Ui, w: u16, h: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| {
            v.draw(f, Rect::new(0, 0, w, h), u);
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
    fn not_signed_in_shows_the_login_card_and_l_starts_the_device_flow() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 80, 20));
        let mut v = AccountView::new(e.epoch);
        let mut fx = Fx::new(1);
        v.update(
            &Msg::Data(Data::Cloud(1, CloudResp::NotSignedIn)),
            &u,
            &mut fx,
        );
        assert!(screen(&mut v, &u, 80, 20).contains("Sign in to proj cloud"));
        v.update(&key(KeyCode::Char('L')), &u, &mut fx);
        assert!(matches!(
            fx.list.pop(),
            Some(Effect::Cloud(CloudReq::Login))
        ));
        assert!(v.login.active && !v.hint(&u).mouse);
        v.update(
            &Msg::Data(Data::Cloud(
                1,
                CloudResp::LoggedIn("zak@example.com".into()),
            )),
            &u,
            &mut fx,
        );
        assert!(!v.login.active);
        assert!(
            fx.list
                .iter()
                .any(|x| matches!(x, Effect::Cloud(CloudReq::Overview))),
            "sign in triggers a fresh fetch"
        );
    }

    #[test]
    fn a_shorter_window_keeps_the_selected_project_in_view() {
        let e = env();
        let (mut v, _) = loaded(&e, 100, 40);
        let proto = v.snap.as_ref().unwrap().projects[0].clone();
        if let Some(s) = v.snap.as_mut() {
            s.projects = (0..30)
                .map(|i| ProjectSummary {
                    id: format!("p{i}"),
                    name: format!("proj-{i:02}"),
                    ..proto.clone()
                })
                .collect();
        }
        let tall = ui(&e, Rect::new(0, 0, 100, 40));
        v.lists[0].set(25, 30, AccountView::rows_h(&tall), tall.now, Motion::Off);
        let mut short = ui(&e, Rect::new(0, 0, 100, 12));
        short.motion = Motion::Off;
        let s = screen(&mut v, &short, 100, 12);
        assert!(s.contains("proj-25"), "the selection stays on screen:\n{s}");
    }

    #[test]
    fn the_sign_in_card_wraps_its_text_sizes_to_it_and_sits_in_the_middle() {
        let e = env();
        for (w, h) in [(120u16, 34u16), (80, 24), (44, 12), (36, 6)] {
            let u = ui(&e, Rect::new(0, 0, w, h));
            let mut v = AccountView::new(e.epoch);
            let mut fx = Fx::new(1);
            v.update(
                &Msg::Data(Data::Cloud(1, CloudResp::NotSignedIn)),
                &u,
                &mut fx,
            );
            let s = screen(&mut v, &u, w, h);
            let rows: Vec<&str> = s.lines().collect();
            let flat = rows.join(" ");
            if h >= 12 {
                for word in ["projects,", "sharing", "build", "cache", "need", "account"] {
                    assert!(flat.contains(word), "{w}x{h} lost {word}:\n{s}");
                }
                assert_eq!(
                    flat.matches("acco").count(),
                    flat.matches("account").count(),
                    "{w}x{h} no word is cut:\n{s}"
                );
            }
            assert!(flat.contains("L sign in"), "{w}x{h}:\n{s}");
            let top = rows.iter().position(|r| r.contains('╭')).unwrap();
            let bottom = rows.iter().position(|r| r.contains('╰')).unwrap();
            let (above, below) = (top, rows.len() - 1 - bottom);
            assert!(above.abs_diff(below) <= 1, "{w}x{h} centred:\n{s}");
            let inside = &rows[top + 1..bottom];
            let gaps = inside
                .iter()
                .filter(|r| r.trim_matches(['│', ' ']).is_empty())
                .count();
            assert!(gaps <= 1, "{w}x{h} one gap before the key line:\n{s}");
            assert!(
                inside
                    .last()
                    .is_some_and(|r| r.contains("proj login") || r.contains("L sign in")),
                "{w}x{h} the key line closes the card:\n{s}"
            );
        }
        let u = ui(&e, Rect::new(0, 0, 44, 12));
        let mut v = AccountView::new(e.epoch);
        let mut fx = Fx::new(1);
        v.update(
            &Msg::Data(Data::Cloud(1, CloudResp::NotSignedIn)),
            &u,
            &mut fx,
        );
        let s = screen(&mut v, &u, 44, 12);
        assert!(
            s.contains("projects, sharing and the build") && s.contains("cache need an account"),
            "the sentence wraps whole at 44 columns:\n{s}"
        );
    }

    #[test]
    fn the_sections_show_their_panes_and_enter_opens_the_selected_project() {
        let e = env();
        let (mut v, mut fx) = loaded(&e, 100, 24);
        let u = ui(&e, Rect::new(0, 0, 100, 24));
        let s = screen(&mut v, &u, 100, 24);
        for want in [
            "Projects",
            "Machines",
            "Invites",
            "Build cache",
            "Plan & usage",
            "myapp",
            "zak@example.com",
        ] {
            assert!(s.contains(want), "{want}:\n{s}");
        }
        v.update(&key(KeyCode::Enter), &u, &mut fx);
        assert_eq!(v.focus, Focus::Content, "enter moves into the list first");
        v.update(&key(KeyCode::Enter), &u, &mut fx);
        match fx.list.pop() {
            Some(Effect::OpenProject(p)) => {
                assert_eq!((p.id.as_deref(), p.name.as_str()), (Some("p1"), "myapp"))
            }
            _ => panic!("enter on a project opens it"),
        }
        v.update(&key(KeyCode::Esc), &u, &mut fx);
        v.update(&key(KeyCode::Down), &u, &mut fx);
        assert!(screen(&mut v, &u, 100, 24).contains("mac (this machine)"));
    }

    #[test]
    fn revoking_the_machine_in_use_needs_two_confirmations() {
        let e = env();
        let (mut v, mut fx) = loaded(&e, 100, 24);
        let u = ui(&e, Rect::new(0, 0, 100, 24));
        v.update(&key(KeyCode::Down), &u, &mut fx);
        v.update(&key(KeyCode::Char('D')), &u, &mut fx);
        match fx.list.pop() {
            Some(Effect::Modal(Modal::Confirm { yes, .. })) => match *yes {
                Effect::Modal(Modal::Confirm { body, yes, .. }) => {
                    assert!(body.contains("mac") && body.contains("anyway"), "{body}");
                    assert!(
                        matches!(*yes, Effect::Cloud(CloudReq::RevokeMachine { ref id }) if id == "m1")
                    );
                }
                _ => panic!("the current machine asks twice"),
            },
            _ => panic!("D opens a confirm"),
        }
        v.update(&key(KeyCode::Tab), &u, &mut fx);
        v.update(&key(KeyCode::Down), &u, &mut fx);
        v.update(&key(KeyCode::Char('D')), &u, &mut fx);
        match fx.list.pop() {
            Some(Effect::Modal(Modal::Confirm { yes, .. })) => assert!(
                matches!(*yes, Effect::Cloud(CloudReq::RevokeMachine { ref id }) if id == "m2"),
                "another machine asks once"
            ),
            _ => panic!("D opens a confirm"),
        }
    }

    #[test]
    fn sharing_lists_members_and_sessions_and_adds_and_removes_through_prompts() {
        let e = env();
        let (mut v, mut fx) = loaded(&e, 100, 24);
        let u = ui(&e, Rect::new(0, 0, 100, 24));
        v.update(&key(KeyCode::Tab), &u, &mut fx);
        v.update(&key(KeyCode::Char('s')), &u, &mut fx);
        assert!(
            fx.list
                .iter()
                .any(|x| matches!(x, Effect::Cloud(CloudReq::Members(id)) if id == "p1"))
        );
        assert!(
            fx.list
                .iter()
                .any(|x| matches!(x, Effect::Cloud(CloudReq::Sessions(id)) if id == "p1"))
        );
        let m = Member {
            user_id: "u2".into(),
            email: "ana@example.com".into(),
            name: "Ana".into(),
            role: "editor".into(),
        };
        v.update(
            &Msg::Data(Data::Cloud(2, CloudResp::Members("p1".into(), vec![m]))),
            &u,
            &mut fx,
        );
        v.update(
            &Msg::Data(Data::Cloud(
                3,
                CloudResp::Sessions(
                    "p1".into(),
                    vec![SessionRow {
                        machine: "vm-1".into(),
                        via: "direct".into(),
                        git_claim: true,
                        ..SessionRow::default()
                    }],
                ),
            )),
            &u,
            &mut fx,
        );
        let s = screen(&mut v, &u, 100, 24);
        for want in [
            "Sharing · myapp",
            "ana@example.com",
            "editor",
            "Live sessions",
            "vm-1",
            "git",
        ] {
            assert!(s.contains(want), "{want}:\n{s}");
        }
        fx.list.clear();
        v.update(&key(KeyCode::Char('a')), &u, &mut fx);
        match fx.list.pop() {
            Some(Effect::Modal(Modal::Text { submit, .. })) => {
                assert!(
                    matches!(submit("bo@example.com".into()), Effect::Cloud(CloudReq::AddMember { ref role, .. }) if role == "viewer")
                );
                assert!(
                    matches!(submit("bo@example.com editor".into()), Effect::Cloud(CloudReq::AddMember { ref role, .. }) if role == "editor")
                );
                assert!(matches!(
                    submit("bo@example.com boss".into()),
                    Effect::Toast(Toast::Warn(_))
                ));
                assert!(matches!(submit("".into()), Effect::Toast(Toast::Warn(_))));
            }
            _ => panic!("a opens the share prompt"),
        }
        v.update(&key(KeyCode::Char('D')), &u, &mut fx);
        assert!(
            matches!(fx.list.pop(), Some(Effect::Modal(Modal::Confirm { yes, .. })) if matches!(*yes, Effect::Cloud(CloudReq::RemoveMember { ref user_id, .. }) if user_id == "u2"))
        );
        v.update(&key(KeyCode::Esc), &u, &mut fx);
        assert!(v.sharing.is_none());
    }

    #[test]
    fn the_build_cache_section_asks_for_usage_and_tokens_and_purges_with_a_confirm() {
        let e = env();
        let (mut v, mut fx) = loaded(&e, 100, 30);
        let u = ui(&e, Rect::new(0, 0, 100, 30));
        v.update(&key(KeyCode::Down), &u, &mut fx);
        v.update(&key(KeyCode::Down), &u, &mut fx);
        fx.list.clear();
        v.update(&key(KeyCode::Down), &u, &mut fx);
        assert_eq!(v.section, 3);
        assert!(
            fx.list
                .iter()
                .any(|x| matches!(x, Effect::Cloud(CloudReq::CacheUsage)))
        );
        assert!(
            fx.list
                .iter()
                .any(|x| matches!(x, Effect::Cloud(CloudReq::CacheTokens)))
        );
        let usage = CacheUsage {
            bytes: 3 << 30,
            deduped_bytes: 1 << 30,
            quota: 10 << 30,
            entries: 120,
            namespaces: vec!["cargo".into(), "gradle".into()],
            last_prune_at: None,
        };
        v.update(
            &Msg::Data(Data::Cloud(5, CloudResp::CacheUsage(usage))),
            &u,
            &mut fx,
        );
        let tok = CacheToken {
            id: "t1".into(),
            name: "ci".into(),
            created_at: String::new(),
            last_used_at: None,
        };
        v.update(
            &Msg::Data(Data::Cloud(6, CloudResp::CacheTokens(vec![tok]))),
            &u,
            &mut fx,
        );
        let s = screen(&mut v, &u, 100, 30);
        for want in [
            "usage",
            "3.0 GiB / 10 GiB",
            "entries",
            "120",
            "cargo",
            "gradle",
            "ci",
            "never used",
        ] {
            assert!(s.contains(want), "{want}:\n{s}");
        }
        fx.list.clear();
        v.update(&key(KeyCode::Char('p')), &u, &mut fx);
        assert!(
            matches!(fx.list.pop(), Some(Effect::Modal(Modal::Confirm { yes, .. })) if matches!(*yes, Effect::Cloud(CloudReq::CachePurge(Some(ref n))) if n == "cargo"))
        );
        v.update(&key(KeyCode::Char('P')), &u, &mut fx);
        assert!(
            matches!(fx.list.pop(), Some(Effect::Modal(Modal::Confirm { yes, .. })) if matches!(*yes, Effect::Cloud(CloudReq::CachePurge(None))))
        );
        v.update(
            &Msg::Data(Data::Cloud(
                7,
                CloudResp::Done {
                    what: "purge build cache",
                },
            )),
            &u,
            &mut fx,
        );
        assert!(
            fx.list
                .iter()
                .any(|x| matches!(x, Effect::Cloud(CloudReq::CacheUsage))),
            "a purge refreshes the usage"
        );
    }

    #[test]
    fn a_missing_cache_endpoint_shows_why_instead_of_a_toast() {
        let e = env();
        let (mut v, mut fx) = loaded(&e, 100, 24);
        let u = ui(&e, Rect::new(0, 0, 100, 24));
        v.goto(3, &u, &mut fx);
        v.update(
            &Msg::Data(Data::Cloud(
                2,
                CloudResp::Failed {
                    what: "build cache usage",
                    err: "HTTP 404".into(),
                },
            )),
            &u,
            &mut fx,
        );
        assert!(screen(&mut v, &u, 100, 24).contains("build cache usage: HTTP 404"));
    }

    #[test]
    fn the_plan_pane_shows_usage_bars_and_o_opens_pricing() {
        let e = env();
        let (mut v, mut fx) = loaded(&e, 100, 24);
        let u = ui(&e, Rect::new(0, 0, 100, 24));
        v.goto(4, &u, &mut fx);
        let s = screen(&mut v, &u, 100, 24);
        for want in [
            "pro",
            "active",
            "storage",
            "2.0 GiB / 10 GiB",
            "https://proj.sh/pricing",
        ] {
            assert!(s.contains(want), "{want}:\n{s}");
        }
        fx.list.clear();
        v.update(&key(KeyCode::Char('O')), &u, &mut fx);
        assert!(
            matches!(fx.list.pop(), Some(Effect::OpenUrl(u)) if u == "https://proj.sh/pricing")
        );
    }

    #[test]
    fn an_invite_is_accepted_with_enter_from_the_list() {
        let e = env();
        let (mut v, mut fx) = loaded(&e, 100, 24);
        let u = ui(&e, Rect::new(0, 0, 100, 24));
        v.goto(2, &u, &mut fx);
        v.update(&key(KeyCode::Tab), &u, &mut fx);
        v.update(&key(KeyCode::Enter), &u, &mut fx);
        assert!(
            matches!(fx.list.pop(), Some(Effect::Cloud(CloudReq::AcceptInvite(id))) if id == "i1")
        );
    }

    #[test]
    fn a_refresh_keeps_the_selected_machine_and_cloud_actions_toast_and_refetch() {
        let e = env();
        let (mut v, mut fx) = loaded(&e, 100, 24);
        let u = ui(&e, Rect::new(0, 0, 100, 24));
        v.goto(1, &u, &mut fx);
        v.update(&key(KeyCode::Tab), &u, &mut fx);
        v.update(&key(KeyCode::Down), &u, &mut fx);
        let mut s = snapshot();
        s.machines.insert(0, s.machines[1].clone());
        s.machines[0].id = "m0".into();
        v.update(
            &Msg::Data(Data::Cloud(2, CloudResp::Overview(Box::new(s)))),
            &u,
            &mut fx,
        );
        assert_eq!(v.lists[1].sel, 2, "m2 moved down and kept its highlight");
        fx.list.clear();
        v.update(
            &Msg::Data(Data::Cloud(
                3,
                CloudResp::Done {
                    what: "revoke machine",
                },
            )),
            &u,
            &mut fx,
        );
        assert!(
            fx.list
                .iter()
                .any(|x| matches!(x, Effect::Toast(Toast::Ok(_))))
        );
        assert!(
            fx.list
                .iter()
                .any(|x| matches!(x, Effect::Cloud(CloudReq::Overview)))
        );
        v.update(
            &Msg::Data(Data::Cloud(
                4,
                CloudResp::Failed {
                    what: "revoke machine",
                    err: "nope".into(),
                },
            )),
            &u,
            &mut fx,
        );
        assert!(
            fx.list
                .iter()
                .any(|x| matches!(x, Effect::Toast(Toast::Err(m)) if m.contains("nope")))
        );
    }

    #[test]
    fn every_state_lays_out_at_every_size_without_panicking() {
        let e = env();
        for (w, h) in [(80, 24), (100, 30), (120, 40), (160, 50), (36, 8), (60, 12)] {
            let u = ui(&e, Rect::new(0, 0, w, h));
            let (mut v, mut fx) = loaded(&e, w, h);
            for section in 0..5 {
                v.goto(section, &u, &mut fx);
                screen(&mut v, &u, w, h);
            }
            v.goto(0, &u, &mut fx);
            v.open_sharing(&u, &mut fx);
            screen(&mut v, &u, w, h);
            let mut out = AccountView::new(e.epoch);
            screen(&mut out, &u, w, h);
            out.update(
                &Msg::Data(Data::Cloud(1, CloudResp::NotSignedIn)),
                &u,
                &mut fx,
            );
            screen(&mut out, &u, w, h);
        }
    }

    #[test]
    fn nothing_is_scheduled_when_settled_or_unfocused() {
        let e = env();
        let (v, _fx) = loaded(&e, 100, 24);
        let mut u = ui(&e, Rect::new(0, 0, 100, 24));
        assert_eq!(v.deadline(&u), None);
        u.focused = false;
        assert_eq!(v.deadline(&u), None);
    }

    #[test]
    fn text_prompts_build_the_right_requests() {
        let e = env();
        let (mut v, mut fx) = loaded(&e, 100, 24);
        let u = ui(&e, Rect::new(0, 0, 100, 24));
        v.update(&key(KeyCode::Tab), &u, &mut fx);
        v.update(&key(KeyCode::Char('n')), &u, &mut fx);
        match fx.list.pop() {
            Some(Effect::Modal(Modal::Text { submit, title, .. })) => {
                assert_eq!(title, "New cloud project");
                assert!(
                    matches!(submit("site".into()), Effect::Cloud(CloudReq::CreateProject { ref name, mode: ProjectMode::Cloud, .. }) if name == "site")
                );
                assert!(matches!(
                    submit(String::new()),
                    Effect::Toast(Toast::Warn(_))
                ));
            }
            _ => panic!("n opens a name prompt"),
        }
        v.update(&key(KeyCode::Char('N')), &u, &mut fx);
        match fx.list.pop() {
            Some(Effect::Modal(Modal::Text { submit, .. })) => assert!(matches!(
                submit("r".into()),
                Effect::Cloud(CloudReq::CreateProject {
                    mode: ProjectMode::Relay,
                    ..
                })
            )),
            _ => panic!("N opens a relay prompt"),
        }
    }
}
