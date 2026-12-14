// the machines of the project: who is online and what each has to give, who runs what, and which machines may run
// commands on this one, under which mode and with which allow list
use super::{
    View,
    remote::{self, Line, Typed, age, command_text, live, short_id, who},
};
use crate::{
    crypto::trust::PeerKey,
    exec::policy::{List, Mode, PolicyStore},
    output::remote::JobRow,
    remote::{
        fleet::{Fleet, MachineRow},
        policy::{self as edit, Rules},
    },
    tui::{
        app::{
            chrome::{HeaderStatus, Seg, Tone},
            msg::{Effect, Fx, Hint, HitId, HitMap, Msg, Toast, Ui},
            nav::ListNav,
            route::Route,
        },
        ds::{
            Breakpoint, Col, KvRow, Panel, TableView, Txt, ellipsize, empty, glyphs, kv,
            panel::{cols, rows},
            put, table,
        },
        view::{clean, fmt_bytes},
    },
};
use ratatui::{
    Frame,
    buffer::Buffer,
    crossterm::event::{
        KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
    },
    layout::Rect,
};
use std::time::Instant;

const MACHINE_LIST: u8 = 0;
const RULE_LIST: u8 = 1;
const LABEL_W: usize = 9;
// the box beside the machines, and the least height of what is under them
const SIDE_W: u16 = 48;
const RUNNING_H: u16 = 7;
// the machine box: its border and the seven lines it can hold
const SUMMARY_H: u16 = 9;

pub fn keymap() -> &'static [(&'static str, &'static str, &'static str)] {
    &[
        ("Machines", "up down", "choose a machine"),
        ("Machines", "enter", "open the jobs page"),
        (
            "Machines",
            "m",
            "set how commands from the machine are decided: ask, allow-list, allow-all (after a yes) or off; on this machine, the default for every machine without an entry",
        ),
        (
            "Machines",
            "n",
            "allow a command pattern for the machine, such as `git status` or `cargo *`",
        ),
        (
            "Machines",
            "S",
            "allow one exact shell string for the machine",
        ),
        (
            "Machines",
            "tab",
            "move between the machines and the machine's rules",
        ),
        ("Machines", "x", "remove the selected rule, after asking"),
        ("Machines", "r", "read the exec policy again"),
    ]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pane {
    Machines,
    Rules,
}

// what the page waits on after a key
#[derive(Clone, Debug, PartialEq, Eq)]
enum Prompt {
    Off,
    // one key picks the mode
    Mode,
    // allow-all runs anything the deny rules do not name, so it takes a yes
    AllowAll,
    Pattern(Line),
    Shell(Line),
    // a rule to remove, after a yes
    Drop(Rule),
}

// one line of a machine's rules
#[derive(Clone, Debug, PartialEq, Eq)]
struct Rule {
    list: List,
    text: String,
}

pub struct MachinesView {
    nav: ListNav,
    rules_nav: ListNav,
    pane: Pane,
    store: Option<PolicyStore>,
    rules: Option<Result<Rules, String>>,
    prompt: Prompt,
    // the machine ids of the rows as last seen, so the selection stays on its machine
    keys: Vec<String>,
    table_h: usize,
    rules_h: usize,
    parts: Vec<Rect>,
}

// "ask", "allow-list", "allow-all", "off" as the page names a mode
fn mode_word(m: Mode) -> &'static str {
    m.word()
}

fn exec_word(m: &MachineRow) -> &'static str {
    match (m.exec_mode.as_deref(), m.exec_you, m.this) {
        (None, ..) => "-",
        (Some("off"), ..) => "off",
        (Some(_), true, _) | (Some(_), _, true) => "on",
        (Some(_), false, false) => "no",
    }
}

fn state_of(m: &MachineRow) -> &'static str {
    match (m.online, m.stale) {
        (false, _) => "offline",
        (true, true) => "stale",
        (true, false) => "online",
    }
}

fn cpu_text(m: &MachineRow) -> String {
    match (m.cpus, m.cpu_free_milli) {
        (Some(n), Some(f)) => format!("{n}c {}%", (f + 5) / 10),
        (Some(n), None) => format!("{n}c"),
        _ => "-".to_owned(),
    }
}

fn mem_text(m: &MachineRow) -> String {
    match (m.mem_avail, m.mem_total) {
        (Some(a), Some(_)) => format!("{} free", fmt_bytes(a)),
        _ => "-".to_owned(),
    }
}

fn jobs_text(m: &MachineRow) -> String {
    match (m.jobs_running, m.jobs_max) {
        (Some(r), Some(0) | None) => r.to_string(),
        (Some(r), Some(max)) => format!("{r}/{max}"),
        _ => "-".to_owned(),
    }
}

// the jobs on a machine that have not ended: its own table for this machine, what this machine started there otherwise
fn running_on<'a>(f: &'a Fleet, m: &MachineRow) -> Vec<&'a JobRow> {
    let mut v: Vec<&JobRow> = f
        .here
        .iter()
        .chain(&f.there)
        .filter(|j| j.machine == m.machine_id && live(j))
        .collect();
    v.sort_by_key(|j| std::cmp::Reverse(j.created_ms));
    v
}

impl MachinesView {
    pub fn new(now: Instant) -> Self {
        let store = crate::config::Dirs::discover()
            .ok()
            .map(|d| PolicyStore::new(&d.config));
        Self::with_store(store, now)
    }

    pub fn with_store(store: Option<PolicyStore>, now: Instant) -> Self {
        Self {
            nav: ListNav::new(now),
            rules_nav: ListNav::new(now),
            pane: Pane::Machines,
            store,
            rules: None,
            prompt: Prompt::Off,
            keys: Vec::new(),
            table_h: 8,
            rules_h: 4,
            parts: Vec::new(),
        }
    }

    fn reload(&mut self) {
        self.rules = self
            .store
            .as_ref()
            .map(|s| edit::load(s).map_err(|e| e.to_string()));
    }

    // keeps the selection on its machine while the machines come and go
    fn sync(&mut self, f: &Fleet, ui: &Ui) {
        let keys: Vec<String> = f.machines.iter().map(|m| m.machine_id.clone()).collect();
        if keys != self.keys {
            self.nav.restore(&keys, self.table_h, ui.now, ui.motion);
            self.keys = keys;
            self.selected(ui);
        }
        if self.rules.is_none() {
            self.reload();
        }
    }

