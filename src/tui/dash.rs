// redraws only on change, and nothing runs while the terminal is unfocused

use super::{
    theme::{Depth, Theme},
    widgets::{Fill, bar, put, str_width},
};
use crate::cloud::{
    Account,
    api::{ApiError, MachineInfo, Me, ProjectSummary, agent, map_status},
};
use crossbeam_channel::{Receiver, Sender, after, bounded, never, select};
use ratatui::{
    buffer::Buffer,
    crossterm::{
        event::{
            self, DisableFocusChange, EnableFocusChange, Event, KeyCode, KeyEventKind, KeyModifiers,
        },
        execute,
    },
    layout::Rect,
    style::Style,
};
use serde_json::{Value, json};
use std::{io, thread, time::Duration};

pub const POLL: Duration = Duration::from_secs(5);
const POLL_MAX: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Account,
    Machines,
    Projects,
    Sessions,
}

impl Tab {
    pub const ALL: [Tab; 4] = [Tab::Account, Tab::Machines, Tab::Projects, Tab::Sessions];

    pub fn title(self) -> &'static str {
        match self {
            Tab::Account => "Account",
            Tab::Machines => "Machines",
            Tab::Projects => "Projects",
            Tab::Sessions => "Sessions",
        }
    }

    fn step(self, d: isize) -> Tab {
        let i = Tab::ALL.iter().position(|t| *t == self).unwrap_or(0) as isize;
        Tab::ALL[(i + d).rem_euclid(Tab::ALL.len() as isize) as usize]
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionRow {
    pub session: String,
    pub machine: String,
    pub user: String,
    pub role: String,
    // cloud, relay or direct
    pub via: String,
    pub rtt_us: Option<u64>,
    pub since: String,
    // this session holds the project's git claim
    pub git_claim: bool,
}

pub fn parse_session_row(v: &Value) -> SessionRow {
    let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    SessionRow {
        session: s("session"),
        machine: s("machine"),
        user: s("user"),
        role: s("role"),
        via: s("via"),
        rtt_us: v.get("rtt_us").and_then(Value::as_u64),
        since: s("since"),
        git_claim: ["git_claim", "holds_git_claim"]
            .iter()
            .any(|k| v.get(*k).and_then(Value::as_bool).unwrap_or(false)),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Fetched {
    pub me: Option<Me>,
    pub machines: Vec<MachineInfo>,
    pub projects: Vec<ProjectSummary>,
    pub watch: Option<String>,
    pub sessions: Vec<SessionRow>,
    pub errors: Vec<String>,
}

#[derive(Debug)]
pub enum Update {
    Data(Box<Fetched>),
    Revoked(String, Result<(), String>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cmd {
    Refresh,
    Revoke(String),
    Watch(Option<String>),
    Pause(bool),
    Stop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Left,
    Right,
    Tab,
    BackTab,
    Up,
    Down,
    Enter,
    Esc,
    Char(char),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Act {
    None,
    Redraw,
    Quit,
    Send(Cmd),
}

pub struct State {
    pub tab: Tab,
    pub current_machine: String,
    pub data: Fetched,
    pub loaded: bool,
    pub sel: [usize; 4],
    pub confirm: Option<String>,
    pub watch: Option<String>,
    pub status: String,
}

fn clamp(sel: usize, len: usize) -> usize {
    sel.min(len.saturating_sub(1))
}

impl State {
    pub fn new(current_machine: String) -> Self {
        Self {
            tab: Tab::Account,
            current_machine,
            data: Fetched::default(),
            loaded: false,
            sel: [0; 4],
            confirm: None,
            watch: None,
            status: String::new(),
        }
    }

    fn len(&self, t: Tab) -> usize {
        match t {
            Tab::Account => 0,
            Tab::Machines => self.data.machines.len(),
            Tab::Projects => self.data.projects.len(),
            Tab::Sessions => self.data.sessions.len(),
        }
    }

    fn idx(t: Tab) -> usize {
        Tab::ALL.iter().position(|x| *x == t).unwrap_or(0)
    }

    pub fn selected(&self, t: Tab) -> usize {
        self.sel[Self::idx(t)]
    }

    fn go(&mut self, t: Tab) -> Act {
        self.confirm = None;
        self.tab = t;
        Act::Redraw
    }

    pub fn on_key(&mut self, k: Key) -> Act {
        if let Some(id) = self.confirm.take() {
            return match k {
                Key::Char('y') | Key::Char('Y') => {
                    self.status = "revoking...".into();
                    Act::Send(Cmd::Revoke(id))
                }
                _ => {
                    self.status = "revoke cancelled".into();
                    Act::Redraw
                }
            };
        }
        match k {
            Key::Char('q') | Key::Esc => Act::Quit,
            Key::Right | Key::Tab => self.go(self.tab.step(1)),
            Key::Left | Key::BackTab => self.go(self.tab.step(-1)),
            Key::Char(c @ '1'..='4') => self.go(Tab::ALL[c as usize - '1' as usize]),
            Key::Char('u') => {
                self.status = "refreshing...".into();
                Act::Send(Cmd::Refresh)
            }
            Key::Up | Key::Down => {
                let i = Self::idx(self.tab);
                let len = self.len(self.tab);
                let next = if k == Key::Up {
                    self.sel[i].saturating_sub(1)
                } else {
                    self.sel[i] + 1
                };
                let next = clamp(next, len);
                if next == self.sel[i] {
                    return Act::None;
                }
                self.sel[i] = next;
                Act::Redraw
            }
            Key::Char('r') if self.tab == Tab::Machines => {
                match self.data.machines.get(self.selected(Tab::Machines)) {
                    Some(m) => {
                        self.confirm = Some(m.id.clone());
                        Act::Redraw
                    }
                    None => Act::None,
                }
            }
            Key::Enter if self.tab == Tab::Projects => {
                let Some(p) = self.data.projects.get(self.selected(Tab::Projects)) else {
                    return Act::None;
                };
                let id = p.id.clone();
                self.watch = Some(id.clone());
                self.data.sessions.clear();
                self.sel[Self::idx(Tab::Sessions)] = 0;
                self.tab = Tab::Sessions;
                Act::Send(Cmd::Watch(Some(id)))
            }
            _ => Act::None,
        }
    }

    pub fn apply(&mut self, u: Update) {
        match u {
            Update::Data(d) => {
                // sessions of a project that is no longer watched are stale
                if d.watch == self.watch || self.watch.is_none() {
                    self.data = *d;
                } else {
                    let keep = std::mem::take(&mut self.data.sessions);
                    self.data = *d;
                    self.data.sessions = keep;
                }
                self.loaded = true;
                if self.status == "refreshing..." {
                    self.status.clear();
                }
                for t in Tab::ALL {
                    let i = Self::idx(t);
                    self.sel[i] = clamp(self.sel[i], self.len(t));
                }
            }
            Update::Revoked(id, r) => match r {
                Ok(()) => {
                    self.data.machines.retain(|m| m.id != id);
                    self.sel[1] = clamp(self.sel[1], self.data.machines.len());
                    self.status = "machine revoked".into();
                }
                Err(e) => self.status = format!("revoke failed: {e}"),
            },
        }
    }
}

pub fn human_bytes(n: u64) -> String {
    const U: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

pub fn ratio(used: u64, quota: u64) -> f64 {
    if quota == 0 {
        0.0
    } else {
        (used as f64 / quota as f64).min(1.0)
    }
}

fn rtt_text(r: Option<u64>) -> String {
    r.map_or_else(|| "-".into(), |us| format!("{:.1} ms", us as f64 / 1000.0))
}

// ---- drawing ----

fn pad(s: &str, w: usize) -> String {
    let n = str_width(s);
    if n >= w {
        s.chars().take(w).collect()
    } else {
        format!("{s}{}", " ".repeat(w - n))
    }
}

fn row(buf: &mut Buffer, area: Rect, y: u16, cells: &[(&str, usize)], style: Style) {
    let mut x = area.x;
    for (text, w) in cells {
        put(buf, x, y, &pad(text, *w), area.right(), style);
        x += *w as u16 + 1;
    }
}

fn list_rows(
    buf: &mut Buffer,
    area: Rect,
    th: &Theme,
    st: &State,
    head: &[(&str, usize)],
    rows: &[(Vec<String>, Style)],
) {
    row(buf, area, area.y, head, th.dim);
    let sel = st.selected(st.tab);
    for (i, (cells, style)) in rows.iter().enumerate() {
        let y = area.y + 1 + i as u16;
        if y >= area.bottom() {
            break;
        }
        if i == sel {
            buf.set_style(Rect::new(area.x, y, area.width, 1), th.sel);
        }
        let parts: Vec<(&str, usize)> = cells
            .iter()
            .zip(head)
            .map(|(c, (_, w))| (c.as_str(), *w))
            .collect();
        row(buf, area, y, &parts, *style);
    }
}

fn empty_note(buf: &mut Buffer, area: Rect, th: &Theme, st: &State, text: &str) {
    let t = if st.loaded { text } else { "loading..." };
    put(buf, area.x, area.y + 1, t, area.right(), th.dim);
}

pub fn draw(buf: &mut Buffer, area: Rect, st: &State, th: &Theme) {
    let mut x = area.x + 1;
    x = put(buf, x, area.y, "proj dash", area.right(), th.accent) + 2;
    for (n, t) in Tab::ALL.iter().enumerate() {
        let label = format!("{} {}", n + 1, t.title());
        let style = if *t == st.tab { th.key } else { th.dim };
        x = put(buf, x, area.y, &label, area.right(), style) + 2;
    }
    let body = Rect::new(
        area.x + 1,
        area.y + 2,
        area.width.saturating_sub(2),
        area.height.saturating_sub(4),
    );
    match st.tab {
        Tab::Account => draw_account(buf, body, st, th),
        Tab::Machines => draw_machines(buf, body, st, th),
        Tab::Projects => draw_projects(buf, body, st, th),
        Tab::Sessions => draw_sessions(buf, body, st, th),
    }
    let foot = area.bottom().saturating_sub(1);
    let hint = match (&st.confirm, st.tab) {
        (Some(_), _) => "revoke this machine? y to confirm, any other key cancels",
        (None, Tab::Machines) => "left/right tabs  up/down select  r revoke  u refresh  q quit",
        (None, Tab::Projects) => {
            "left/right tabs  up/down select  enter sessions  u refresh  q quit"
        }
        (None, _) => "left/right tabs  up/down select  u refresh  q quit",
    };
    put(buf, area.x + 1, foot, hint, area.right(), th.dim);
    if !st.status.is_empty() {
        put(
            buf,
            area.x + 1,
            foot.saturating_sub(1),
            &st.status,
            area.right(),
            th.warn,
        );
    }
    for (i, e) in st.data.errors.iter().take(1).enumerate() {
        put(
            buf,
            area.x + 1,
            foot.saturating_sub(2 + i as u16),
            e,
            area.right(),
            th.err,
        );
    }
}

fn draw_account(buf: &mut Buffer, a: Rect, st: &State, th: &Theme) {
    let Some(me) = &st.data.me else {
        empty_note(buf, a, th, st, "no account data");
        return;
    };
    let plan = me.plan.name.clone().unwrap_or_else(|| "none".into());
    let (state_style, state_word) = match me.plan.state.as_str() {
        "active" => (th.ok, "active"),
        "read_only" => (th.warn, "read-only"),
        _ => (th.err, "no plan"),
    };
    put(
        buf,
        a.x,
        a.y,
        &format!("{} <{}>", me.user.name, me.user.email),
        a.right(),
        th.bold,
    );
    let x = put(
        buf,
        a.x,
        a.y + 1,
        &format!("plan {plan}  "),
        a.right(),
        th.text,
    );
    put(buf, x, a.y + 1, state_word, a.right(), state_style);
    for (n, (label, used, quota)) in [
        ("storage", me.usage.storage_bytes, me.usage.storage_quota),
        ("build cache", me.usage.cache_bytes, me.usage.cache_quota),
    ]
    .iter()
    .enumerate()
    {
        let y = a.y + 3 + n as u16 * 2;
        put(
            buf,
            a.x,
            y,
            &format!(
                "{label}: {} of {}",
                human_bytes(*used),
                if *quota == 0 {
                    "-".into()
                } else {
                    human_bytes(*quota)
                }
            ),
            a.right(),
            th.text,
        );
        bar(
            buf,
            Rect::new(a.x, y + 1, a.width.min(40), 1),
            ratio(*used, *quota),
            th,
            &Fill::Gradient,
        );
    }
}

fn draw_machines(buf: &mut Buffer, a: Rect, st: &State, th: &Theme) {
    if st.data.machines.is_empty() {
        empty_note(buf, a, th, st, "no machines");
        return;
    }
    let rows: Vec<_> = st
        .data
        .machines
        .iter()
        .map(|m| {
            let cur = m.current || m.id == st.current_machine;
            let seen = m.last_seen_at.clone().unwrap_or_else(|| "never".into());
            let style = if cur { th.accent } else { th.text };
            (
                vec![
                    if cur { "*".into() } else { String::new() },
                    m.name.clone(),
                    format!("{}/{}", m.os, m.arch),
                    seen,
                ],
                style,
            )
        })
        .collect();
    list_rows(
        buf,
        a,
        th,
        st,
        &[("", 1), ("NAME", 24), ("SYSTEM", 16), ("LAST SEEN", 26)],
        &rows,
    );
}

fn draw_projects(buf: &mut Buffer, a: Rect, st: &State, th: &Theme) {
    if st.data.projects.is_empty() {
        empty_note(
            buf,
            a,
            th,
            st,
            "no projects; create one with `proj cloud create NAME`",
        );
        return;
    }
    let rows: Vec<_> = st
        .data
        .projects
        .iter()
        .map(|p| {
            let host = if p.mode == "relay" {
                if p.host_online { "online" } else { "offline" }
            } else {
                "-"
            };
            let style = if p.mode == "relay" && !p.host_online {
                th.dim
            } else {
                th.text
            };
            (
                vec![
                    p.name.clone(),
                    p.mode.clone(),
                    p.role.clone(),
                    human_bytes(p.storage_bytes),
                    host.to_owned(),
                ],
                style,
            )
        })
        .collect();
    list_rows(
        buf,
        a,
        th,
        st,
        &[
            ("NAME", 24),
            ("MODE", 6),
            ("ROLE", 8),
            ("STORAGE", 10),
            ("HOST", 8),
        ],
        &rows,
    );
}

fn draw_sessions(buf: &mut Buffer, a: Rect, st: &State, th: &Theme) {
    let Some(id) = &st.watch else {
        put(
            buf,
            a.x,
            a.y,
            "pick a project in the Projects tab and press enter",
            a.right(),
            th.dim,
        );
        return;
    };
    let name = st
        .data
        .projects
        .iter()
        .find(|p| &p.id == id)
        .map_or(id.as_str(), |p| p.name.as_str());
    let holder = st.data.sessions.iter().find(|s| s.git_claim);
    let claim = holder.map_or("git claim: free".to_owned(), |s| {
        format!("git claim: held by {}", s.machine)
    });
    put(
        buf,
        a.x,
        a.y,
        &format!("{name}  {claim}"),
        a.right(),
        th.bold,
    );
    let inner = Rect::new(a.x, a.y + 1, a.width, a.height.saturating_sub(1));
    if st.data.sessions.is_empty() {
        empty_note(
            buf,
            inner,
            th,
            st,
            "no live sessions (sessions are visible to editors and owners)",
        );
        return;
    }
    let rows: Vec<_> = st
        .data
        .sessions
        .iter()
        .map(|s| {
            let via_style = if s.via == "direct" { th.ok } else { th.text };
            (
                vec![
                    s.machine.clone(),
                    s.user.clone(),
                    s.role.clone(),
                    s.via.clone(),
                    rtt_text(s.rtt_us),
                    if s.git_claim {
                        "git".into()
                    } else {
                        String::new()
                    },
                ],
                via_style,
            )
        })
        .collect();
    list_rows(
        buf,
        inner,
        th,
        st,
        &[
            ("MACHINE", 18),
            ("USER", 24),
            ("ROLE", 8),
            ("VIA", 7),
            ("RTT", 9),
            ("CLAIM", 5),
        ],
        &rows,
    );
}

// ---- data ----

pub(crate) fn fetch_sessions(account: &Account, id: &str) -> Result<Vec<SessionRow>, ApiError> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(ApiError::Local("unusable project id".into()));
    }
    let url = format!("{}/v1/projects/{id}/sessions", account.url);
    let mut resp = agent()
        .get(&url)
        .header("Authorization", format!("Bearer {}", account.token))
        .call()
        .map_err(|e| ApiError::Transport(format!("cannot reach {}: {e}", account.url)))?;
    let status = resp.status().as_u16();
    let text = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| ApiError::Transport(format!("reading the response failed: {e}")))?;
    if !(200..300).contains(&status) {
        return Err(map_status(&account.url, status, &text));
    }
    let v: Vec<Value> = serde_json::from_str(&text).map_err(|e| ApiError::Decode(e.to_string()))?;
    Ok(v.iter().map(parse_session_row).collect())
}

pub fn fetch(account: &Account, watch: Option<&str>) -> Fetched {
    let api = account.api();
    let mut f = Fetched {
        watch: watch.map(str::to_owned),
        ..Fetched::default()
    };
    match api.me() {
        Ok(m) => f.me = Some(m),
        Err(e) => f.errors.push(format!("account: {e}")),
    }
    match api.machines() {
        Ok(m) => f.machines = m,
        Err(e) => f.errors.push(format!("machines: {e}")),
    }
    match api.projects() {
        Ok(p) => f.projects = p,
        Err(e) => f.errors.push(format!("projects: {e}")),
    }
    if let Some(id) = watch {
        match fetch_sessions(account, id) {
            Ok(s) => f.sessions = s,
            Err(ApiError::Status { status: 403, .. }) => {}
            Err(e) => f.errors.push(format!("sessions: {e}")),
        }
    }
    f
}

// everything once, as json, for scripts and `--no-tui`
pub fn to_json(f: &Fetched, sessions: &[(String, Vec<SessionRow>)]) -> Value {
    let me = f.me.as_ref().map(|m| {
        json!({
            "user": { "id": m.user.id, "email": m.user.email, "name": m.user.name },
            "plan": { "name": m.plan.name, "state": m.plan.state, "read_only_until": m.plan.read_only_until },
            "usage": {
                "storage_bytes": m.usage.storage_bytes, "storage_quota": m.usage.storage_quota,
                "cache_bytes": m.usage.cache_bytes, "cache_quota": m.usage.cache_quota,
            },
        })
    });
    let machines: Vec<Value> = f
        .machines
        .iter()
        .map(|m| json!({ "id": m.id, "name": m.name, "os": m.os, "arch": m.arch, "last_seen_at": m.last_seen_at, "current": m.current }))
        .collect();
    let projects: Vec<Value> = f
        .projects
        .iter()
        .map(|p| {
            let live: Vec<Value> = sessions
                .iter()
                .filter(|(id, _)| *id == p.id)
                .flat_map(|(_, s)| s.iter())
                .map(|s| json!({
                    "session": s.session, "machine": s.machine, "user": s.user, "role": s.role,
                    "via": s.via, "rtt_us": s.rtt_us, "since": s.since, "git_claim": s.git_claim,
                }))
                .collect();
            json!({
                "id": p.id, "name": p.name, "mode": p.mode, "role": p.role, "owner": p.owner_email,
                "storage_bytes": p.storage_bytes, "host_online": p.host_online, "sessions": live,
            })
        })
        .collect();
    json!({ "me": me, "machines": machines, "projects": projects, "errors": f.errors })
}

// one fetch including the sessions of every project this account may see them for
pub fn snapshot_json(account: &Account) -> Value {
    let f = fetch(account, None);
    let mut all = Vec::new();
    for p in f
        .projects
        .iter()
        .filter(|p| p.role == "owner" || p.role == "editor")
    {
        if let Ok(s) = fetch_sessions(account, &p.id) {
            all.push((p.id.clone(), s));
        }
    }
    to_json(&f, &all)
}

// the poll interval doubles while answers stay the same and returns to POLL on any change or command
fn worker(account: Account, cmds: Receiver<Cmd>, out: Sender<Update>, wake: Sender<()>) {
    let mut watch: Option<String> = None;
    let mut paused = false;
    let mut wait = POLL;
    let mut last: Option<Fetched> = None;
    loop {
        let (refresh, forced);
        let timer = if paused { never() } else { after(wait) };
        select! {
            recv(cmds) -> c => {
                forced = true;
                match c {
                    Ok(Cmd::Refresh) => refresh = true,
                    Ok(Cmd::Watch(w)) => { watch = w; refresh = true; }
                    Ok(Cmd::Pause(p)) => { paused = p; refresh = !p; }
                    Ok(Cmd::Revoke(id)) => {
                        let r = account.api().revoke_machine(&id).map(|_| ()).map_err(|e| e.to_string());
                        let _ = out.send(Update::Revoked(id, r));
                        let _ = wake.try_send(());
                        refresh = true;
                    }
                    Ok(Cmd::Stop) | Err(_) => return,
                }
            },
            recv(timer) -> _ => { forced = false; refresh = true; }
        }
        if !refresh {
            continue;
        }
        let f = fetch(&account, watch.as_deref());
        let send = forced || last.as_ref() != Some(&f);
        wait = if send { POLL } else { (wait * 2).min(POLL_MAX) };
        if send {
            last = Some(f.clone());
            let _ = out.send(Update::Data(Box::new(f)));
            let _ = wake.try_send(());
        }
    }
}

// ---- terminal ----

struct Restore;

impl Drop for Restore {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), DisableFocusChange);
        ratatui::restore();
    }
}

fn map_key(k: ratatui::crossterm::event::KeyEvent) -> Option<Result<Key, ()>> {
    if k.kind == KeyEventKind::Release {
        return None;
    }
    if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
        return Some(Err(()));
    }
    Some(Ok(match k.code {
        KeyCode::Left => Key::Left,
        KeyCode::Right => Key::Right,
        KeyCode::Tab => Key::Tab,
        KeyCode::BackTab => Key::BackTab,
        KeyCode::Up => Key::Up,
        KeyCode::Down => Key::Down,
        KeyCode::Enter => Key::Enter,
        KeyCode::Esc => Key::Esc,
        KeyCode::Char(c) => Key::Char(c),
        _ => return None,
    }))
}

