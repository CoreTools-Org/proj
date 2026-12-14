// pressing a key the sheet shows lights its cap and runs nothing
use super::{View, account, builds, git, home, jobs, machines, overview, sync};
use crate::{
    settings::{self, SPECS},
    tui::{
        anim::{FRAME, GLIDE, Glide},
        app::{
            global_keymap,
            msg::{Data, Effect, Fx, Hint, HitId, HitMap, Modal, Msg, Toast, Ui},
            nav::ListNav,
        },
        ds::{
            Breakpoint, Col, GUTTER, INSET, Page, Panel, TableView, Txt, columns, ellipsize,
            glyphs,
            keycap::{self, CAP_GAP, CAP_ROWS, PRESS},
            list_edges,
            panel::cols,
            put, put_right, str_width, table,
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
};
use std::{sync::LazyLock, time::Instant};

// keys whose value is one of a fixed set, cycled in place
const CHOICES: &[(&str, &[&str])] = &[
    ("ui.motion", &["full", "reduced", "off"]),
    ("ui.theme", &["auto", "dark", "light"]),
    ("mount.macos_backend", &["auto", "native", "fskit"]),
];

// the sidebar entry after the key tables
const SETTINGS: &str = "Settings";
// a sheet column is at least this wide; wider pages get more columns, up to COLS_MAX
const COL_MIN: u16 = 44;
const COLS_MAX: usize = 3;
// a description narrower than this goes under its caps instead of beside them
const DESC_MIN: u16 = 16;
// below this page size the caps flatten to one row
const BOXED_W: u16 = 40;
const BOXED_H: u16 = 10;
// keys that move rather than act, and the mouse; each gets its own heading on a sheet
const MOVES: &[&str] = &[
    "tab",
    "esc",
    "backspace",
    "up",
    "down",
    "left",
    "right",
    "arrows",
    "pgup",
    "pgdn",
    "home",
    "end",
    "[",
    "]",
    "<",
    ">",
];
const MOUSE: &[&str] = &["click", "wheel"];
// the sidebar box's width: compact pages give it less
const SIDE_W: u16 = 24;
const SIDE_W_COMPACT: u16 = 18;
// rows of the settings page that are not setting rows: the box border, the table header and the help line with its gap
const SETTINGS_CHROME: u16 = 5;

// section, key, action rows, the shape every view's keymap has
pub type Table = &'static [(&'static str, &'static str, &'static str)];

// section, key, action of Help itself; its footer is drawn from these
pub fn keymap() -> Table {
    &[
        ("Help", "esc", "leave the sheet, back one level"),
        (
            "Help",
            "up down",
            "choose a section in the sidebar, scroll the sheet, or move through the settings",
        ),
        ("Help", "tab", "move between the sidebar and the page"),
        (
            "Help",
            "enter",
            "open the section; on Settings, change the selected setting",
        ),
        (
            "Help",
            "e",
            "on Settings, edit the config file in $VISUAL or $EDITOR",
        ),
        (
            "Help",
            "any key",
            "lights its keycap when the sheet shows it, without running it",
        ),
    ]
}

// the key tables the sidebar lists, each straight from the code that handles those keys
pub fn sections() -> Vec<(&'static str, Table)> {
    vec![
        ("Global", global_keymap()),
        ("Overview", overview::keymap()),
        ("Home", home::keymap()),
        ("Sync", sync::keymap()),
        ("Git", git::keymap()),
        ("Builds", builds::keymap()),
        ("Machines", machines::keymap()),
        ("Jobs", jobs::keymap()),
        ("Account", account::keymap()),
    ]
}

fn entries() -> Vec<&'static str> {
    sections()
        .into_iter()
        .map(|(n, _)| n)
        .chain([SETTINGS])
        .collect()
}

struct Entry {
    caps: Vec<String>,
    what: String,
}

struct Group {
    title: String,
    entries: Vec<Entry>,
}

// "pull requests: cycle the filter" is scoped to pull requests
fn scope_of(what: &str) -> Option<(&str, &str)> {
    let (head, rest) = what.split_once(": ")?;
    (!rest.is_empty() && head.len() <= 40).then_some((head, rest))
}

fn moves(cap: &str) -> bool {
    MOVES.contains(&cap) || keycap::is_range(cap)
}

fn groups(rows: Table) -> Vec<Group> {
    let scoped = rows.iter().filter(|r| scope_of(r.2).is_some()).count() >= 2;
    let new = |title: &str| Group {
        title: title.to_owned(),
        entries: Vec::new(),
    };
    let (mut acts, mut nav, mut mouse) = (new("ACTIONS"), new("NAVIGATE"), new("MOUSE"));
    let mut scopes: Vec<Group> = Vec::new();
    for (_, keys, what) in rows {
        let caps = keycap::caps(keys);
        if caps.is_empty() {
            continue;
        }
        if caps.iter().all(|c| MOUSE.contains(&c.as_str())) {
            mouse.entries.push(Entry {
                caps,
                what: (*what).to_owned(),
            });
        } else if let Some((head, rest)) = scope_of(what).filter(|_| scoped) {
            let title = head.to_uppercase();
            let e = Entry {
                caps,
                what: rest.to_owned(),
            };
            match scopes.iter_mut().find(|g| g.title == title) {
                Some(g) => g.entries.push(e),
                None => scopes.push(Group {
                    title,
                    entries: vec![e],
                }),
            }
        } else if caps.iter().all(|c| moves(c)) {
            nav.entries.push(Entry {
                caps,
                what: (*what).to_owned(),
            });
        } else {
            acts.entries.push(Entry {
                caps,
                what: (*what).to_owned(),
            });
        }
    }
    std::iter::once(acts)
        .chain(scopes)
        .chain([nav, mouse])
        .filter(|g| !g.entries.is_empty())
        .collect()
}

static SHEETS: LazyLock<Vec<Vec<Group>>> = LazyLock::new(|| {
    sections()
        .into_iter()
        .map(|(_, rows)| groups(rows))
        .collect()
});

// (group, entry, cap) of every cap `hit` accepts
fn find(groups: &[Group], hit: impl Fn(&str) -> bool) -> Vec<(usize, usize, usize)> {
    let mut out = Vec::new();
    for (gi, g) in groups.iter().enumerate() {
        for (ei, e) in g.entries.iter().enumerate() {
            for (ci, c) in e.caps.iter().enumerate() {
                if hit(c) {
                    out.push((gi, ei, ci));
                }
            }
        }
    }
    out
}