    fn current<'a>(&self, f: &'a Fleet) -> Option<&'a MachineRow> {
        f.machines.get(self.nav.sel)
    }

    // the rules of the machine: its allow, deny and shell entries
    fn rules_of(&self, m: &MachineRow) -> Vec<Rule> {
        if m.this {
            return Vec::new();
        }
        let Some(Ok(r)) = &self.rules else {
            return Vec::new();
        };
        let Some(c) = r.of(&PeerKey(m.key)) else {
            return Vec::new();
        };
        let tag = |list: List, v: &[String]| -> Vec<Rule> {
            v.iter()
                .map(|t| Rule {
                    list,
                    text: t.clone(),
                })
                .collect()
        };
        let mut out = tag(List::Allow, &c.allow);
        out.extend(tag(List::Shell, &c.shell));
        out.extend(tag(List::Deny, &c.deny));
        out
    }

    fn mode_of(&self, m: &MachineRow) -> Option<(Mode, bool)> {
        match &self.rules {
            Some(Ok(r)) if m.this => Some((r.default_mode, false)),
            Some(Ok(r)) => Some(r.mode_for(&PeerKey(m.key))),
            _ => None,
        }
    }

    fn step(&mut self, d: isize, len: usize, ui: &Ui) {
        let (h, now, motion) = (self.table_h, ui.now, ui.motion);
        self.nav.step(d, len, h, now, motion);
        self.selected(ui);
    }

    // after the selection moved: it is remembered by machine, and the rules start from their first
    fn selected(&mut self, ui: &Ui) {
        self.nav.remember(&self.keys);
        self.rules_nav.set(0, 1, self.rules_h, ui.now, ui.motion);
    }

    fn toast(fx: &mut Fx, r: Result<String, String>) {
        fx.toast(match r {
            Ok(m) => Toast::Ok(m),
            Err(e) => Toast::Err(e),
        });
    }

    fn need_store(&self) -> Result<&PolicyStore, String> {
        self.store.as_ref().ok_or_else(|| {
            "the proj directories are not known, so the exec policy cannot be changed".to_owned()
        })
    }

    fn apply_mode(&mut self, m: &MachineRow, mode: Mode) -> Result<String, String> {
        let store = self.need_store()?;
        let who = (!m.this).then(|| (PeerKey(m.key), crate::proto::Name::new(&m.name).ok()));
        let msg = edit::set_mode(store, who, mode).map_err(|e| e.to_string());
        self.reload();
        msg
    }

    fn apply_allow(&mut self, m: &MachineRow, text: &str, shell: bool) -> Result<String, String> {
        let store = self.need_store()?;
        let key = PeerKey(m.key);
        let new = if shell {
            edit::allow_shell(store, key, text)
        } else {
            edit::allow(store, key, text)
        }
        .map_err(|e| e.to_string());
        self.reload();
        let new = new?;
        Ok(format!(
            "'{}' for {}: {}",
            clean(text, 60),
            clean(&m.name, 30),
            if new { "added" } else { "already there" }
        ))
    }

    fn apply_drop(&mut self, m: &MachineRow, rule: &Rule) -> Result<String, String> {
        let store = self.need_store()?;
        let gone = edit::remove_from(store, &PeerKey(m.key), rule.list, &rule.text)
            .map_err(|e| e.to_string());
        self.reload();
        let (text, name) = (clean(&rule.text, 60), clean(&m.name, 30));
        if gone? {
            Ok(format!("removed {} '{text}' for {name}", rule.list.word()))
        } else {
            Err(format!(
                "{} '{text}' is no longer a rule of {name}",
                rule.list.word()
            ))
        }
    }

    fn on_prompt(&mut self, k: KeyEvent, m: &MachineRow, fx: &mut Fx) -> bool {
        // a held key never answers a question
        if k.kind == KeyEventKind::Repeat
            && matches!(
                self.prompt,
                Prompt::Mode | Prompt::AllowAll | Prompt::Drop(_)
            )
        {
            return false;
        }
        let prompt = std::mem::replace(&mut self.prompt, Prompt::Off);
        match prompt {
            Prompt::Off => false,
            Prompt::Mode => {
                // lowercase only, and allow-all on a key of its own, so shift or caps lock never picks it
                let mode = match k.code {
                    KeyCode::Char('a') => Mode::Ask,
                    KeyCode::Char('l') => Mode::AllowList,
                    KeyCode::Char('o') => Mode::Off,
                    KeyCode::Char('w') => {
                        self.prompt = Prompt::AllowAll;
                        return true;
                    }
                    KeyCode::Esc => return true,
                    _ => {
                        self.prompt = Prompt::Mode;
                        return false;
                    }
                };
                let r = self.apply_mode(m, mode);
                Self::toast(fx, r);
                true
            }
            Prompt::AllowAll => match k.code {
                KeyCode::Char('y') => {
                    let r = self.apply_mode(m, Mode::AllowAll);
                    Self::toast(fx, r);
                    true
                }
                KeyCode::Char('n' | 'N') | KeyCode::Esc => true,
                _ => {
                    self.prompt = Prompt::AllowAll;
                    false
                }
            },
            Prompt::Pattern(l) => self.typed(l, false, k, m, fx),
            Prompt::Shell(l) => self.typed(l, true, k, m, fx),
            Prompt::Drop(rule) => match k.code {
                KeyCode::Char('y') => {
                    let r = self.apply_drop(m, &rule);
                    Self::toast(fx, r);
                    true
                }
                KeyCode::Char('n' | 'N') | KeyCode::Esc => true,
                _ => {
                    self.prompt = Prompt::Drop(rule);
                    false
                }
            },
        }
    }

    fn typed(
        &mut self,
        mut l: Line,
        shell: bool,
        k: KeyEvent,
        m: &MachineRow,
        fx: &mut Fx,
    ) -> bool {
        match l.key(k) {
            Typed::Edited(changed) => {
                self.prompt = if shell {
                    Prompt::Shell(l)
                } else {
                    Prompt::Pattern(l)
                };
                changed
            }
            Typed::Cancel => true,
            Typed::Submit(text) => {
                let text = text.trim().to_owned();
                if !text.is_empty() {
                    let r = self.apply_allow(m, &text, shell);
                    Self::toast(fx, r);
                }
                true
            }
        }
    }

    fn on_key(&mut self, k: KeyEvent, f: &Fleet, ui: &Ui, fx: &mut Fx) -> bool {
        if k.kind == KeyEventKind::Release {
            return false;
        }
        self.sync(f, ui);
        let Some(m) = self.current(f).cloned() else {
            return false;
        };
        if self.prompt != Prompt::Off {
            return self.on_prompt(k, &m, fx);
        }
        if k.modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return false;
        }
        let repeat = k.kind == KeyEventKind::Repeat;
        let len = f.machines.len();
        let rules = self.rules_of(&m);
        let (now, motion) = (ui.now, ui.motion);
        match k.code {
            KeyCode::Up | KeyCode::Char('k') if self.pane == Pane::Rules => {
                self.rules_nav
                    .step(-1, rules.len(), self.rules_h, now, motion);
            }
            KeyCode::Down | KeyCode::Char('j') if self.pane == Pane::Rules => {
                self.rules_nav
                    .step(1, rules.len(), self.rules_h, now, motion);
            }
            KeyCode::Up | KeyCode::Char('k') => self.step(-1, len, ui),
            KeyCode::Down | KeyCode::Char('j') => self.step(1, len, ui),
            KeyCode::PageUp if self.pane == Pane::Machines => {
                self.step(-(self.table_h as isize), len, ui)
            }
            KeyCode::PageDown if self.pane == Pane::Machines => {
                self.step(self.table_h as isize, len, ui)
            }
            KeyCode::Home if self.pane == Pane::Machines => self.step(-(len as isize), len, ui),
            KeyCode::End if self.pane == Pane::Machines => self.step(len as isize, len, ui),
            _ if repeat => return false,
            KeyCode::Tab => {
                self.pane = match self.pane {
                    Pane::Machines if !rules.is_empty() => Pane::Rules,
                    _ => Pane::Machines,
                };
            }
            KeyCode::Enter if self.pane == Pane::Machines => fx.push(Effect::Go(Route::Jobs)),
            KeyCode::Char('m') => self.prompt = Prompt::Mode,
            KeyCode::Char('n') | KeyCode::Char('S') if m.this => {
                fx.toast(Toast::Warn(
                    "a command this machine runs itself needs no entry; entries are for the other machines".into(),
                ));
            }
            KeyCode::Char('n') => self.prompt = Prompt::Pattern(Line::default()),
            KeyCode::Char('S') => self.prompt = Prompt::Shell(Line::default()),
            KeyCode::Char('x' | 'D') => match rules.get(self.rules_nav.sel) {
                Some(r) if self.pane == Pane::Rules => self.prompt = Prompt::Drop(r.clone()),
                _ => return false,
            },
            KeyCode::Char('r' | 'R') => {
                self.reload();
                if let Some(Err(e)) = &self.rules {
                    fx.toast(Toast::Err(e.clone()));
                }
            }
            _ => return false,
        }
        true
    }

    fn on_mouse(&mut self, kind: MouseEventKind, hit: Option<HitId>, f: &Fleet, ui: &Ui) -> bool {
        let (now, motion) = (ui.now, ui.motion);
        match (kind, hit) {
            (
                MouseEventKind::Down(MouseButton::Left),
                Some(HitId::Row {
                    list: MACHINE_LIST,
                    index,
                }),
            ) => {
                self.pane = Pane::Machines;
                self.nav
                    .set(index, f.machines.len(), self.table_h, now, motion);
                self.selected(ui);
                true
            }
            (
                MouseEventKind::Down(MouseButton::Left),
                Some(HitId::Row {
                    list: RULE_LIST,
                    index,
                }),
            ) => {
                let n = self.current(f).map_or(0, |m| self.rules_of(m).len());
                self.pane = Pane::Rules;
                self.rules_nav.set(index, n, self.rules_h, now, motion);
                true
            }
            (
                MouseEventKind::ScrollDown | MouseEventKind::ScrollUp,
                Some(HitId::Row {
                    list: MACHINE_LIST, ..
                }),
            ) => {
                let d = if kind == MouseEventKind::ScrollDown {
                    1
                } else {
                    -1
                };
                self.step(d, f.machines.len(), ui);
                true
            }
            _ => false,
        }
    }

    fn machine_rows(&self, f: &Fleet, ui: &Ui) -> Vec<Vec<Txt>> {
        let t = &ui.theme;
        f.machines
            .iter()
            .map(|m| {
                let name = if m.this {
                    format!("{} (this)", clean(&m.name, 40))
                } else {
                    clean(&m.name, 40)
                };
                let state = match (m.online, m.stale) {
                    (false, _) => t.faint,
                    (true, true) => t.warn,
                    (true, false) => t.ok,
                };
                let exec = match exec_word(m) {
                    "on" => t.ok,
                    "off" | "-" => t.dim,
                    _ => t.warn,
                };
                vec![
                    Txt::new(name, if m.online { t.text } else { t.dim }),
                    Txt::new(clean(&m.os, 10), t.dim),
                    Txt::new(cpu_text(m), t.dim),
                    Txt::new(m.mem_avail.map_or_else(|| "-".to_owned(), fmt_bytes), t.dim),
                    Txt::new(jobs_text(m), t.dim),
                    Txt::new(exec_word(m), exec),
                    Txt::new(state_of(m), state),
                ]
            })
            .collect()
    }

    fn draw_machines(
        &mut self,
        buf: &mut Buffer,
        area: Rect,
        f: &Fleet,
        ui: &Ui,
        map: &mut HitMap,
    ) {
        let t = &ui.theme;
        let online = f.machines.iter().filter(|m| m.online).count();
        let focused = ui.focused && self.pane == Pane::Machines && self.prompt == Prompt::Off;
        let inner = Panel::new("Machines")
            .count(f.machines.len())
            .meta(&format!("{online} online"))
            .focused(focused)
            .draw(buf, area, t);
        if inner.height < 2 {
            return;
        }
        self.table_h = usize::from(inner.height - 1);
        self.nav
            .refit(f.machines.len(), self.table_h, ui.now, ui.motion);
        let cols = [
            Col::flex("NAME", 12),
            Col::fixed("OS", 8, 3),
            Col::fixed("CPU", 7, 2),
            Col::fixed("MEM FREE", 8, 2),
            Col::fixed("JOBS", 5, 1),
            Col::fixed("EXEC", 5, 0),
            Col::fixed("STATE", 8, 0),
        ];
        let rows = self.machine_rows(f, ui);
        let n = table(
            buf,
            inner,
            &cols,
            &rows,
            TableView {
                top: self.nav.top,
                bar_row: (!rows.is_empty()).then(|| self.nav.bar(ui.now)),
                focused,
            },
            t,
        );
        for i in 0..n {
            map.push(
                Rect::new(inner.x, inner.y + 1 + i as u16, inner.width, 1),
                HitId::Row {
                    list: MACHINE_LIST,
                    index: self.nav.top + i,
                },
            );
        }
    }

    fn draw_summary(&self, buf: &mut Buffer, area: Rect, m: &MachineRow, ui: &Ui) {
        let t = &ui.theme;
        let inner = Panel::new("Machine")
            .meta(&clean(&m.name, 24))
            .draw(buf, area, t);
        let mut y = inner.y;
        let mut line = |label: &str, value: String, style| {
            if y < inner.bottom() {
                kv(
                    buf,
                    inner.x,
                    y,
                    inner.right(),
                    KvRow {
                        label,
                        label_w: LABEL_W,
                        value: &value,
                        style,
                    },
                    t,
                );
                y += 1;
            }
        };
        let g = glyphs(t);
        line(
            "state",
            format!(
                "{} {}{}",
                if m.online { g.on } else { g.off },
                state_of(m),
                if m.this { ", this machine" } else { "" }
            ),
            if m.online { t.ok } else { t.dim },
        );
        line(
            "id",
            format!("{} · {}", clean(&m.machine_id, 20), m.fpr),
            t.text,
        );
        if m.online {
            line(
                "system",
                format!(
                    "{} {}{}",
                    clean(&m.os, 12),
                    clean(&m.arch, 12),
                    if m.pty { " · terminals" } else { "" }
                ),
                t.text,
            );
            line("cpu", cpu_text(m), t.text);
            line("memory", mem_text(m), t.text);
        }
        line(
            "role",
            format!(
                "{}{}{}",
                clean(&m.role, 10),
                if m.ephemeral { " · ephemeral" } else { "" },
                if m.sandbox { " · sandbox" } else { "" }
            ),
            t.text,
        );
        let exec = match (m.exec_mode.as_deref(), m.this) {
            (None, _) => "unknown".to_owned(),
            (Some("off"), true) => "off: runs no command at all, not its own user's".to_owned(),
            (Some("off"), false) => "off: runs no command sent to it".to_owned(),
            (Some(mode), true) => format!("{mode}: for the machines allowed to"),
            (Some(mode), false) if m.exec_you => format!("{mode}: you may send it commands"),
            (Some(mode), false) => format!("{mode}: not for your role"),
        };
        line("exec", exec, t.text);
    }

    fn draw_rules(
        &mut self,
        buf: &mut Buffer,
        area: Rect,
        m: &MachineRow,
        ui: &Ui,
        map: &mut HitMap,
    ) {
        let t = &ui.theme;
        let focused = ui.focused && self.pane == Pane::Rules;
        let title = if m.this {
            "Exec policy"
        } else {
            "Commands it may run here"
        };
        let rules = self.rules_of(m);
        let mut panel = Panel::new(title);
        if !m.this {
            panel = panel.count(rules.len());
        }
        let inner = panel
            .focused(
                focused
                    || matches!(
                        self.prompt,
                        Prompt::Mode
                            | Prompt::AllowAll
                            | Prompt::Pattern(_)
                            | Prompt::Shell(_)
                            | Prompt::Drop(_)
                    ),
            )
            .draw(buf, area, t);
        if inner.height == 0 {
            return;
        }
        let mode = match (&self.rules, self.mode_of(m)) {
            (Some(Err(e)), _) => format!("cannot read the exec policy: {}", clean(e, 80)),
            (_, Some((mode, set))) => format!(
                "mode {}{}",
                mode_word(mode),
                match (m.this, set) {
                    (true, _) => " by default",
                    (false, true) => " for this machine",
                    (false, false) => " by default, no entry of its own",
                }
            ),
            _ => "the exec policy is not known".to_owned(),
        };
        put(
            buf,
            inner.x,
            inner.y,
            &ellipsize(&mode, usize::from(inner.width)),
            inner.right(),
            t.text,
        );
        let prompt_rows = self.prompt_lines(m, "").len() as u16;
        let body_h = inner.height.saturating_sub(1 + prompt_rows);
        if inner.height > 1 + prompt_rows {
            self.rules_h = usize::from(body_h).max(1);
        }
        self.rules_nav
            .refit(rules.len(), self.rules_h, ui.now, ui.motion);
        if rules.is_empty() {
            let texts: &[&str] = if m.this {
                &[
                    "a command of this machine's own user needs no approval;",
                    "the mode, deny rules, limits and project folder still apply",
                ]
            } else {
                &["no rules: in allow-list mode every command asks"]
            };
            for (i, text) in texts.iter().take(usize::from(body_h)).enumerate() {
                put(
                    buf,
                    inner.x,
                    inner.y + 1 + i as u16,
                    &ellipsize(text, usize::from(inner.width)),
                    inner.right(),
                    t.faint,
                );
            }
        }
        for (i, r) in rules
            .iter()
            .enumerate()
            .skip(self.rules_nav.top)
            .take(usize::from(body_h))
        {
            let y = inner.y + 1 + (i - self.rules_nav.top) as u16;
            let on = focused && i == self.rules_nav.sel;
            let base = if on { t.sel } else { t.text };
            for x in inner.x..inner.right() {
                if on {
                    buf[(x, y)].set_style(t.sel);
                }
            }
            let kind_style = match r.list {
                List::Deny => t.err,
                List::Shell => t.warn,
                List::Allow => t.ok,
            };
            let x = put(
                buf,
                inner.x,
                y,
                &format!("{:<7}", r.list.word()),
                inner.right(),
                if on {
                    t.sel.patch(kind_style)
                } else {
                    kind_style
                },
            );
            put(
                buf,
                x,
                y,
                &ellipsize(
                    &clean(&r.text, 200),
                    usize::from(inner.right().saturating_sub(x)),
                ),
                inner.right(),
                base,
            );
            map.push(
                Rect::new(inner.x, y, inner.width, 1),
                HitId::Row {
                    list: RULE_LIST,
                    index: i,
                },
            );
        }
        if prompt_rows > 0 {
            self.draw_prompt(buf, inner, m, ui);
        }
    }

    // the line at the bottom of the rules box that asks for the next key or text
    // the lines of the question at the bottom of the rules box; a mode that decides for every machine without
    // its own entry says so
    fn prompt_lines(&self, m: &MachineRow, cursor: &str) -> Vec<String> {
        let name = clean(&m.name, 20);
        match &self.prompt {
            Prompt::Off => Vec::new(),
            Prompt::Mode if m.this => vec![
                "default mode, for every machine without its own entry:".to_owned(),
                "a ask · l allow-list · w allow-all · o off · esc".to_owned(),
            ],
            Prompt::Mode => vec![format!(
                "{name}: a ask · l allow-list · w allow-all · o off"
            )],
            Prompt::AllowAll if m.this => vec![
                "allow-all by default: every machine without its own entry".to_owned(),
                "may run any command here but the denied ones. y / n".to_owned(),
            ],
            Prompt::AllowAll => vec![
                format!("allow-all for {name}: it may run any command here"),
                "but the denied ones. y / n".to_owned(),
            ],
            Prompt::Pattern(l) => vec![format!("allow: {}{cursor}", l.text)],
            Prompt::Shell(l) => vec![format!("allow shell string: {}{cursor}", l.text)],
            Prompt::Drop(r) => vec![format!(
                "remove {} '{}'? y / n",
                r.list.word(),
                clean(&r.text, 60)
            )],
        }
    }

    fn draw_prompt(&self, buf: &mut Buffer, inner: Rect, m: &MachineRow, ui: &Ui) {
        let t = &ui.theme;
        let w = usize::from(inner.width);
        let lines = self.prompt_lines(m, glyphs(t).bar_lead);
        let top = inner.bottom().saturating_sub(lines.len() as u16);
        for (i, text) in lines.iter().enumerate() {
            // typed text shows its end, where the cursor is; a question shows its start
            let shown = if matches!(self.prompt, Prompt::Pattern(_) | Prompt::Shell(_)) {
                let skip = text.chars().count().saturating_sub(w);
                text.chars().skip(skip).collect::<String>()
            } else {
                ellipsize(text, w)
            };
            put(buf, inner.x, top + i as u16, &shown, inner.right(), t.key);
        }
    }

    fn draw_running(&self, buf: &mut Buffer, area: Rect, m: &MachineRow, f: &Fleet, ui: &Ui) {
        let t = &ui.theme;
        let jobs = running_on(f, m);
        let inner = Panel::new("Running").count(jobs.len()).draw(buf, area, t);
        if inner.height == 0 {
            return;
        }
        if jobs.is_empty() {
            empty(
                buf,
                inner,
                "nothing runs on this machine",
                "jobs started with `proj exec` show here",
                t,
            );
            return;
        }
        let w = usize::from(inner.width);
        for (i, j) in jobs.iter().take(usize::from(inner.height)).enumerate() {
            let y = inner.y + i as u16;
            let by = format!("by {}", clean(&who(f, &j.caller), 20));
            let tail = format!("  {by}  {}", age(j.created_ms, ui.wall_ms));
            let id = format!("{}  ", short_id(&j.job));
            let room = w.saturating_sub(id.len() + tail.chars().count());
            let x = put(buf, inner.x, y, &id, inner.right(), t.dim);
            let x = put(
                buf,
                x,
                y,
                &ellipsize(&clean(&command_text(j), 200), room),
                inner.right(),
                t.text,
            );
            put(buf, x, y, &tail, inner.right(), t.dim);
        }
    }
}