pub fn run(account: Account, signals: &Receiver<i32>) -> io::Result<()> {
    if std::env::var_os("TERM").is_some_and(|t| t == "dumb") {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "TERM=dumb has no cursor control",
        ));
    }
    let _restore = Restore;
    let mut term = ratatui::try_init()?;
    execute!(io::stdout(), EnableFocusChange)?;
    let theme = Theme::new(Depth::detect());
    let (cmd_tx, cmd_rx) = bounded::<Cmd>(16);
    let (upd_tx, upd_rx) = bounded::<Update>(8);
    let (wake_tx, wake_rx) = bounded::<()>(1);
    let machine = account.machine_id.clone();
    let w = account.clone();
    let handle = thread::Builder::new()
        .name("proj-dash".into())
        .spawn(move || worker(w, cmd_rx, upd_tx, wake_tx))?;
    let (in_tx, in_rx) = bounded::<Event>(32);
    thread::Builder::new()
        .name("proj-input".into())
        .spawn(move || {
            while let Ok(ev) = event::read() {
                if in_tx.send(ev).is_err() {
                    return;
                }
            }
        })?;
    let _ = cmd_tx.send(Cmd::Refresh);
    let mut st = State::new(machine);
    let mut dirty = true;
    let mut sigs = signals.clone();
    let result = loop {
        if dirty {
            term.draw(|f| {
                let area = f.area();
                draw(f.buffer_mut(), area, &st, &theme);
            })?;
            dirty = false;
        }
        select! {
            recv(wake_rx) -> _ => {
                while let Ok(u) = upd_rx.try_recv() {
                    st.apply(u);
                    dirty = true;
                }
            },
            recv(in_rx) -> ev => match ev {
                Ok(Event::Key(k)) => match map_key(k) {
                    Some(Err(())) => break Ok(()),
                    Some(Ok(key)) => match st.on_key(key) {
                        Act::Quit => break Ok(()),
                        Act::Redraw => dirty = true,
                        Act::Send(c) => {
                            let _ = cmd_tx.try_send(c);
                            dirty = true;
                        }
                        Act::None => {}
                    },
                    None => {}
                },
                Ok(Event::FocusLost) => { let _ = cmd_tx.try_send(Cmd::Pause(true)); }
                Ok(Event::FocusGained) => { let _ = cmd_tx.try_send(Cmd::Pause(false)); dirty = true; }
                Ok(Event::Resize(..)) => dirty = true,
                Ok(_) => {}
                Err(_) => break Ok(()),
            },
            recv(sigs) -> s => match s {
                Ok(_) => break Ok(()),
                Err(_) => sigs = never(),
            },
        }
    };
    let _ = cmd_tx.send(Cmd::Stop);
    drop(handle);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::api::{PlanInfo, Usage, UserInfo};
    use crate::tui::theme::Depth;

    fn machine(id: &str, name: &str, current: bool) -> MachineInfo {
        MachineInfo {
            id: id.into(),
            name: name.into(),
            os: "linux".into(),
            arch: "x86_64".into(),
            created_at: String::new(),
            last_seen_at: None,
            current,
        }
    }

    fn project(id: &str, name: &str, mode: &str) -> ProjectSummary {
        ProjectSummary {
            id: id.into(),
            name: name.into(),
            mode: mode.into(),
            role: "owner".into(),
            owner_email: "a@b.c".into(),
            storage_bytes: 2048,
            host_online: true,
            created_at: String::new(),
        }
    }

    fn me() -> Me {
        Me {
            user: UserInfo {
                id: "u".into(),
                email: "a@b.c".into(),
                name: "Ann".into(),
            },
            plan: PlanInfo {
                name: Some("cache".into()),
                state: "active".into(),
                read_only_until: None,
            },
            usage: Usage {
                storage_bytes: 5 << 30,
                storage_quota: 100 << 30,
                cache_bytes: 1 << 30,
                cache_quota: 250 << 30,
            },
        }
    }

    fn loaded() -> State {
        let mut s = State::new("m1".into());
        s.apply(Update::Data(Box::new(Fetched {
            me: Some(me()),
            machines: vec![machine("m1", "laptop", true), machine("m2", "vm", false)],
            projects: vec![project("p1", "web", "cloud"), project("p2", "api", "relay")],
            ..Fetched::default()
        })));
        s
    }

    fn text(st: &State) -> String {
        let area = Rect::new(0, 0, 100, 20);
        let mut buf = Buffer::empty(area);
        draw(&mut buf, area, st, &Theme::new(Depth::Mono));
        (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol().to_owned())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn tabs_cycle_with_arrows_and_numbers() {
        let mut s = loaded();
        assert_eq!(s.tab, Tab::Account);
        s.on_key(Key::Right);
        assert_eq!(s.tab, Tab::Machines);
        s.on_key(Key::Left);
        s.on_key(Key::Left);
        assert_eq!(s.tab, Tab::Sessions);
        s.on_key(Key::Char('3'));
        assert_eq!(s.tab, Tab::Projects);
        assert_eq!(s.on_key(Key::Char('q')), Act::Quit);
    }

    #[test]
    fn selection_is_clamped_to_the_list() {
        let mut s = loaded();
        s.on_key(Key::Char('2'));
        assert_eq!(s.on_key(Key::Up), Act::None);
        assert_eq!(s.on_key(Key::Down), Act::Redraw);
        assert_eq!(s.on_key(Key::Down), Act::None);
        assert_eq!(s.selected(Tab::Machines), 1);
        s.apply(Update::Data(Box::new(Fetched {
            machines: vec![machine("m1", "laptop", true)],
            ..Fetched::default()
        })));
        assert_eq!(s.selected(Tab::Machines), 0);
    }

    #[test]
    fn revoking_needs_a_confirmation_and_any_other_key_cancels() {
        let mut s = loaded();
        s.on_key(Key::Char('2'));
        s.on_key(Key::Down);
        assert_eq!(s.on_key(Key::Char('r')), Act::Redraw);
        assert_eq!(s.confirm.as_deref(), Some("m2"));
        assert!(text(&s).contains("revoke this machine?"));
        assert_eq!(s.on_key(Key::Char('n')), Act::Redraw);
        assert!(s.confirm.is_none());
        s.on_key(Key::Char('r'));
        assert_eq!(
            s.on_key(Key::Char('y')),
            Act::Send(Cmd::Revoke("m2".into()))
        );
        assert!(s.confirm.is_none());
        s.apply(Update::Revoked("m2".into(), Ok(())));
        assert_eq!(s.data.machines.len(), 1);
        s.apply(Update::Revoked("m1".into(), Err("boom".into())));
        assert!(s.status.contains("boom"));
        assert_eq!(s.data.machines.len(), 1);
    }

    #[test]
    fn r_only_revokes_on_the_machines_tab() {
        let mut s = loaded();
        assert_eq!(s.on_key(Key::Char('r')), Act::None);
        s.on_key(Key::Char('3'));
        assert_eq!(s.on_key(Key::Char('r')), Act::None);
        assert!(s.confirm.is_none());
    }

    #[test]
    fn enter_on_a_project_watches_its_sessions() {
        let mut s = loaded();
        s.on_key(Key::Char('3'));
        s.on_key(Key::Down);
        assert_eq!(
            s.on_key(Key::Enter),
            Act::Send(Cmd::Watch(Some("p2".into())))
        );
        assert_eq!(s.tab, Tab::Sessions);
        assert_eq!(s.watch.as_deref(), Some("p2"));
        let row = SessionRow {
            machine: "vm".into(),
            via: "direct".into(),
            rtt_us: Some(1500),
            git_claim: true,
            ..SessionRow::default()
        };
        s.apply(Update::Data(Box::new(Fetched {
            projects: s.data.projects.clone(),
            watch: Some("p2".into()),
            sessions: vec![row],
            ..Fetched::default()
        })));
        let t = text(&s);
        assert!(
            t.contains("git claim: held by vm") && t.contains("direct") && t.contains("1.5 ms"),
            "{t}"
        );
    }

    #[test]
    fn a_stale_poll_does_not_wipe_the_watched_sessions() {
        let mut s = loaded();
        s.watch = Some("p1".into());
        s.data.sessions = vec![SessionRow {
            machine: "x".into(),
            ..SessionRow::default()
        }];
        s.apply(Update::Data(Box::new(Fetched {
            watch: Some("other".into()),
            ..Fetched::default()
        })));
        assert_eq!(s.data.sessions.len(), 1);
    }

    #[test]
    fn screens_show_plan_usage_and_the_current_machine() {
        let mut s = loaded();
        let t = text(&s);
        assert!(
            t.contains("Account") && t.contains("plan cache") && t.contains("5.0 GiB of 100.0 GiB"),
            "{t}"
        );
        s.on_key(Key::Char('2'));
        let t = text(&s);
        assert!(
            t.contains("* ") && t.contains("laptop") && t.contains("vm"),
            "{t}"
        );
        s.on_key(Key::Char('3'));
        let t = text(&s);
        assert!(
            t.contains("web") && t.contains("relay") && t.contains("online"),
            "{t}"
        );
        assert!(text(&State::new("m".into())).contains("loading"));
    }

    #[test]
    fn session_rows_parse_with_a_claim_flag() {
        let v = json!({"session":"s","machine":"vm","user":"a@b.c","role":"editor","via":"relay","rtt_us":900,"since":"t","git_claim":true});
        let r = parse_session_row(&v);
        assert_eq!(
            (r.via.as_str(), r.rtt_us, r.git_claim),
            ("relay", Some(900), true)
        );
        assert!(!parse_session_row(&json!({"session":"s"})).git_claim);
    }

    #[test]
    fn bytes_and_ratios_format() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(ratio(1, 0), 0.0);
        assert_eq!(ratio(5, 4), 1.0);
        assert_eq!(ratio(1, 4), 0.25);
    }

    #[test]
    fn the_json_report_nests_sessions_under_their_project() {
        let s = loaded();
        let rows = vec![(
            "p1".to_string(),
            vec![SessionRow {
                machine: "vm".into(),
                git_claim: true,
                ..SessionRow::default()
            }],
        )];
        let v = to_json(&s.data, &rows);
        assert_eq!(v["me"]["plan"]["name"], "cache");
        assert_eq!(v["machines"].as_array().unwrap().len(), 2);
        assert_eq!(v["projects"][0]["sessions"][0]["git_claim"], true);
        assert_eq!(v["projects"][1]["sessions"].as_array().unwrap().len(), 0);
    }
}