// words into at most `max` lines of `width`, the last one cut with an ellipsis
fn wrap(s: &str, width: usize, max: usize) -> Vec<String> {
    if width == 0 || max == 0 {
        return Vec::new();
    }
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    for word in s.split_whitespace() {
        if !cur.is_empty() && str_width(&cur) + 1 + str_width(word) > width {
            lines.push(std::mem::take(&mut cur));
        }
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(word);
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    if lines.len() > max {
        let rest = lines.split_off(max - 1).join(" ");
        lines.push(rest);
    }
    lines.into_iter().map(|l| ellipsize(&l, width)).collect()
}

// one binding placed on the sheet canvas: its caps from (x, y), the description beside or under them
#[derive(Clone, Debug)]
struct Spot {
    group: usize,
    entry: usize,
    x: u16,
    y: u16,
    w: u16,
    h: u16,
    beside: bool,
    lines: Vec<String>,
}

struct SheetLayout {
    size: (u16, u16),
    heads: Vec<(u16, u16, String)>,
    total: u16,
}

// places the groups in columns, each under the shortest column so far; returns the bindings, the headings and the height
fn layout(groups: &[Group], width: u16, boxed: bool) -> (Vec<Spot>, Vec<(u16, u16, String)>, u16) {
    let n = (usize::from(width) + usize::from(GUTTER)) / usize::from(COL_MIN + GUTTER);
    let cols = columns(0, width, n.clamp(1, COLS_MAX), GUTTER);
    let caps_h = if boxed { CAP_ROWS } else { 1 };
    let mut ys = vec![0u16; cols.len()];
    let (mut spots, mut heads) = (Vec::new(), Vec::new());
    for (gi, g) in groups.iter().enumerate() {
        let c = (0..ys.len()).min_by_key(|i| ys[*i]).unwrap_or(0);
        let (x, w) = cols[c];
        // a blank row between two groups in one column
        let mut y = if ys[c] > 0 { ys[c] + 1 } else { 0 };
        heads.push((x, y, g.title.clone()));
        y += 1;
        for (ei, e) in g.entries.iter().enumerate() {
            let room = w.saturating_sub(keycap::row_width(&e.caps, boxed) + 2);
            let (beside, lines) = if room >= DESC_MIN {
                (true, wrap(&e.what, usize::from(room), usize::from(caps_h)))
            } else {
                (false, wrap(&e.what, usize::from(w.saturating_sub(2)), 2))
            };
            let h = if beside {
                caps_h
            } else {
                caps_h + lines.len() as u16
            };
            spots.push(Spot {
                group: gi,
                entry: ei,
                x,
                y,
                w,
                h,
                beside,
                lines,
            });
            y += h;
        }
        ys[c] = y;
    }
    let total = ys.into_iter().max().unwrap_or(0);
    (spots, heads, total)
}

// the caps a press lit, on which page, and when
struct Lit {
    page: usize,
    caps: Vec<(usize, usize, usize)>,
    at: Instant,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Focus {
    Side,
    Main,
}

pub struct HelpView {
    values: Vec<(&'static str, String, bool)>,
    // the settings list
    nav: ListNav,
    // the sidebar entry shown: a key table, or Settings after them
    side: usize,
    side_bar: Glide,
    side_primed: bool,
    focus: Focus,
    sheet: Page,
    // where the last frame placed each binding, so a lit cap can be scrolled into view
    spots: Vec<Spot>,
    layout: Option<SheetLayout>,
    canvas: Buffer,
    lit: Option<Lit>,
    note: Option<String>,
    path: Option<std::path::PathBuf>,
}

impl HelpView {
    pub fn new(now: Instant) -> Self {
        let mut v = Self {
            values: Vec::new(),
            nav: ListNav::new(now),
            side: 0,
            side_bar: Glide::new(0.0, now),
            side_primed: false,
            focus: Focus::Side,
            sheet: Page::new(now),
            spots: Vec::new(),
            layout: None,
            canvas: Buffer::default(),
            lit: None,
            note: None,
            path: None,
        };
        v.reload();
        v
    }

    // opens on the key table of the view Help was called from
    pub fn expand(&mut self, section: &'static str) {
        if let Some(i) = sections().iter().position(|(n, _)| *n == section) {
            if i != self.side {
                self.side = i;
                self.sheet = Page::new(Instant::now());
                self.spots.clear();
                self.layout = None;
            }
            self.focus = Focus::Side;
            self.side_primed = false;
            self.lit = None;
        }
    }

    fn reload(&mut self) {
        match settings::load_default() {
            Ok((s, p)) => {
                self.note = None;
                self.path = Some(p);
                self.values = SPECS
                    .iter()
                    .map(|sp| {
                        (
                            sp.key,
                            s.get_or_default(sp.key)
                                .unwrap_or_else(|_| sp.default.to_owned()),
                            s.get(sp.key).is_some(),
                        )
                    })
                    .collect();
            }
            Err(e) => {
                self.note = Some(e);
                self.path = settings::config_path().ok();
                self.values = SPECS
                    .iter()
                    .map(|sp| (sp.key, sp.default.to_owned(), false))
                    .collect();
            }
        }
    }

    fn on_settings(&self) -> bool {
        self.side >= sections().len()
    }

    fn show(&mut self, i: usize, ui: &Ui) -> bool {
        let i = i.min(entries().len() - 1);
        if i == self.side {
            return false;
        }
        self.side = i;
        self.side_bar.set_for(i as f32, ui.now, GLIDE, ui.motion);
        self.sheet = Page::new(ui.now);
        self.spots.clear();
        self.layout = None;
        self.lit = None;
        true
    }

    // lights every cap on the sheet that `hit` accepts and scrolls the first into view; true when one matched
    fn light(&mut self, hit: impl Fn(&str) -> bool, ui: &Ui) -> bool {
        let Some(groups) = SHEETS.get(self.side) else {
            return false;
        };
        let found = find(groups, hit);
        let Some(&(g, e, _)) = found.first() else {
            return false;
        };
        if let Some(s) = self.spots.iter().find(|s| (s.group, s.entry) == (g, e)) {
            self.sheet.follow(s.y, s.y + s.h, ui.now, ui.motion);
        }
        self.lit = Some(Lit {
            page: self.side,
            caps: found,
            at: ui.now,
        });
        true
    }

    fn settings_h(ui: &Ui) -> usize {
        usize::from(ui.area.height.saturating_sub(SETTINGS_CHROME)).max(1)
    }

    fn settings_by(&mut self, d: isize, ui: &Ui) {
        self.nav.step(
            d,
            self.values.len(),
            Self::settings_h(ui),
            ui.now,
            ui.motion,
        );
    }

    fn set(&self, key: &str, value: String, fx: &mut Fx) {
        fx.push(Effect::SetConfig {
            key: key.to_owned(),
            value,
        });
    }

    fn activate(&mut self, fx: &mut Fx) -> bool {
        let Some((key, value, _)) = self.values.get(self.nav.sel).cloned() else {
            return false;
        };
        if let Some((_, opts)) = CHOICES.iter().find(|(k, _)| *k == key) {
            let at = opts.iter().position(|o| *o == value).unwrap_or(0);
            self.set(key, opts[(at + 1) % opts.len()].to_owned(), fx);
            return true;
        }
        if value == "true" || value == "false" {
            self.set(
                key,
                if value == "true" { "false" } else { "true" }.to_owned(),
                fx,
            );
            return true;
        }
        let k = key.to_owned();
        fx.push(Effect::Modal(Modal::Text {
            title: format!("Set {key}"),
            label: SPECS
                .iter()
                .find(|s| s.key == key)
                .map_or(String::new(), |s| s.help.to_owned()),
            initial: if self.values[self.nav.sel].2 {
                value
            } else {
                String::new()
            },
            submit: Box::new(move |text| {
                if text.is_empty() {
                    Effect::Toast(Toast::Warn(
                        "nothing changed: type a value, or edit the file to remove the key".into(),
                    ))
                } else {
                    Effect::SetConfig {
                        key: k.clone(),
                        value: text,
                    }
                }
            }),
        }));
        true
    }

    // the sidebar, the page focus, scrolling and the settings; true when the key was one of these
    fn navigate(&mut self, k: &KeyEvent, ui: &Ui, fx: &mut Fx) -> bool {
        if k.modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return false;
        }
        let repeat = k.kind == KeyEventKind::Repeat;
        let settings = self.on_settings();
        match (self.focus, k.code) {
            (_, KeyCode::Tab | KeyCode::BackTab) => {
                self.focus = if self.focus == Focus::Side {
                    Focus::Main
                } else {
                    Focus::Side
                }
            }
            (Focus::Side, KeyCode::Up) => {
                self.show(self.side.saturating_sub(1), ui);
            }
            (Focus::Side, KeyCode::Down) => {
                self.show(self.side + 1, ui);
            }
            (Focus::Side, KeyCode::Home) => {
                self.show(0, ui);
            }
            (Focus::Side, KeyCode::End) => {
                self.show(usize::MAX, ui);
            }
            (Focus::Side, KeyCode::Right) => self.focus = Focus::Main,
            (Focus::Side, KeyCode::Enter) if !repeat => self.focus = Focus::Main,
            (Focus::Main, KeyCode::Left) => self.focus = Focus::Side,
            (Focus::Main, KeyCode::Enter | KeyCode::Char(' ')) if settings && !repeat => {
                return self.activate(fx);
            }
            (Focus::Main, KeyCode::Up) if settings => self.settings_by(-1, ui),
            (Focus::Main, KeyCode::Down) if settings => self.settings_by(1, ui),
            (Focus::Main, KeyCode::PageUp) if settings => self.settings_by(-8, ui),
            (Focus::Main, KeyCode::PageDown) if settings => self.settings_by(8, ui),
            (Focus::Main, KeyCode::Home) if settings => self.settings_by(isize::MIN / 2, ui),
            (Focus::Main, KeyCode::End) if settings => self.settings_by(isize::MAX / 2, ui),
            (Focus::Main, KeyCode::Up) if !settings => self.sheet.by(-1, ui.now, ui.motion),
            (Focus::Main, KeyCode::Down) if !settings => self.sheet.by(1, ui.now, ui.motion),
            (_, KeyCode::PageUp | KeyCode::PageDown | KeyCode::Home | KeyCode::End)
                if !settings =>
            {
                self.sheet.key(k, ui.now, ui.motion);
            }
            (_, KeyCode::Char('e')) if settings && !repeat => match &self.path {
                Some(p) => fx.push(Effect::Edit(p.clone())),
                None => return false,
            },
            _ => return false,
        }
        true
    }

    fn on_key(&mut self, k: &KeyEvent, ui: &Ui, fx: &mut Fx) -> bool {
        if k.kind == KeyEventKind::Release {
            return false;
        }
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        let lit = self.light(|c| keycap::matches(c, k), ui);
        // leaving and quitting stay with the shell, lit or not
        let leave = matches!(k.code, KeyCode::Esc | KeyCode::Backspace)
            || (!ctrl && !alt && matches!(k.code, KeyCode::Char('q' | 'Q')))
            || (ctrl && matches!(k.code, KeyCode::Char('c' | 'C')));
        if leave {
            return false;
        }
        if self.navigate(k, ui, fx) || lit {
            return true;
        }
        // a sheet swallows every other plain key, so nothing runs while the user tries keys out
        !self.on_settings() && !ctrl && !alt
    }

    fn on_mouse(&mut self, kind: MouseEventKind, id: Option<HitId>, ui: &Ui) -> bool {
        let over_sheet = matches!(id, Some(HitId::Scroll(1)));
        let lit = over_sheet
            && keycap::mouse_label(kind).is_some_and(|label| self.light(|c| c == label, ui));
        // changing a setting needs enter or a double click, which the shell turns into enter
        let acted = match (kind, id) {
            (MouseEventKind::Down(MouseButton::Left), Some(HitId::Row { list: 0, index })) => {
                self.focus = Focus::Side;
                self.show(index, ui);
                true
            }
            (MouseEventKind::Down(MouseButton::Left), Some(HitId::Scroll(0))) => {
                self.focus = Focus::Side;
                true
            }
            (MouseEventKind::Down(MouseButton::Left), Some(HitId::Scroll(1))) => {
                self.focus = Focus::Main;
                true
            }
            (MouseEventKind::Down(MouseButton::Left), Some(HitId::Row { list: 1, index })) => {
                self.focus = Focus::Main;
                self.nav.set(
                    index,
                    self.values.len(),
                    Self::settings_h(ui),
                    ui.now,
                    ui.motion,
                );
                true
            }
            // the wheel moves what is under the pointer and leaves the focus where it is
            (MouseEventKind::ScrollDown | MouseEventKind::ScrollUp, Some(hit)) => {
                let d: isize = if kind == MouseEventKind::ScrollDown {
                    3
                } else {
                    -3
                };
                match hit {
                    HitId::Row { list: 1, .. } => {
                        self.settings_by(d, ui);
                        true
                    }
                    HitId::Scroll(1) if self.on_settings() => {
                        self.settings_by(d, ui);
                        true
                    }
                    HitId::Scroll(1) => self.sheet.wheel(kind, ui.now, ui.motion),
                    HitId::Row { list: 0, .. } | HitId::Scroll(0) => {
                        self.show(self.side.saturating_add_signed(d.signum()), ui)
                    }
                    _ => false,
                }
            }
            _ => false,
        };
        acted || lit
    }

    fn draw_side(&mut self, buf: &mut Buffer, r: Rect, ui: &Ui, map: &mut HitMap) {
        let t = &ui.theme;
        let names = entries();
        let secs = sections();
        let body = Panel::new("Help")
            .focused(self.focus == Focus::Side)
            .draw(buf, r, t);
        map.part(r);
        map.push(r, HitId::Scroll(0));
        if !self.side_primed {
            self.side_bar.jump(self.side as f32, ui.now);
            self.side_primed = true;
        }
        let bar = (self.side_bar.value(ui.now).round().max(0.0) as usize).min(names.len() - 1);
        // Settings sits apart from the key tables when there is room
        let gap = u16::from(usize::from(body.height) > names.len());
        let lead = glyphs(t).bar_lead;
        for (i, name) in names.iter().enumerate() {
            let y = body.y + i as u16 + if i >= secs.len() { gap } else { 0 };
            if y >= body.bottom() {
                break;
            }
            let strip = Rect::new(body.x, y, body.width, 1);
            if i == bar {
                buf.set_style(strip, t.sel);
                put(
                    buf,
                    strip.x,
                    y,
                    lead,
                    strip.right(),
                    if self.focus == Focus::Side && ui.focused {
                        t.accent
                    } else {
                        t.dim
                    },
                );
            }
            let count = secs
                .get(i)
                .map(|(_, rows)| rows.len().to_string())
                .unwrap_or_default();
            let cw = str_width(&count) as u16;
            let room = body.width.saturating_sub(INSET + cw + 1);
            put(
                buf,
                strip.x + INSET,
                y,
                &ellipsize(name, usize::from(room)),
                strip.right(),
                if i == self.side { t.bold } else { t.text },
            );
            if cw > 0 && body.width > INSET + cw + 4 {
                put_right(buf, strip, y, &count, t.faint);
            }
            map.push(strip, HitId::Row { list: 0, index: i });
        }
    }

    fn draw_sheet(&mut self, buf: &mut Buffer, r: Rect, ui: &Ui, map: &mut HitMap) {
        let t = &ui.theme;
        let Some((name, rows)) = sections().get(self.side).copied() else {
            return;
        };
        let meta = format!("{} keys{}press one to see it", rows.len(), glyphs(t).sep);
        let body = Panel::new(name)
            .meta(&meta)
            .focused(self.focus == Focus::Main)
            .draw(buf, r, t);
        map.part(r);
        map.push(r, HitId::Scroll(1));
        if body.width == 0 || body.height == 0 {
            self.spots.clear();
            self.layout = None;
            return;
        }
        let gs = &SHEETS[self.side];
        let boxed = body.width >= BOXED_W && body.height >= BOXED_H;
        let size = (body.width, body.height);
        if self
            .layout
            .as_ref()
            .is_some_and(|layout| layout.size != size)
        {
            self.layout = None;
        }
        let SheetLayout { total, heads, .. } = self.layout.get_or_insert_with(|| {
            let (mut spots, mut heads, mut total) = layout(gs, body.width, boxed);
            if total > body.height {
                (spots, heads, total) = layout(gs, Page::inner_width(body, total), boxed);
            }
            self.spots = spots;
            SheetLayout { size, heads, total }
        });
        let total = *total;
        self.sheet.measure(body.height, total, ui.now);
        let canvas = &mut self.canvas;
        canvas.resize(Rect::new(0, 0, body.width, total.max(1)));
        canvas.reset();
        let edge = canvas.area.right();
        for (x, y, title) in heads {
            put(canvas, *x, *y, title, edge, t.dim);
        }
        let lit = self
            .lit
            .as_ref()
            .filter(|l| l.page == self.side && ui.now < l.at + PRESS);
        let caps_h = if boxed { CAP_ROWS } else { 1 };
        for s in &self.spots {
            let e = &gs[s.group].entries[s.entry];
            let right = s.x + s.w;
            let mut cx = s.x;
            for (ci, c) in e.caps.iter().enumerate() {
                let pressed = lit.is_some_and(|l| l.caps.contains(&(s.group, s.entry, ci)));
                cx = keycap::keycap(canvas, cx, s.y, c, boxed, pressed, right, t) + CAP_GAP;
            }
            let (dx, dy) = if s.beside {
                (
                    cx - CAP_GAP + 2,
                    s.y + caps_h.saturating_sub(s.lines.len() as u16) / 2,
                )
            } else {
                (s.x + 2, s.y + caps_h)
            };
            for (i, l) in s.lines.iter().enumerate() {
                put(canvas, dx, dy + i as u16, l, right, t.soft);
            }
        }
        self.sheet.blit(buf, body, canvas, ui.now, t);
    }

    fn draw_settings(&mut self, buf: &mut Buffer, r: Rect, ui: &Ui, map: &mut HitMap) {
        let t = &ui.theme;
        let set = self.values.iter().filter(|v| v.2).count();
        let meta = format!("{set} set in the config file");
        let inner = Panel::new(SETTINGS)
            .meta(&meta)
            .focused(self.focus == Focus::Main)
            .draw(buf, r, t);
        map.part(r);
        map.push(r, HitId::Scroll(1));
        let foot = u16::from(inner.height > 4) * 2;
        let list = Rect::new(
            inner.x,
            inner.y,
            inner.width,
            inner.height.saturating_sub(foot),
        );
        let cols = [Col::flex("SETTING", 12), Col::fixed("VALUE", 14, 1)];
        let rows: Vec<Vec<Txt>> = self
            .values
            .iter()
            .map(|(k, v, set)| {
                vec![
                    Txt::new(*k, t.text),
                    Txt::new(v.clone(), if *set { t.accent } else { t.dim }),
                ]
            })
            .collect();
        let top = self.nav.top_at(ui.now);
        let n = table(
            buf,
            list,
            &cols,
            &rows,
            TableView {
                top,
                bar_row: Some(self.nav.bar(ui.now)),
                focused: self.focus == Focus::Main,
            },
            t,
        );
        list_edges(
            buf,
            Rect::new(
                list.x,
                list.y + 1,
                list.width,
                list.height.saturating_sub(1),
            ),
            top,
            n,
            rows.len(),
            Some(self.nav.sel),
            t,
        );
        for i in 0..n {
            map.push(
                Rect::new(list.x, list.y + 1 + i as u16, list.width, 1),
                HitId::Row {
                    list: 1,
                    index: top + i,
                },
            );
        }
        if foot > 0 {
            let help = SPECS.get(self.nav.sel).map_or("", |s| s.help);
            let line = self.note.clone().unwrap_or_else(|| help.to_owned());
            let st = if self.note.is_some() { t.warn } else { t.dim };
            put(
                buf,
                inner.x,
                inner.bottom() - 1,
                &ellipsize(&line, usize::from(inner.width)),
                inner.right(),
                st,
            );
        }
    }
}

impl View for HelpView {
    fn update(&mut self, msg: &Msg, ui: &Ui, fx: &mut Fx) -> bool {
        match msg {
            Msg::Shown | Msg::Data(Data::Update(_)) => {
                self.reload();
                true
            }
            Msg::Hidden => {
                self.lit = None;
                false
            }
            Msg::Focus(on) => *on,
            Msg::Tick => {
                let expired = self.lit.as_ref().is_some_and(|l| ui.now >= l.at + PRESS);
                if expired {
                    self.lit = None;
                }
                expired
            }
            Msg::Mouse(m, id) => self.on_mouse(m.kind, *id, ui),
            Msg::Key(k) => self.on_key(k, ui, fx),
            _ => false,
        }
    }

    fn draw(&mut self, f: &mut Frame, area: Rect, ui: &Ui) -> HitMap {
        let mut map = HitMap::default();
        let term = f.area();
        let sw = if Breakpoint::of(term.width, term.height) == Breakpoint::Compact {
            SIDE_W_COMPACT
        } else {
            SIDE_W
        };
        let parts = cols(area, &[(sw.min(area.width / 3), 0), (0, 1)]);
        let (side, main) = (parts[0], parts[1]);
        self.draw_side(f.buffer_mut(), side, ui, &mut map);
        if self.on_settings() {
            self.draw_settings(f.buffer_mut(), main, ui, &mut map);
        } else {
            self.draw_sheet(f.buffer_mut(), main, ui, &mut map);
        }
        map
    }

    // frames only while something eases, and one wake when a lit cap goes out; nothing while idle
    fn deadline(&self, ui: &Ui) -> Option<Instant> {
        if !ui.focused {
            return None;
        }
        let now = ui.now;
        let easing = (self.nav.moving(now) || self.sheet.moving(now) || self.side_bar.moving(now))
            .then_some(now + FRAME);
        let out = self
            .lit
            .as_ref()
            .map(|l| l.at + PRESS)
            .filter(|end| now < *end);
        easing.into_iter().chain(out).min()
    }

    fn hint(&self, _ui: &Ui) -> Hint {
        if self.on_settings() {
            Hint::keys(vec![
                ("esc", "back"),
                ("enter", "change"),
                ("e", "edit file"),
                ("tab", "focus"),
            ])
        } else {
            Hint::keys(vec![
                ("esc", "back"),
                ("↑↓", "section"),
                ("tab", "focus"),
                ("any key", "lights its cap"),
            ])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::Dirs,
        settings::{Motion, Theme as ThemePref, UiPrefs},
        tui::{
            app::{route::Scope, settings::Settings},
            theme::{self, Depth, Theme},
        },
    };
    use ratatui::{
        Terminal,
        backend::TestBackend,
        crossterm::event::{KeyEventState, MouseEvent},
        style::Modifier,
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
                Dirs::under(&std::env::temp_dir().join("proj-help-test")),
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
            wall_ms: 1_000_000,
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

    fn press(code: KeyCode, modifiers: KeyModifiers) -> Msg {
        Msg::Key(KeyEvent {
            code,
            modifiers,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        })
    }

    fn key(c: KeyCode) -> Msg {
        press(c, KeyModifiers::NONE)
    }

    fn ch(c: char) -> Msg {
        key(KeyCode::Char(c))
    }

    fn page_of(name: &str) -> usize {
        entries().iter().position(|n| *n == name).unwrap()
    }

    fn settings_at(e: &Env, key_name: &str) -> HelpView {
        let mut v = HelpView::new(e.epoch);
        v.side = page_of(SETTINGS);
        v.focus = Focus::Main;
        v.values = SPECS
            .iter()
            .map(|sp| (sp.key, sp.default.to_owned(), false))
            .collect();
        v.nav.sel = SPECS.iter().position(|s| s.key == key_name).unwrap();
        v
    }

    fn buffer(v: &mut HelpView, u: &Ui, w: u16, h: u16) -> Buffer {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| {
            v.draw(f, Rect::new(0, 0, w, h), u);
        })
        .unwrap();
        term.backend().buffer().clone()
    }

    fn text(b: &Buffer) -> String {
        (0..b.area.height)
            .map(|y| {
                (0..b.area.width)
                    .map(|x| b[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn screen(v: &mut HelpView, u: &Ui, w: u16, h: u16) -> String {
        text(&buffer(v, u, w, h))
    }

    // the cell where `needle` starts
    fn at(b: &Buffer, needle: &str) -> Option<(u16, u16)> {
        (0..b.area.height).find_map(|y| {
            let row: Vec<String> = (0..b.area.width)
                .map(|x| b[(x, y)].symbol().to_owned())
                .collect();
            let want: Vec<String> = needle.chars().map(String::from).collect();
            (0..row.len().saturating_sub(want.len() - 1))
                .find(|x| row[*x..*x + want.len()] == want[..])
                .map(|x| (x as u16, y))
        })
    }

    fn mouse(kind: MouseEventKind, id: HitId) -> Msg {
        Msg::Mouse(
            MouseEvent {
                kind,
                column: 1,
                row: 1,
                modifiers: KeyModifiers::NONE,
            },
            Some(id),
        )
    }

    #[test]
    fn the_sidebar_lists_every_key_table_then_settings() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 120, 40));
        let mut v = HelpView::new(e.epoch);
        let s = screen(&mut v, &u, 120, 40);
        // the sidebar box's columns
        let side: Vec<String> = s.lines().map(|l| l.chars().take(24).collect()).collect();
        let mut last = 0;
        for want in [
            "Global", "Overview", "Home", "Sync", "Git", "Builds", "Machines", "Jobs", "Account",
            "Settings",
        ] {
            let row = side
                .iter()
                .enumerate()
                .skip(last + 1)
                .find(|(_, l)| l.contains(want))
                .map(|(i, _)| i);
            assert!(
                row.is_some(),
                "{want} is listed after the one before it:\n{s}"
            );
            last = row.unwrap();
        }
        assert_eq!(entries().len(), sections().len() + 1);
    }

    #[test]
    fn the_sidebar_and_sheet_boxes_tile_the_page_exactly_at_every_breakpoint() {
        let e = env();
        for (w, h, side) in [(100u16, 24u16, 18u16), (135, 30, 24), (180, 45, 24)] {
            let u = ui(&e, Rect::new(0, 0, w, h));
            for page in [0, page_of(SETTINGS)] {
                let mut v = HelpView::new(e.epoch);
                v.side = page;
                let b = buffer(&mut v, &u, w, h);
                for y in 0..h {
                    for x in [0, side - 1, side, w - 1] {
                        assert!(
                            "╭╮╰╯│".contains(b[(x, y)].symbol()),
                            "{w}x{h} page {page}: no box edge at {x},{y}:\n{}",
                            text(&b)
                        );
                    }
                }
                let corners = [(0, 0, "╭"), (w - 1, h - 1, "╯"), (side, 0, "╭")];
                for (x, y, glyph) in corners {
                    assert_eq!(b[(x, y)].symbol(), glyph, "{w}x{h} page {page}");
                }
            }
        }
    }

    #[test]
    fn every_key_table_becomes_keycaps_with_nothing_dropped_or_added() {
        for (name, rows) in sections() {
            let gs = groups(rows);
            assert_eq!(
                gs.iter().map(|g| g.entries.len()).sum::<usize>(),
                rows.len(),
                "{name}: one binding per row"
            );
            let mut want: Vec<String> = rows.iter().flat_map(|r| keycap::caps(r.1)).collect();
            let mut got: Vec<String> = gs
                .iter()
                .flat_map(|g| g.entries.iter().flat_map(|e| e.caps.clone()))
                .collect();
            want.sort();
            got.sort();
            assert_eq!(want, got, "{name}: the caps are the table's keys");
        }
        let git = groups(git::keymap());
        assert!(
            git.iter().any(|g| g.title == "PULL REQUESTS"),
            "scopes a table names become headings"
        );
        let global = groups(global_keymap());
        assert_eq!(
            global.iter().map(|g| g.title.as_str()).collect::<Vec<_>>(),
            ["ACTIONS", "NAVIGATE", "MOUSE"]
        );
        assert!(
            groups(builds::keymap()).iter().all(|g| g.title != "CANCEL"),
            "a lone colon is not a scope"
        );
    }

    #[test]
    fn the_builds_sheet_draws_its_real_keys_as_boxed_caps() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 120, 40));
        let mut v = HelpView::new(e.epoch);
        v.expand("Builds");
        assert_eq!(
            v.side,
            page_of("Builds"),
            "help opens on the view it came from"
        );
        let s = screen(&mut v, &u, 120, 40);
        for cap in ["│ enter │", "│ x │", "│ R │", "│ / │", "╭───────╮", "╰───╯"]
        {
            assert!(s.contains(cap), "{cap} missing:\n{s}");
        }
        assert!(s.contains("ACTIONS") && s.contains("NAVIGATE"), "{s}");
        assert!(
            s.contains("rerun the selected task"),
            "descriptions sit beside their caps:\n{s}"
        );
        assert!(
            s.contains(&format!("{} keys", builds::keymap().len())),
            "{s}"
        );
    }

    #[test]
    fn a_shown_key_lights_its_cap_runs_nothing_and_the_light_expires() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 120, 40));
        let t = Theme::new(Depth::True);
        let mut v = HelpView::new(e.epoch);
        v.expand("Builds");
        buffer(&mut v, &u, 120, 40);
        let mut fx = Fx::new(1);
        assert!(
            v.update(&press(KeyCode::Char('R'), KeyModifiers::SHIFT), &u, &mut fx),
            "the press is taken"
        );
        assert!(fx.list.is_empty(), "the rerun does not run");
        let b = buffer(&mut v, &u, 120, 40);
        let (x, y) = at(&b, "│ R │").expect("the R cap");
        assert_eq!(
            b[(x + 2, y)].bg,
            t.color_raw(theme::TEXT),
            "the pressed cap takes the text colour behind"
        );
        assert_eq!(
            b[(x + 2, y)].fg,
            t.color_raw(t.bg_rgb()),
            "and the background colour in front"
        );
        let (ox, oy) = at(&b, "│ x │").expect("the x cap");
        assert_ne!(
            b[(ox + 2, oy)].bg,
            t.color_raw(theme::TEXT),
            "other caps stay as they were"
        );
        assert_eq!(
            v.deadline(&u),
            Some(e.epoch + PRESS),
            "one wake when the light goes out, no frames meanwhile"
        );
        let later = Ui {
            now: e.epoch + PRESS,
            ..ui(&e, Rect::new(0, 0, 120, 40))
        };
        assert!(v.update(&Msg::Tick, &later, &mut fx), "the expiry redraws");
        assert!(v.lit.is_none());
        let b = buffer(&mut v, &later, 120, 40);
        let (x, y) = at(&b, "│ R │").unwrap();
        assert_ne!(
            b[(x + 2, y)].bg,
            t.color_raw(theme::TEXT),
            "the cap is back to normal"
        );
        assert_eq!(v.deadline(&later), None, "idle again");
        assert!(
            !v.update(&Msg::Tick, &later, &mut fx),
            "a late tick changes nothing"
        );
    }

    #[test]
    fn modifier_combos_light_their_caps_and_every_match_lights() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 120, 40));
        let mut v = HelpView::new(e.epoch);
        let mut fx = Fx::new(1);
        assert_eq!(v.side, page_of("Global"));
        assert!(v.update(
            &press(KeyCode::Char('l'), KeyModifiers::CONTROL),
            &u,
            &mut fx
        ));
        let want = find(&groups(global_keymap()), |c| c == "^l");
        assert!(!want.is_empty());
        assert_eq!(
            v.lit.as_ref().map(|l| l.caps.clone()),
            Some(want),
            "ctrl-l lights ^l"
        );
        assert!(
            v.update(&ch('3'), &u, &mut fx),
            "a digit lights the 1-6 cap instead of switching views"
        );
        assert_eq!(v.lit.as_ref().map(|l| l.caps.len()), Some(1));
        assert!(fx.list.is_empty());
    }

    #[test]
    fn every_typed_key_on_every_sheet_lights_each_cap_that_shows_it() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 120, 40));
        for (page, (name, rows)) in sections().into_iter().enumerate() {
            let gs = groups(rows);
            for label in gs
                .iter()
                .flat_map(|g| g.entries.iter().flat_map(|e| e.caps.clone()))
            {
                let mut chars = label.chars();
                let (Some(c), None) = (chars.next(), chars.next()) else {
                    continue;
                };
                // esc, backspace and q go to the shell; every other single key stays on the sheet
                if c == 'q' || c == 'Q' {
                    continue;
                }
                let mods = if c.is_ascii_uppercase() {
                    KeyModifiers::SHIFT
                } else {
                    KeyModifiers::NONE
                };
                let k = KeyEvent {
                    code: KeyCode::Char(c),
                    modifiers: mods,
                    kind: KeyEventKind::Press,
                    state: KeyEventState::NONE,
                };
                let mut v = HelpView::new(e.epoch);
                v.side = page;
                let mut fx = Fx::new(1);
                assert!(v.update(&Msg::Key(k), &u, &mut fx), "{name} {label}: taken");
                let want = find(&gs, |x| keycap::matches(x, &k));
                assert_eq!(
                    v.lit.as_ref().map(|l| l.caps.clone()),
                    Some(want),
                    "{name} {label}: every cap showing it lights"
                );
                assert!(fx.list.is_empty(), "{name} {label}: nothing runs");
            }
        }
    }

    #[test]
    fn leaving_and_quitting_go_to_the_shell_and_other_keys_are_swallowed() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 120, 40));
        let mut v = HelpView::new(e.epoch);
        let mut fx = Fx::new(1);
        assert!(
            !v.update(&key(KeyCode::Esc), &u, &mut fx),
            "esc leaves: the shell climbs back"
        );
        assert!(!v.update(&key(KeyCode::Backspace), &u, &mut fx));
        assert!(!v.update(&ch('q'), &u, &mut fx), "q still quits");
        let mut fresh = HelpView::new(e.epoch);
        assert!(
            fresh.update(&ch('z'), &u, &mut fx),
            "an unshown key on a sheet does nothing"
        );
        assert!(fresh.lit.is_none(), "and lights nothing");
        assert!(fx.list.is_empty());
        assert!(
            !fresh.update(
                &press(KeyCode::Char('z'), KeyModifiers::CONTROL),
                &u,
                &mut fx
            ),
            "unshown combos pass"
        );
    }

    #[test]
    fn the_sidebar_moves_with_arrows_and_tab_moves_the_focus() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 120, 20));
        let mut v = HelpView::new(e.epoch);
        let mut fx = Fx::new(1);
        buffer(&mut v, &u, 120, 20);
        v.update(&key(KeyCode::Down), &u, &mut fx);
        assert_eq!(v.side, page_of("Overview"));
        v.update(&key(KeyCode::End), &u, &mut fx);
        assert!(v.on_settings(), "Settings is the last entry");
        v.update(&key(KeyCode::Home), &u, &mut fx);
        v.update(&key(KeyCode::Down), &u, &mut fx);
        v.update(&key(KeyCode::Down), &u, &mut fx);
        v.update(&key(KeyCode::Down), &u, &mut fx);
        v.update(&key(KeyCode::Down), &u, &mut fx);
        assert_eq!(v.side, page_of("Git"));
        v.update(&key(KeyCode::Enter), &u, &mut fx);
        assert_eq!(v.focus, Focus::Main, "enter opens the section");
        buffer(&mut v, &u, 120, 20);
        assert!(v.sheet.overflows(), "the git sheet is taller than 20 rows");
        v.update(&key(KeyCode::Down), &u, &mut fx);
        assert_eq!(
            (v.side, v.sheet.target()),
            (page_of("Git"), 1),
            "arrows scroll the sheet once it has the focus"
        );
        v.update(&key(KeyCode::Left), &u, &mut fx);
        assert_eq!(v.focus, Focus::Side);
        v.update(&key(KeyCode::Tab), &u, &mut fx);
        assert_eq!(v.focus, Focus::Main);
        v.update(&key(KeyCode::Tab), &u, &mut fx);
        assert_eq!(v.focus, Focus::Side);
        assert!(fx.list.is_empty());
    }

    #[test]
    fn a_lit_cap_below_the_fold_scrolls_into_view() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 80, 24));
        let mut v = HelpView::new(e.epoch);
        v.expand("Git");
        buffer(&mut v, &u, 80, 24);
        assert_eq!(v.sheet.target(), 0);
        assert!(
            v.sheet.overflows(),
            "the git sheet is taller than the page at 80x24"
        );
        // the lowest binding with a one-letter cap that no binding above it shares
        let gs = groups(git::keymap());
        let mut spots = v.spots.clone();
        spots.sort_by_key(|s| std::cmp::Reverse(s.y));
        let first_y = |c: &str| {
            v.spots
                .iter()
                .filter(|s| gs[s.group].entries[s.entry].caps.iter().any(|x| x == c))
                .map(|s| s.y)
                .min()
        };
        let (c, y) = spots
            .iter()
            .flat_map(|s| {
                gs[s.group].entries[s.entry]
                    .caps
                    .iter()
                    .map(move |c| (c.clone(), s.y))
            })
            .find(|(c, y)| {
                c.chars().count() == 1
                    && c.chars().all(|x| x.is_ascii_lowercase())
                    && c.as_str() != "q"
                    && first_y(c.as_str()) == Some(*y)
            })
            .expect("a one-letter cap");
        assert!(y >= 22, "{c} sits below the first screen");
        let mut fx = Fx::new(1);
        v.update(&ch(c.chars().next().unwrap()), &u, &mut fx);
        assert!(
            v.sheet.target() > 0,
            "the sheet scrolled to the {c} binding"
        );
    }

    #[test]
    fn clicks_select_sections_and_the_wheel_scrolls_what_is_under_the_pointer() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 120, 20));
        let mut v = HelpView::new(e.epoch);
        let mut fx = Fx::new(1);
        v.update(
            &mouse(
                MouseEventKind::Down(MouseButton::Left),
                HitId::Row {
                    list: 0,
                    index: page_of("Git"),
                },
            ),
            &u,
            &mut fx,
        );
        assert_eq!((v.side, v.focus), (page_of("Git"), Focus::Side));
        buffer(&mut v, &u, 120, 20);
        assert!(v.update(
            &mouse(MouseEventKind::ScrollDown, HitId::Scroll(1)),
            &u,
            &mut fx
        ));
        assert_eq!(v.sheet.target(), 3, "the sheet under the pointer scrolled");
        assert_eq!(v.focus, Focus::Side, "the focus stayed in the sidebar");
        v.update(
            &mouse(MouseEventKind::Down(MouseButton::Left), HitId::Scroll(1)),
            &u,
            &mut fx,
        );
        assert_eq!(
            v.focus,
            Focus::Main,
            "a click on the page background focuses it"
        );
        assert!(fx.list.is_empty());
    }

    #[test]
    fn the_mouse_lights_the_click_and_wheel_caps_on_the_global_sheet() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 120, 40));
        let mut v = HelpView::new(e.epoch);
        let mut fx = Fx::new(1);
        buffer(&mut v, &u, 120, 40);
        v.update(
            &mouse(MouseEventKind::ScrollDown, HitId::Scroll(1)),
            &u,
            &mut fx,
        );
        assert_eq!(
            v.lit.as_ref().map(|l| l.caps.clone()),
            Some(find(&groups(global_keymap()), |c| c == "wheel"))
        );
    }

    #[test]
    fn settings_stay_a_full_pane_choices_cycle_booleans_toggle_and_others_ask() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 100, 24));
        let mut fx = Fx::new(1);
        let mut v = settings_at(&e, "ui.motion");
        let s = screen(&mut v, &u, 100, 24);
        assert!(s.contains("SETTING") && s.contains("ui.motion"), "{s}");
        v.update(&key(KeyCode::Enter), &u, &mut fx);
        assert!(
            matches!(fx.list.pop(), Some(Effect::SetConfig { key, value }) if key == "ui.motion" && value == "reduced")
        );
        v.values[v.nav.sel].1 = "off".into();
        v.update(&key(KeyCode::Enter), &u, &mut fx);
        assert!(
            matches!(fx.list.pop(), Some(Effect::SetConfig { value, .. }) if value == "full"),
            "the cycle wraps"
        );
        let mut v = settings_at(&e, "updates.check");
        v.update(&ch(' '), &u, &mut fx);
        assert!(matches!(fx.list.pop(), Some(Effect::SetConfig { value, .. }) if value == "false"));
        let mut v = settings_at(&e, "cache.size");
        v.update(&key(KeyCode::Enter), &u, &mut fx);
        match fx.list.pop() {
            Some(Effect::Modal(Modal::Text { submit, title, .. })) => {
                assert_eq!(title, "Set cache.size");
                assert!(
                    matches!(submit("4G".into()), Effect::SetConfig { ref value, .. } if value == "4G")
                );
                assert!(matches!(
                    submit(String::new()),
                    Effect::Toast(Toast::Warn(_))
                ));
            }
            _ => panic!("a free-text key opens a prompt"),
        }
    }

    #[test]
    fn a_click_on_a_setting_only_selects_it() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 120, 20));
        let mut v = settings_at(&e, "ui.motion");
        v.focus = Focus::Side;
        let mut fx = Fx::new(1);
        v.update(
            &mouse(
                MouseEventKind::Down(MouseButton::Left),
                HitId::Row { list: 1, index: 2 },
            ),
            &u,
            &mut fx,
        );
        v.update(
            &mouse(
                MouseEventKind::Down(MouseButton::Left),
                HitId::Row { list: 1, index: 2 },
            ),
            &u,
            &mut fx,
        );
        assert_eq!((v.nav.sel, v.focus), (2, Focus::Main));
        assert!(
            fx.list.is_empty(),
            "clicks never open a dialog by themselves"
        );
        v.update(&key(KeyCode::Enter), &u, &mut fx);
        assert!(!fx.list.is_empty(), "enter changes the selected setting");
    }

    #[test]
    fn e_edits_the_config_file_on_settings_and_only_lights_on_a_sheet() {
        let e = env();
        let u = ui(&e, Rect::new(0, 0, 100, 24));
        let mut fx = Fx::new(1);
        let mut v = settings_at(&e, "ui.motion");
        v.path = Some("/tmp/proj/config.toml".into());
        v.update(&ch('e'), &u, &mut fx);
        assert!(matches!(fx.list.pop(), Some(Effect::Edit(p)) if p.ends_with("config.toml")));
        v.path = None;
        assert!(!v.update(&ch('e'), &u, &mut fx));
        let mut sheet = HelpView::new(e.epoch);
        sheet.path = Some("/tmp/proj/config.toml".into());
        sheet.expand("Builds");
        assert!(sheet.update(&ch('e'), &u, &mut fx));
        assert!(fx.list.is_empty(), "on a sheet e is a cap to light");
        assert!(sheet.lit.is_some());
    }

    #[test]
    fn every_size_and_depth_lays_out_and_80x24_keeps_the_sidebar_and_boxed_caps() {
        let e = env();
        for depth in [Depth::True, Depth::Ansi16, Depth::Mono] {
            for (w, h) in [
                (80, 24),
                (100, 30),
                (120, 40),
                (160, 50),
                (200, 60),
                (36, 8),
                (60, 12),
            ] {
                for page in 0..entries().len() {
                    let mut u = ui(&e, Rect::new(0, 0, w, h));
                    u.theme = Theme::new(depth);
                    let mut v = HelpView::new(e.epoch);
                    v.side = page;
                    let mut fx = Fx::new(1);
                    v.update(&ch('r'), &u, &mut fx);
                    let b = buffer(&mut v, &u, w, h);
                    assert!(
                        b.content
                            .iter()
                            .all(|c| !c.symbol().chars().any(char::is_control)),
                        "{w}x{h} {depth:?} page {page}"
                    );
                }
            }
        }
        let u = ui(&e, Rect::new(0, 0, 80, 24));
        let mut v = HelpView::new(e.epoch);
        let s = screen(&mut v, &u, 80, 24);
        assert!(
            s.contains("Settings") && s.contains("Account") && s.contains('╭'),
            "{s}"
        );
    }

    #[test]
    fn mono_shows_a_pressed_cap_in_reverse_video() {
        let e = env();
        let mut u = ui(&e, Rect::new(0, 0, 120, 40));
        u.theme = Theme::new(Depth::Mono);
        let mut v = HelpView::new(e.epoch);
        let mut fx = Fx::new(1);
        v.update(&ch('r'), &u, &mut fx);
        let b = buffer(&mut v, &u, 120, 40);
        let (x, y) = at(&b, "│ r │").expect("the r cap");
        assert!(b[(x + 2, y)].modifier.contains(Modifier::REVERSED));
        let (qx, qy) = at(&b, "│ q │").expect("the q cap");
        assert!(!b[(qx + 2, qy)].modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn the_footer_keys_are_documented_and_settled_it_schedules_nothing() {
        let e = env();
        let mut u = ui(&e, Rect::new(0, 0, 100, 24));
        let mut v = HelpView::new(e.epoch);
        let keys: Vec<&str> = keymap().iter().map(|k| k.1).collect();
        for page in [0, page_of(SETTINGS)] {
            v.side = page;
            let hint = v.hint(&u);
            assert!(hint.keys.len() <= 5);
            for (k, _) in hint.keys {
                assert!(k == "↑↓" || keys.contains(&k), "{k} is not in the keymap");
            }
        }
        let v = HelpView::new(e.epoch);
        assert_eq!(v.deadline(&u), None);
        u.focused = false;
        assert_eq!(v.deadline(&u), None);
    }
}