impl View for MachinesView {
    fn update(&mut self, msg: &Msg, ui: &Ui, fx: &mut Fx) -> bool {
        match msg {
            Msg::Shown => {
                self.reload();
                true
            }
            Msg::Focus(on) => *on,
            Msg::Key(k) => match remote::fleet(ui) {
                Some(f) => self.on_key(*k, f, ui, fx),
                None => {
                    self.prompt = Prompt::Off;
                    false
                }
            },
            Msg::Paste(text) => match &mut self.prompt {
                Prompt::Pattern(l) | Prompt::Shell(l) => l.paste(text),
                _ => false,
            },
            Msg::Mouse(m, hit) => match remote::fleet(ui) {
                Some(f) => self.on_mouse(m.kind, *hit, f, ui),
                None => false,
            },
            _ => false,
        }
    }

    fn draw(&mut self, f: &mut Frame, area: Rect, ui: &Ui) -> HitMap {
        let mut map = HitMap::default();
        self.parts.clear();
        let bp = Breakpoint::of(f.area().width, f.area().height);
        let buf = f.buffer_mut();
        let Some(fl) = remote::fleet(ui) else {
            let inner = Panel::new("Machines").draw(buf, area, &ui.theme);
            empty(
                buf,
                inner,
                remote::no_fleet(ui),
                remote::no_fleet_hint(ui),
                &ui.theme,
            );
            self.parts.push(area);
            map.part(area);
            return map;
        };
        self.sync(fl, ui);
        let Some(m) = self.current(fl).cloned() else {
            let inner = Panel::new("Machines").draw(buf, area, &ui.theme);
            empty(
                buf,
                inner,
                "no machines yet",
                "the machines of the project show here once they are online",
                &ui.theme,
            );
            map.part(area);
            return map;
        };
        if bp == Breakpoint::Compact {
            let r = rows(area, &[(6, 3), (8, 2)]);
            self.draw_machines(buf, r[0], fl, ui, &mut map);
            self.draw_rules(buf, r[1], &m, ui, &mut map);
            self.parts = r;
        } else {
            let c = cols(area, &[(44, 2), (SIDE_W, 1)]);
            let left = rows(c[0], &[(6, 3), (RUNNING_H, 0)]);
            let right = rows(c[1], &[(SUMMARY_H, 0), (6, 1)]);
            self.draw_machines(buf, left[0], fl, ui, &mut map);
            self.draw_running(buf, left[1], &m, fl, ui);
            self.draw_summary(buf, right[0], &m, ui);
            self.draw_rules(buf, right[1], &m, ui, &mut map);
            self.parts = left.into_iter().chain(right).collect();
        }
        for r in &self.parts {
            map.part(*r);
        }
        map
    }

    fn deadline(&self, ui: &Ui) -> Option<Instant> {
        if !ui.focused {
            return None;
        }
        (self.nav.moving(ui.now) || self.rules_nav.moving(ui.now))
            .then(|| ui.now + crate::tui::anim::FRAME)
    }

    fn hint(&self, ui: &Ui) -> Hint {
        let typing = remote::fleet(ui).is_some()
            && matches!(self.prompt, Prompt::Pattern(_) | Prompt::Shell(_));
        let keys = match (&self.prompt, remote::fleet(ui).is_some()) {
            (Prompt::Mode, _) => vec![
                ("a", "ask"),
                ("l", "allow-list"),
                ("w", "allow-all"),
                ("o", "off"),
                ("esc", "cancel"),
            ],
            (Prompt::Pattern(_) | Prompt::Shell(_), _) => {
                vec![("enter", "allow"), ("esc", "cancel")]
            }
            (Prompt::AllowAll, _) => vec![("y", "allow all"), ("n", "keep")],
            (Prompt::Drop(_), _) => vec![("y", "remove"), ("n", "keep")],
            (Prompt::Off, false) => vec![],
            (Prompt::Off, true) => match self.pane {
                Pane::Machines => vec![
                    ("m", "mode"),
                    ("n", "allow"),
                    ("enter", "jobs"),
                    ("tab", "rules"),
                ],
                Pane::Rules => vec![("x", "remove"), ("n", "allow"), ("tab", "machines")],
            },
        };
        Hint {
            keys,
            mouse: true,
            captures_text: typing,
            busy: false,
        }
    }

    fn status(&self, ui: &Ui, _up: Option<std::time::Duration>) -> HeaderStatus {
        let mut s = HeaderStatus::default();
        let Some(f) = remote::fleet(ui) else {
            return s;
        };
        let online = f.machines.iter().filter(|m| m.online).count();
        s.left = Some((
            format!(
                "{} {}",
                f.machines.len(),
                if f.machines.len() == 1 {
                    "machine"
                } else {
                    "machines"
                }
            ),
            Tone::Dim,
        ));
        s.top.push(Seg::kv("online", Tone::Ok, online.to_string()));
        let running = f.here.iter().filter(|j| live(j)).count();
        if running > 0 {
            s.top
                .push(Seg::kv("running here", Tone::Accent, running.to_string()));
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::{UiSnapshot, app::msg::Toast, views::remote::fixture::*};
    use ratatui::crossterm::event::{KeyEventKind, MouseEvent};

    fn laptop() -> MachineRow {
        machine(1, "laptop", true, true)
    }

    fn fleet() -> Fleet {
        let mut build = job(
            "m1",
            "laptop",
            "a1b2c3d4e5f60718",
            "cargo build",
            "running",
            1_999_999_990_000,
        );
        build.caller = laptop().fpr;
        let mut test = job(
            "m2",
            "ipad",
            "b2c3d4e5f6071829",
            "make test",
            "running",
            1_999_999_900_000,
        );
        test.caller = laptop().fpr;
        let mut done = job(
            "m2",
            "ipad",
            "b3c4d5e6f7081930",
            "ls",
            "exited",
            1_999_999_000_000,
        );
        done.caller = laptop().fpr;
        Fleet {
            machines: vec![
                laptop(),
                machine(2, "ipad", false, true),
                machine(3, "nas", false, false),
            ],
            here: vec![build],
            there: vec![test, done],
            ..Fleet::default()
        }
    }

    fn area() -> Rect {
        Rect::new(0, 0, 140, 32)
    }

    fn store(dir: &TempDir) -> PolicyStore {
        PolicyStore::new(&dir.0)
    }

    fn view(dir: &TempDir, e: &Env) -> MachinesView {
        MachinesView::with_store(Some(store(dir)), e.epoch)
    }

    fn toasts(fx: &Fx) -> Vec<String> {
        fx.list
            .iter()
            .filter_map(|e| match e {
                Effect::Toast(Toast::Ok(m)) => Some(format!("ok: {m}")),
                Effect::Toast(Toast::Warn(m)) => Some(format!("warn: {m}")),
                Effect::Toast(Toast::Err(m)) => Some(format!("err: {m}")),
                _ => None,
            })
            .collect()
    }

    fn rules(dir: &TempDir) -> Rules {
        edit::load(&store(dir)).unwrap()
    }

    fn type_in(v: &mut MachinesView, u: &Ui, text: &str) {
        for c in text.chars() {
            send(v, u, ch(c));
        }
    }

    #[test]
    fn every_machine_is_listed_with_what_it_can_give_and_who_runs_what() {
        let (dir, e) = (TempDir::new("m-list"), env());
        let snap = snapshot(fleet());
        let u = ui(&e, Some(&snap), area());
        let mut v = view(&dir, &e);
        let s = text(&render(&mut v, &u, 140, 32));
        for want in [
            "Machines 3",
            "2 online",
            "laptop (this)",
            "ipad",
            "nas",
            "macos",
            "8c 62%",
            "5.0 GiB",
            "1/8",
            "offline",
            "online",
        ] {
            assert!(s.contains(want), "{want:?} is on the page:\n{s}");
        }
        assert!(
            s.contains("Running") && s.contains("cargo build") && s.contains("by laptop"),
            "{s}"
        );
        assert!(
            s.contains("this machine") && s.contains("mode off by default"),
            "{s}"
        );
        send(&mut v, &u, ch('j'));
        let s = text(&render(&mut v, &u, 140, 32));
        assert!(
            s.contains("make test") && !s.contains("cargo build"),
            "the running box follows the selection:\n{s}"
        );
        assert!(!s.contains("b3c4d5e6"), "an ended job is not running:\n{s}");
        assert!(s.contains("you may send it commands"), "{s}");
        assert!(
            s.contains("mode off by default, no entry of its own"),
            "{s}"
        );
        send(&mut v, &u, ch('j'));
        let s = text(&render(&mut v, &u, 140, 32));
        assert!(s.contains("nothing runs on this machine"), "{s}");
        assert!(
            s.contains("offline") && !s.contains("cpu "),
            "an offline machine has no load to show:\n{s}"
        );
    }

    #[test]
    fn the_exec_column_says_whether_commands_may_go_there() {
        let mut m = machine(2, "ipad", false, true);
        assert_eq!(exec_word(&m), "on");
        m.exec_you = false;
        assert_eq!(exec_word(&m), "no", "on there, not for this role");
        m.exec_mode = Some("off".into());
        assert_eq!(exec_word(&m), "off");
        m.exec_mode = None;
        assert_eq!(exec_word(&m), "-");
        assert_eq!(exec_word(&machine(1, "me", true, true)), "on");
        assert_eq!(state_of(&machine(3, "nas", false, false)), "offline");
        let mut stale = machine(4, "x", false, true);
        stale.stale = true;
        assert_eq!(state_of(&stale), "stale");
    }

    #[test]
    fn the_mode_of_a_machine_is_set_with_one_key_and_lands_in_the_policy_file() {
        let (dir, e) = (TempDir::new("m-mode"), env());
        let snap = snapshot(fleet());
        let u = ui(&e, Some(&snap), area());
        let mut v = view(&dir, &e);
        send(&mut v, &u, ch('j'));
        for (key, want) in [('a', Mode::Ask), ('l', Mode::AllowList), ('o', Mode::Off)] {
            send(&mut v, &u, ch('m'));
            let (changed, fx) = send(&mut v, &u, ch(key));
            assert!(changed);
            assert_eq!(
                toasts(&fx),
                [format!("ok: exec mode {want} for 02020202020202")[..]
                    .to_owned()
                    .replace("02020202020202", &PeerKey([2; 32]).fpr_hex())],
                "{key}"
            );
            assert_eq!(
                rules(&dir).mode_for(&PeerKey([2; 32])),
                (want, true),
                "{key}"
            );
        }
        assert_eq!(
            rules(&dir).default_mode,
            Mode::Off,
            "the default is its own setting"
        );
        let named = rules(&dir);
        assert_eq!(
            named
                .of(&PeerKey([2; 32]))
                .and_then(|c| c.name.as_ref())
                .map(|n| n.as_str()),
            Some("ipad")
        );
        let s = text(&render(&mut v, &u, 140, 32));
        assert!(s.contains("mode off for this machine"), "{s}");
    }

    #[test]
    fn on_this_machine_the_mode_key_sets_the_default() {
        let (dir, e) = (TempDir::new("m-default"), env());
        let snap = snapshot(fleet());
        let u = ui(&e, Some(&snap), area());
        let mut v = view(&dir, &e);
        send(&mut v, &u, ch('m'));
        let (_, fx) = send(&mut v, &u, ch('l'));
        assert_eq!(toasts(&fx), ["ok: exec mode allow-list by default"]);
        let r = rules(&dir);
        assert_eq!(r.default_mode, Mode::AllowList);
        assert!(r.callers.is_empty(), "no entry is made for this machine");
    }

    #[test]
    fn a_mode_question_ignores_other_keys_a_held_key_and_escape_changes_nothing() {
        let (dir, e) = (TempDir::new("m-esc"), env());
        let snap = snapshot(fleet());
        let u = ui(&e, Some(&snap), area());
        let mut v = view(&dir, &e);
        send(&mut v, &u, ch('j'));
        send(&mut v, &u, ch('m'));
        assert_eq!(v.prompt, Prompt::Mode);
        let (changed, _) = send(&mut v, &u, ch('z'));
        assert!(!changed && v.prompt == Prompt::Mode, "the question stays");
        let (changed, fx) = send(&mut v, &u, key_of(KeyCode::Char('o'), KeyEventKind::Repeat));
        assert!(
            !changed && fx.list.is_empty() && v.prompt == Prompt::Mode,
            "a held key answers nothing"
        );
        let s = text(&render(&mut v, &u, 140, 32));
        assert!(s.contains("ipad: a ask · l allow-list"), "{s}");
        let h = v.hint(&u);
        assert_eq!(h.keys.first(), Some(&("a", "ask")));
        send(&mut v, &u, press(KeyCode::Esc));
        assert_eq!(v.prompt, Prompt::Off);
        assert!(rules(&dir).callers.is_empty(), "nothing was written");
    }

    #[test]
    fn a_pattern_and_a_shell_string_are_added_once_for_the_selected_machine() {
        let (dir, e) = (TempDir::new("m-allow"), env());
        let snap = snapshot(fleet());
        let u = ui(&e, Some(&snap), area());
        let mut v = view(&dir, &e);
        send(&mut v, &u, ch('j'));
        send(&mut v, &u, ch('n'));
        assert!(v.hint(&u).captures_text, "typing owns the keys");
        type_in(&mut v, &u, "git status");
        let s = text(&render(&mut v, &u, 140, 32));
        assert!(s.contains("allow: git status"), "{s}");
        let (_, fx) = send(&mut v, &u, press(KeyCode::Enter));
        assert_eq!(toasts(&fx), ["ok: 'git status' for ipad: added"]);
        send(&mut v, &u, ch('n'));
        type_in(&mut v, &u, "git status");
        let (_, fx) = send(&mut v, &u, press(KeyCode::Enter));
        assert_eq!(toasts(&fx), ["ok: 'git status' for ipad: already there"]);
        send(&mut v, &u, ch('S'));
        type_in(&mut v, &u, "make test");
        send(&mut v, &u, press(KeyCode::Enter));
        let r = rules(&dir);
        let c = r.of(&PeerKey([2; 32])).unwrap();
        assert_eq!(
            (c.allow.clone(), c.shell.clone()),
            (vec!["git status".to_owned()], vec!["make test".to_owned()])
        );
        assert!(
            r.of(&PeerKey([1; 32])).is_none(),
            "only the selected machine"
        );
        let s = text(&render(&mut v, &u, 140, 32));
        assert!(
            s.contains("allow  git status") && s.contains("shell  make test"),
            "{s}"
        );
        send(&mut v, &u, ch('n'));
        send(&mut v, &u, press(KeyCode::Enter));
        assert_eq!(v.prompt, Prompt::Off, "an empty line adds nothing");
        send(&mut v, &u, ch('n'));
        type_in(&mut v, &u, "rm");
        send(&mut v, &u, press(KeyCode::Esc));
        assert_eq!(rules(&dir).of(&PeerKey([2; 32])).unwrap().allow.len(), 1);
    }

    #[test]
    fn a_pattern_the_policy_refuses_is_reported_and_not_kept() {
        let (dir, e) = (TempDir::new("m-bad"), env());
        let snap = snapshot(fleet());
        let u = ui(&e, Some(&snap), area());
        let mut v = view(&dir, &e);
        send(&mut v, &u, ch('j'));
        send(&mut v, &u, ch('n'));
        type_in(&mut v, &u, "git \"unterminated");
        let (_, fx) = send(&mut v, &u, press(KeyCode::Enter));
        let t = toasts(&fx);
        assert!(t.len() == 1 && t[0].starts_with("err: "), "{t:?}");
        assert!(rules(&dir).callers.is_empty());
    }

    #[test]
    fn this_machine_takes_no_entries_for_itself() {
        let (dir, e) = (TempDir::new("m-self"), env());
        let snap = snapshot(fleet());
        let u = ui(&e, Some(&snap), area());
        let mut v = view(&dir, &e);
        let (_, fx) = send(&mut v, &u, ch('n'));
        assert!(toasts(&fx)[0].starts_with("warn: a command this machine runs itself"));
        assert_eq!(v.prompt, Prompt::Off);
    }

    #[test]
    fn a_rule_is_removed_only_after_a_yes() {
        let (dir, e) = (TempDir::new("m-rm"), env());
        store(&dir).allow(PeerKey([2; 32]), "git status").unwrap();
        store(&dir).allow(PeerKey([2; 32]), "cargo test").unwrap();
        let snap = snapshot(fleet());
        let u = ui(&e, Some(&snap), area());
        let mut v = view(&dir, &e);
        send(&mut v, &u, ch('j'));
        let (changed, _) = send(&mut v, &u, ch('x'));
        assert!(
            !changed && v.prompt == Prompt::Off,
            "x acts on a rule, so the rules pane first"
        );
        send(&mut v, &u, press(KeyCode::Tab));
        send(&mut v, &u, press(KeyCode::Down));
        send(&mut v, &u, ch('x'));
        assert_eq!(
            v.prompt,
            Prompt::Drop(Rule {
                list: List::Allow,
                text: "cargo test".into()
            })
        );
        let s = text(&render(&mut v, &u, 140, 32));
        assert!(s.contains("remove allow 'cargo test'? y / n"), "{s}");
        send(&mut v, &u, ch('n'));
        assert_eq!(rules(&dir).of(&PeerKey([2; 32])).unwrap().allow.len(), 2);
        send(&mut v, &u, ch('x'));
        let (_, fx) = send(&mut v, &u, ch('y'));
        assert_eq!(toasts(&fx), ["ok: removed allow 'cargo test' for ipad"]);
        assert_eq!(
            rules(&dir).of(&PeerKey([2; 32])).unwrap().allow,
            ["git status"]
        );
        send(&mut v, &u, press(KeyCode::Tab));
        assert_eq!(v.pane, Pane::Machines);
    }

    #[test]
    fn allow_all_takes_its_own_key_a_yes_and_says_who_it_reaches() {
        let (dir, e) = (TempDir::new("m-all"), env());
        let snap = snapshot(fleet());
        let u = ui(&e, Some(&snap), area());
        let mut v = view(&dir, &e);
        send(&mut v, &u, ch('j'));
        send(&mut v, &u, ch('m'));
        // shift or caps lock turn a into A, which picks nothing
        let (changed, fx) = send(&mut v, &u, ch('A'));
        assert!(!changed && fx.list.is_empty() && v.prompt == Prompt::Mode);
        send(&mut v, &u, ch('w'));
        assert_eq!(v.prompt, Prompt::AllowAll, "allow-all asks first");
        assert!(rules(&dir).callers.is_empty(), "nothing is written yet");
        let s = text(&render(&mut v, &u, 140, 32));
        assert!(
            s.contains("allow-all for ipad: it may run any command here"),
            "{s}"
        );
        let (changed, fx) = send(&mut v, &u, ch('Y'));
        assert!(
            !changed && fx.list.is_empty() && v.prompt == Prompt::AllowAll,
            "only a plain y answers"
        );
        send(&mut v, &u, key_of(KeyCode::Char('y'), KeyEventKind::Repeat));
        assert!(rules(&dir).callers.is_empty(), "a held key answers nothing");
        send(&mut v, &u, ch('n'));
        assert_eq!(v.prompt, Prompt::Off);
        assert!(rules(&dir).callers.is_empty());
        send(&mut v, &u, ch('m'));
        send(&mut v, &u, ch('w'));
        let (_, fx) = send(&mut v, &u, ch('y'));
        assert_eq!(toasts(&fx).len(), 1);
        assert_eq!(
            rules(&dir).mode_for(&PeerKey([2; 32])),
            (Mode::AllowAll, true)
        );
        assert_eq!(
            rules(&dir).default_mode,
            Mode::Off,
            "the default did not change"
        );

        // on this machine the choice is the default, for every machine without an entry
        send(&mut v, &u, ch('k'));
        send(&mut v, &u, ch('m'));
        let s = text(&render(&mut v, &u, 140, 32));
        assert!(s.contains("every machine without its own entry"), "{s}");
        send(&mut v, &u, ch('w'));
        let s = text(&render(&mut v, &u, 140, 32));
        assert!(
            s.contains("allow-all by default: every machine without its own entry"),
            "{s}"
        );
        assert_eq!(v.hint(&u).keys.first(), Some(&("y", "allow all")));
        send(&mut v, &u, ch('y'));
        assert_eq!(rules(&dir).default_mode, Mode::AllowAll);
    }

    #[test]
    fn removing_a_rule_leaves_the_same_text_on_the_other_lists() {
        let (dir, e) = (TempDir::new("m-shared"), env());
        let k = PeerKey([2; 32]);
        store(&dir).allow(k, "git push").unwrap();
        store(&dir).deny(k, "git push").unwrap();
        store(&dir).shell(k, "git push").unwrap();
        let snap = snapshot(fleet());
        let u = ui(&e, Some(&snap), area());
        let mut v = view(&dir, &e);
        send(&mut v, &u, ch('j'));
        send(&mut v, &u, press(KeyCode::Tab));
        // allow, shell, deny in that order; the deny rule is the third
        send(&mut v, &u, press(KeyCode::Down));
        send(&mut v, &u, press(KeyCode::Down));
        send(&mut v, &u, ch('x'));
        let s = text(&render(&mut v, &u, 140, 32));
        assert!(
            s.contains("remove deny 'git push'? y / n"),
            "the question names the list:\n{s}"
        );
        let (_, fx) = send(&mut v, &u, ch('y'));
        assert_eq!(toasts(&fx), ["ok: removed deny 'git push' for ipad"]);
        let c = rules(&dir);
        let c = c.of(&k).unwrap();
        assert_eq!(
            (c.allow.clone(), c.shell.clone(), c.deny.clone()),
            (
                vec!["git push".to_owned()],
                vec!["git push".to_owned()],
                Vec::new()
            ),
            "the allow and shell entries with the same text stay"
        );
    }

    #[test]
    fn the_exec_copy_tells_what_off_and_the_local_user_really_get() {
        let (dir, e) = (TempDir::new("m-copy"), env());
        let mut f = fleet();
        f.machines[0].exec_mode = Some("off".into());
        f.machines[1].exec_mode = Some("off".into());
        let snap = snapshot(f);
        let u = ui(&e, Some(&snap), area());
        let mut v = view(&dir, &e);
        let s = text(&render(&mut v, &u, 140, 40));
        assert!(
            s.contains("off: runs no command at all, not its own user's"),
            "{s}"
        );
        assert!(!s.contains("for others"), "{s}");
        assert!(s.contains("needs no approval;"), "{s}");
        assert!(
            s.contains("the mode, deny rules, limits and project folder still apply"),
            "{s}"
        );
        send(&mut v, &u, ch('j'));
        let s = text(&render(&mut v, &u, 140, 40));
        assert!(s.contains("off: runs no command sent to it"), "{s}");
    }

    #[test]
    fn the_selection_stays_on_its_machine_when_the_list_changes() {
        let (dir, e) = (TempDir::new("m-keep"), env());
        let snap = snapshot(fleet());
        let u = ui(&e, Some(&snap), area());
        let mut v = view(&dir, &e);
        send(&mut v, &u, ch('j'));
        render(&mut v, &u, 140, 32);
        let mut f = fleet();
        f.machines.insert(1, machine(9, "build-box", false, true));
        let snap = snapshot(f);
        let u = ui(&e, Some(&snap), area());
        let s = text(&render(&mut v, &u, 140, 32));
        assert!(s.contains("Machine") && s.contains("ipad"), "{s}");
        assert_eq!(
            v.current(&snap.fleet).map(|m| m.name.as_str()),
            Some("ipad")
        );
    }

    #[test]
    fn enter_opens_the_jobs_page_and_other_keys_are_left_to_the_shell() {
        let (dir, e) = (TempDir::new("m-go"), env());
        let snap = snapshot(fleet());
        let u = ui(&e, Some(&snap), area());
        let mut v = view(&dir, &e);
        let (_, fx) = send(&mut v, &u, press(KeyCode::Enter));
        assert!(matches!(fx.list[..], [Effect::Go(Route::Jobs)]));
        let (changed, fx) = send(&mut v, &u, ch('q'));
        assert!(!changed && fx.list.is_empty());
        let (changed, _) = send(
            &mut v,
            &u,
            key_of(KeyCode::Char('m'), KeyEventKind::Release),
        );
        assert!(!changed);
    }

    #[test]
    fn without_a_peer_node_the_page_says_why_and_handles_no_keys() {
        let (dir, e) = (TempDir::new("m-none"), env());
        let mut v = view(&dir, &e);
        let u = ui(&e, None, area());
        let s = text(&render(&mut v, &u, 100, 24));
        assert!(
            s.contains("no session on this machine") && s.contains("host or join a project"),
            "{s}"
        );
        let (changed, fx) = send(&mut v, &u, ch('m'));
        assert!(!changed && fx.list.is_empty());
        assert!(v.hint(&u).keys.is_empty());
        let mut idle = UiSnapshot::new(crate::proto::hs::Role::Host);
        idle.fleet.live = false;
        let u = ui(&e, Some(&idle), area());
        assert!(text(&render(&mut v, &u, 100, 24)).contains("the session runs no peer node yet"));
        let snap = snapshot(Fleet::default());
        let u = ui(&e, Some(&snap), area());
        assert!(text(&render(&mut v, &u, 100, 24)).contains("no machines yet"));
    }

    #[test]
    fn a_missing_store_and_an_unreadable_policy_are_said_not_guessed() {
        let (dir, e) = (TempDir::new("m-nostore"), env());
        let snap = snapshot(fleet());
        let u = ui(&e, Some(&snap), area());
        let mut v = MachinesView::with_store(None, e.epoch);
        send(&mut v, &u, ch('j'));
        send(&mut v, &u, ch('m'));
        let (_, fx) = send(&mut v, &u, ch('a'));
        assert!(
            toasts(&fx)[0].contains("proj directories are not known"),
            "{:?}",
            toasts(&fx)
        );
        let s = text(&render(&mut v, &u, 140, 32));
        assert!(s.contains("the exec policy is not known"), "{s}");

        std::fs::write(store(&dir).path(), "mode = [").unwrap();
        let mut v = view(&dir, &e);
        let s = text(&render(&mut v, &u, 140, 32));
        assert!(s.contains("cannot read the exec policy"), "{s}");
        let (_, fx) = send(&mut v, &u, ch('r'));
        assert!(toasts(&fx)[0].starts_with("err: "), "{:?}", toasts(&fx));
    }

    #[test]
    fn a_click_selects_a_machine_or_a_rule_and_the_wheel_moves_the_selection() {
        let (dir, e) = (TempDir::new("m-mouse"), env());
        store(&dir).allow(PeerKey([2; 32]), "git status").unwrap();
        let snap = snapshot(fleet());
        let u = ui(&e, Some(&snap), area());
        let mut v = view(&dir, &e);
        send(&mut v, &u, ch('j'));
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(140, 32)).unwrap();
        let mut map = HitMap::default();
        term.draw(|f| map = v.draw(f, Rect::new(0, 0, 140, 32), &u))
            .unwrap();
        let hit_of = |list: u8, index: usize| {
            map.regions
                .iter()
                .find(|(_, id)| *id == HitId::Row { list, index })
                .map(|(r, id)| (*r, *id))
                .unwrap_or_else(|| panic!("no row {index} of list {list}"))
        };
        let click = |r: Rect| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: r.x,
            row: r.y,
            modifiers: KeyModifiers::NONE,
        };
        let (r, id) = hit_of(MACHINE_LIST, 2);
        let (changed, _) = send(&mut v, &u, Msg::Mouse(click(r), Some(id)));
        assert!(changed);
        assert_eq!(v.current(&snap.fleet).map(|m| m.name.as_str()), Some("nas"));
        let (r, id) = hit_of(MACHINE_LIST, 1);
        send(&mut v, &u, Msg::Mouse(click(r), Some(id)));
        let (r, id) = hit_of(RULE_LIST, 0);
        send(&mut v, &u, Msg::Mouse(click(r), Some(id)));
        assert_eq!(v.pane, Pane::Rules);
        let wheel = MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 5,
            row: 5,
            modifiers: KeyModifiers::NONE,
        };
        send(
            &mut v,
            &u,
            Msg::Mouse(
                wheel,
                Some(HitId::Row {
                    list: MACHINE_LIST,
                    index: 0,
                }),
            ),
        );
        assert_eq!(
            v.current(&snap.fleet).map(|m| m.name.as_str()),
            Some("laptop")
        );
    }

    #[test]
    fn the_page_fits_every_size_and_keeps_its_footer_keys_in_the_keymap() {
        let (dir, e) = (TempDir::new("m-sizes"), env());
        store(&dir).allow(PeerKey([2; 32]), "git status").unwrap();
        let snap = snapshot(fleet());
        let mut v = view(&dir, &e);
        for (w, h) in [
            (36u16, 8u16),
            (60, 14),
            (80, 24),
            (109, 30),
            (110, 24),
            (160, 40),
            (200, 60),
        ] {
            let u = ui(&e, Some(&snap), Rect::new(0, 0, w, h));
            for pane in [Pane::Machines, Pane::Rules] {
                v.pane = pane;
                let rows = render(&mut v, &u, w, h);
                assert!(
                    rows.iter().all(|r| r.chars().count() == usize::from(w)),
                    "{w}x{h}"
                );
            }
        }
        let u = ui(&e, Some(&snap), Rect::new(0, 0, 80, 24));
        v.pane = Pane::Machines;
        send(&mut v, &u, ch('j'));
        let s = text(&render(&mut v, &u, 80, 24));
        assert!(
            s.contains("Machines") && s.contains("Commands it may run here"),
            "the compact page keeps the rules:\n{s}"
        );
        let documented: Vec<&str> = keymap().iter().flat_map(|k| k.1.split(' ')).collect();
        for pane in [Pane::Machines, Pane::Rules] {
            v.pane = pane;
            for (k, _) in v.hint(&u).keys {
                assert!(documented.contains(&k), "{k} is in the keymap");
            }
        }
    }

    #[test]
    fn the_header_counts_machines_and_what_runs_here() {
        let (dir, e) = (TempDir::new("m-status"), env());
        let snap = snapshot(fleet());
        let u = ui(&e, Some(&snap), area());
        let v = view(&dir, &e);
        let s = v.status(&u, None);
        assert_eq!(s.left.map(|l| l.0), Some("3 machines".to_owned()));
        let tops: Vec<String> = s
            .top
            .iter()
            .map(|t| format!("{}={}", t.key.clone().unwrap_or_default(), t.text))
            .collect();
        assert_eq!(tops, ["online=2", "running here=1"]);
        let u = ui(&e, None, area());
        assert_eq!(v.status(&u, None), HeaderStatus::default());
    }
}
