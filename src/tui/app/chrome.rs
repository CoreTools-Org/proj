use super::{
    folder::{FolderPrompt, Step},
    input::{Out, TextInput},
    msg::{Effect, Modal, Toast},
    route::Route,
};
use crate::{
    settings::Motion,
    tui::{
        anim::{self, FRAME, NOTICE_FADE_MS, SLIDE},
        ds::Breakpoint,
        theme::{self, Rgb, Theme},
        view::fmt_rate,
        widgets::{card, ellipsize, put, str_width},
    },
};
use ratatui::{
    Frame,
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::Rect,
    style::Style,
};
use std::time::{Duration, Instant};

pub const MIN_W: u16 = 36;
pub const MIN_H: u16 = 8;
// below this height the header and tabs share one row and the underline goes
pub const COMPACT_H: u16 = 20;
// below this width the mark shrinks to one row and the tabs take the whole second row
pub const BAR_MIN_W: u16 = 60;
const TOAST_HOLD: Duration = Duration::from_secs(4);
const TOAST_FADE: Duration = Duration::from_millis(NOTICE_FADE_MS);
const TAB_GAP: u16 = 3;
const TAB_TIGHT: u16 = 2;
// the least room worth drawing the project name in on the compact bar
const SCOPE_MIN: usize = 6;
// the page margin the mark starts at, and the gap between the mark and the wordmark
const BAR_X: u16 = 1;
const BAR_GAP: u16 = 2;
// the separator between breadcrumb segments
const CRUMB_SEP: &str = " › ";
const CRUMB_SEP_ASCII: &str = " > ";
const FOOTER_GAP: u16 = 3;

pub struct Frames {
    pub column: Rect,
    pub header: Option<Rect>,
    // the two rows the diagonal mark spans; None in the compact bar
    pub mark: Option<Rect>,
    pub tabs: Rect,
    pub rule: Option<Rect>,
    pub content: Rect,
    pub footer: Rect,
}

fn bar_mark_w() -> u16 {
    crate::tui::ds::mark_size(crate::tui::ds::LogoSize::Bar, false).0
}

// None means the terminal is below the floor and only the size notice fits
pub fn split(area: Rect) -> Option<Frames> {
    if area.width < MIN_W || area.height < MIN_H {
        return None;
    }
    // the chrome and the content use the whole width; views cap only running text, never their grids
    let column = area;
    let row = |y: u16| Rect::new(column.x, column.y + y, column.width, 1);
    let compact = area.height < COMPACT_H;
    let (header, mark, tabs, rule, top) = if compact {
        (None, None, row(0), None, 1)
    } else if area.width >= BAR_MIN_W {
        // the tabs start under the wordmark, right of the mark's lower tile
        let mw = bar_mark_w();
        let mark = Rect::new(column.x + BAR_X, column.y, mw, 2);
        let indent = BAR_X + mw + BAR_GAP - 1;
        let tabs = Rect::new(column.x + indent, column.y + 1, column.width - indent, 1);
        (Some(row(0)), Some(mark), tabs, Some(row(2)), 3)
    } else {
        (Some(row(0)), None, row(1), Some(row(2)), 3)
    };
    let footer = row(area.height - 1);
    let content = Rect::new(
        column.x,
        column.y + top,
        column.width,
        area.height - top - 1,
    );
    Some(Frames {
        column,
        header,
        mark,
        tabs,
        rule,
        content,
        footer,
    })
}

// the label of a tab when the full one does not fit; a page with its own name (Home) keeps it
fn short_label(r: Route, label: &str) -> &str {
    if label == r.label() { r.short() } else { label }
}

// one tab of the bar: its digit at `x`, then `text` after a space; `w` is the columns it takes
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tab {
    pub route: Route,
    pub x: u16,
    pub w: u16,
    pub text: String,
}

// what the tabs show as the row narrows, widest first: every label, short labels, then digits with only the current label
#[derive(Clone, Copy)]
enum Show {
    Full,
    Short,
    Current { short: bool },
    Digits,
}

const SHOWS: [(Show, u16); 6] = [
    (Show::Full, TAB_GAP),
    (Show::Short, TAB_GAP),
    (Show::Short, TAB_TIGHT),
    (Show::Current { short: false }, TAB_TIGHT),
    (Show::Current { short: true }, TAB_TIGHT),
    (Show::Digits, TAB_TIGHT),
];

pub struct TabBar {
    x: anim::Glide,
    w: anim::Glide,
    primed: bool,
}

impl TabBar {
    pub fn new(now: Instant) -> Self {
        Self {
            x: anim::Glide::new(0.0, now),
            w: anim::Glide::new(0.0, now),
            primed: false,
        }
    }

    // the tabs in the widest form that fits `width` columns starting at `x0`; `active` keeps its label to the end
    pub fn layout(x0: u16, width: u16, labels: &[&str; 8], active: Route) -> Vec<Tab> {
        let text = |show: Show, r: Route| -> String {
            let full = labels[r.index()];
            match show {
                Show::Full => full.to_owned(),
                Show::Short => short_label(r, full).to_owned(),
                Show::Current { short: true } if r == active => short_label(r, full).to_owned(),
                Show::Current { short: false } if r == active => full.to_owned(),
                Show::Current { .. } | Show::Digits => String::new(),
            }
        };
        let build = |show: Show, gap: u16| {
            let mut x = x0 + 1;
            Route::ALL
                .iter()
                .map(|&route| {
                    let text = text(show, route);
                    let w = 1 + if text.is_empty() {
                        0
                    } else {
                        1 + str_width(&text) as u16
                    };
                    let tab = Tab { route, x, w, text };
                    x += w + gap;
                    tab
                })
                .collect::<Vec<_>>()
        };
        let fits = |v: &[Tab]| v.last().is_some_and(|t| t.x + t.w <= x0 + width);
        SHOWS
            .iter()
            .map(|&(show, gap)| build(show, gap))
            .find(|v| fits(v))
            .unwrap_or_else(|| build(Show::Digits, TAB_TIGHT))
    }

    pub fn moving(&self, now: Instant) -> bool {
        self.x.moving(now) || self.w.moving(now)
    }

    // draws the tab row and its rule; returns the clickable tab rectangles
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &mut self,
        buf: &mut Buffer,
        tabs: Rect,
        rule: Option<Rect>,
        active: Route,
        labels: &[&str; 8],
        now: Instant,
        motion: Motion,
        t: &Theme,
    ) -> Vec<(Rect, Route)> {
        let lay = Self::layout(tabs.x, tabs.width, labels, active);
        let right = tabs.right();
        let mut hits = Vec::new();
        let mut target = (0.0, 0.0);
        for tab in &lay {
            let on = tab.route == active;
            let ks = if on { t.key } else { t.dim };
            let ls = if on { t.bold } else { t.dim };
            let nx = put(
                buf,
                tab.x,
                tabs.y,
                &tab.route.digit().to_string(),
                right,
                ks,
            );
            if !tab.text.is_empty() {
                let nx = put(buf, nx, tabs.y, " ", right, Style::new());
                put(buf, nx, tabs.y, &tab.text, right, ls);
            }
            // a digit alone is still two columns to click
            hits.push((Rect::new(tab.x, tabs.y, tab.w.max(2), 1), tab.route));
            if on {
                target = (f32::from(tab.x), f32::from(tab.w));
            }
        }
        if !self.primed {
            self.x.jump(target.0, now);
            self.w.jump(target.1, now);
            self.primed = true;
        }
        self.x.set_for(target.0, now, SLIDE, motion);
        self.w.set_for(target.1, now, SLIDE, motion);
        if let Some(rule) = rule {
            for x in rule.x..rule.right() {
                put(buf, x, rule.y, "─", rule.right(), t.faint);
            }
            let x0 = self.x.value(now).round() as u16;
            let w0 = self.w.value(now).round() as u16;
            for x in x0..(x0 + w0).min(rule.right()) {
                put(buf, x, rule.y, "━", rule.right(), t.accent);
            }
        }
        hits
    }
}

// the colours a header status part may take
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Ok,
    Accent,
    Err,
    Warn,
    Text,
    Dim,
}

impl Tone {
    pub fn style(self, t: &Theme) -> Style {
        match self {
            Tone::Ok => t.ok,
            Tone::Accent => t.accent,
            Tone::Err => t.err,
            Tone::Warn => t.warn,
            Tone::Text => t.text,
            Tone::Dim => t.dim,
        }
    }
}

// one part of a header status: text in a tone, with a state dot before it when `dot` is set and a dim key before it when `key` is set
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seg {
    pub key: Option<String>,
    pub text: String,
    pub tone: Tone,
    pub dot: bool,
}

impl Seg {
    pub fn dot(tone: Tone, text: impl Into<String>) -> Self {
        Self {
            key: None,
            text: text.into(),
            tone,
            dot: true,
        }
    }

    pub fn text(tone: Tone, text: impl Into<String>) -> Self {
        Self {
            key: None,
            text: text.into(),
            tone,
            dot: false,
        }
    }

    pub fn kv(key: impl Into<String>, tone: Tone, text: impl Into<String>) -> Self {
        Self {
            key: Some(key.into()),
            text: text.into(),
            tone,
            dot: false,
        }
    }

    fn piece(&self, t: &Theme) -> Piece {
        let text = if self.dot {
            format!("{} {}", crate::tui::ds::glyphs(t).on, self.text)
        } else {
            self.text.clone()
        };
        Piece {
            key: self.key.clone(),
            text,
            style: self.tone.style(t),
        }
    }
}

// a part of the right side of row 1 as drawn: an optional dim key, then the value in its style
struct Piece {
    key: Option<String>,
    text: String,
    style: Style,
}

impl Piece {
    fn plain(text: String, style: Style) -> Self {
        Self {
            key: None,
            text,
            style,
        }
    }

    fn width(&self) -> usize {
        self.key.as_deref().map_or(0, |k| str_width(k) + 1) + str_width(&self.text)
    }
}

// what a view says about itself in the top bar
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HeaderStatus {
    // after the breadcrumb on row 1, in place of the git branch: a branch, a task count
    pub left: Option<(String, Tone)>,
    // the right of row 1, most important first: the last parts go first when the width runs out
    pub top: Vec<Seg>,
    // the right of row 2 (the tabs row of the wide bar), joined by a separator; the last parts go first
    pub sub: Vec<String>,
    // a dim key before `sub`, which then reads in the text colour instead of muted
    pub sub_key: Option<&'static str>,
}

pub struct HeaderData {
    // the breadcrumb from the root down to where the user is; the last segment is the current place
    pub crumbs: Vec<String>,
    // branch and dirty count
    pub git: Option<(String, usize)>,
    pub badge: Option<(&'static str, String, Rgb)>,
    pub rates: Option<(f64, f64)>,
    // the shown view's own status; the badge and the rates stand in for a view that gives none
    pub status: HeaderStatus,
}

// the gap between right-hand parts of row 1 with a view status, and with the badge and rates
const TOP_GAP: usize = 3;
const TAIL_GAP: usize = 2;
// the columns of breadcrumb kept before parts on the right are dropped
const CRUMB_FLOOR: u16 = 10;

// how many leading parts of these widths fit in `avail` columns when `gap` columns lie between them
fn parts_fit(widths: &[usize], gap: usize, avail: usize) -> usize {
    let mut used = 0;
    let mut n = 0;
    for (i, w) in widths.iter().enumerate() {
        let need = used + if i > 0 { gap } else { 0 } + w;
        if need > avail {
            break;
        }
        used = need;
        n += 1;
    }
    n
}

// the right side of row 1 as styled pieces in priority order, and the gap between them
fn right_pieces(d: &HeaderData, t: &Theme) -> (Vec<Piece>, usize) {
    if !d.status.top.is_empty() {
        return (d.status.top.iter().map(|s| s.piece(t)).collect(), TOP_GAP);
    }
    let mut v = Vec::new();
    if let Some((g, s, rgb)) = &d.badge {
        v.push(Piece::plain(format!("{g} {s}"), t.fg(*rgb)));
    }
    if let Some((rx, tx)) = d.rates
        && (rx >= 1.0 || tx >= 1.0)
    {
        v.push(Piece::plain(
            format!(
                "↓{} ↑{}",
                fmt_rate(rx).trim_end_matches("/s"),
                fmt_rate(tx).trim_end_matches("/s")
            ),
            t.dim,
        ));
    }
    (v, TAIL_GAP)
}

// returns the clickable breadcrumb segments with their depth
pub fn draw_header(
    buf: &mut Buffer,
    row: Rect,
    mark: Option<Rect>,
    d: &HeaderData,
    t: &Theme,
) -> Vec<(Rect, usize)> {
    let right = row.right().saturating_sub(1);
    let (size, x0) = match mark {
        Some(m) => (crate::tui::ds::LogoSize::Bar, m.x),
        None => (crate::tui::ds::LogoSize::Compact, row.x + BAR_X),
    };
    // the right side first: it keeps its width and the left side is cut to what remains
    let floor = x0 + crate::tui::ds::logo_size(size, t.ascii).0 + 2 + CRUMB_FLOOR;
    let (pieces, gap) = right_pieces(d, t);
    let widths: Vec<usize> = pieces.iter().map(Piece::width).collect();
    let keep = parts_fit(&widths, gap, usize::from(right.saturating_sub(floor)));
    let right_w = (widths.iter().take(keep).sum::<usize>() + gap * keep.saturating_sub(1)) as u16;
    let mut rx = right.saturating_sub(right_w);
    for (i, p) in pieces.iter().take(keep).enumerate() {
        if i > 0 {
            rx += gap as u16;
        }
        if let Some(k) = &p.key {
            rx = put(buf, rx, row.y, k, right, t.dim);
            rx = put(buf, rx, row.y, " ", right, Style::new());
        }
        rx = put(buf, rx, row.y, &p.text, right, p.style);
    }
    let limit = right.saturating_sub(right_w + 2);
    let x = match mark {
        Some(m) => crate::tui::ds::logo(buf, m.x, m.y, limit, size, t),
        None => crate::tui::ds::logo(buf, x0, row.y, limit, size, t),
    };
    let mut x = put(buf, x, row.y, "  ", limit, Style::new());
    let sep = if t.ascii { CRUMB_SEP_ASCII } else { CRUMB_SEP };
    let mut hits = Vec::new();
    let last = d.crumbs.len().saturating_sub(1);
    for (i, c) in d.crumbs.iter().enumerate() {
        if i > 0 {
            x = put(buf, x, row.y, sep, limit, t.faint);
        }
        let room = usize::from(limit.saturating_sub(x));
        if room == 0 {
            break;
        }
        let x0 = x;
        x = put(
            buf,
            x,
            row.y,
            &ellipsize(c, room),
            limit,
            if i == last { t.bold } else { t.soft },
        );
        hits.push((Rect::new(x0, row.y, x - x0, 1), i));
    }
    let left = match (&d.status.left, &d.git) {
        (Some((text, tone)), _) => Some((text.clone(), tone.style(t))),
        (None, Some((branch, dirty))) => {
            let text = if *dirty > 0 {
                format!("{branch} ±{dirty}")
            } else {
                branch.clone()
            };
            Some((text, if *dirty > 0 { t.warn } else { t.dim }))
        }
        (None, None) => None,
    };
    if let Some((text, style)) = left {
        let x = put(buf, x, row.y, "   ", limit, Style::new());
        let room = usize::from(limit.saturating_sub(x));
        put(buf, x, row.y, &ellipsize(&text, room), limit, style);
    }
    hits
}

// parts from the end drop until it fits with two columns to spare
pub fn draw_status_sub(buf: &mut Buffer, row: Rect, from: u16, status: &HeaderStatus, t: &Theme) {
    let right = row.right().saturating_sub(1);
    let sep = crate::tui::ds::glyphs(t).sep;
    let key_w = status.sub_key.map_or(0, |k| str_width(k) + 1);
    let widths: Vec<usize> = status.sub.iter().map(|s| str_width(s)).collect();
    let keep = parts_fit(
        &widths,
        str_width(sep),
        usize::from(right.saturating_sub(from + 2)).saturating_sub(key_w),
    );
    if keep == 0 {
        return;
    }
    let text = status.sub[..keep].join(sep);
    let mut x = right.saturating_sub((key_w + str_width(&text)) as u16);
    if let Some(k) = status.sub_key {
        x = put(buf, x, row.y, k, right, t.dim);
        x = put(buf, x, row.y, " ", right, Style::new());
    }
    let style = if status.sub_key.is_some() {
        t.text
    } else {
        t.dim
    };
    put(buf, x, row.y, &text, right, style);
}

// the compact bar has no header row, so the project in scope sits right-aligned on the tabs row; returns its rectangle
pub fn draw_scope(buf: &mut Buffer, row: Rect, from: u16, name: &str, t: &Theme) -> Option<Rect> {
    let right = row.right().saturating_sub(1);
    let room = usize::from(right.saturating_sub(from + 2));
    if room < SCOPE_MIN {
        return None;
    }
    let text = ellipsize(name, room);
    let w = str_width(&text) as u16;
    let x = right - w;
    put(buf, x, row.y, &text, right, t.soft);
    Some(Rect::new(x, row.y, w, 1))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Level {
    Ok,
    Warn,
    Err,
}

struct Live {
    text: String,
    level: Level,
    at: Instant,
}

#[derive(Default)]
pub struct Toasts {
    cur: Option<Live>,
}

impl Toasts {
    pub fn push(&mut self, t: Toast, now: Instant) {
        let (level, text) = match t {
            Toast::Ok(s) => (Level::Ok, s),
            Toast::Warn(s) => (Level::Warn, s),
            Toast::Err(s) => (Level::Err, s),
        };
        let text = crate::tui::view::clean(&text, 200);
        self.cur = Some(Live {
            text,
            level,
            at: now,
        });
    }

    // drops a toast whose time is up
    pub fn expire(&mut self, now: Instant) {
        if self
            .cur
            .as_ref()
            .is_some_and(|c| now >= c.at + TOAST_HOLD + TOAST_FADE)
        {
            self.cur = None;
        }
    }

    pub fn active(&self) -> bool {
        self.cur.is_some()
    }

    // when the toast next changes by itself: the start of its fade, each frame of it, then its end
    pub fn deadline(&self, now: Instant) -> Option<Instant> {
        let c = self.cur.as_ref()?;
        let fade = c.at + TOAST_HOLD;
        if now >= fade + TOAST_FADE {
            return None;
        }
        Some(if now < fade {
            fade
        } else {
            (now + FRAME).min(fade + TOAST_FADE)
        })
    }

    // the text, its style and how many columns it needs, faded by age
    fn view(&self, now: Instant, t: &Theme) -> Option<(String, Style)> {
        let c = self.cur.as_ref()?;
        let (glyph, base) = match c.level {
            Level::Ok => ("✓", theme::OK),
            Level::Warn => ("!", theme::WARN),
            Level::Err => ("✗", theme::ERR),
        };
        let p = anim::progress(c.at + TOAST_HOLD, now, TOAST_FADE);
        let style = if t.mono() {
            if p > 0.5 { t.dim } else { t.bold }
        } else {
            t.fg(t.tone_rgb(base).mix(t.tone_rgb(theme::FAINT), p))
        };
        Some((format!("{glyph} {}", c.text), style))
    }
}

// the most keys a footer shows; the rest live in Help
pub const FOOTER_KEYS: usize = 6;

// the keys a footer row keeps at `width`: whole items from the front, and the pinned last one whenever it fits at all
pub fn footer_fit(keys: &[(&str, &str)], width: usize, pin_last: bool) -> Vec<usize> {
    let item = |i: usize| str_width(keys[i].0) + 1 + str_width(keys[i].1);
    let gap = usize::from(FOOTER_GAP);
    let (body, pinned) = match (pin_last, keys.len()) {
        (true, l) if l > 0 => ((FOOTER_KEYS - 1).min(l - 1), Some(l - 1)),
        (_, l) => (FOOTER_KEYS.min(l), None),
    };
    let reserve = pinned.map_or(0, item);
    let mut used = 0;
    let mut out = Vec::new();
    for i in 0..body {
        let need = item(i) + if out.is_empty() { 0 } else { gap };
        let tail = if reserve > 0 { reserve + gap } else { 0 };
        if used + need + tail > width {
            break;
        }
        used += need;
        out.push(i);
    }
    if let Some(p) = pinned
        && used + reserve + if out.is_empty() { 0 } else { gap } <= width
    {
        out.push(p);
    }
    out
}

// whole items drop from the middle when they do not fit, so a pinned last item (help) stays.
// the footer is the terminal's last row, so its right and bottom edges are the terminal size the breakpoint is read from
pub fn draw_footer(
    buf: &mut Buffer,
    row: Rect,
    keys: &[(&str, &str)],
    pin_last: bool,
    toast: &Toasts,
    now: Instant,
    t: &Theme,
) {
    let right = row.right();
    let mut limit = right.saturating_sub(1);
    let live = toast.view(now, t);
    if let Some((text, style)) = &live {
        let room = usize::from(row.width.saturating_sub(12));
        let text = ellipsize(text, room);
        let w = str_width(&text) as u16;
        put(
            buf,
            right.saturating_sub(w + 1),
            row.y,
            &text,
            right,
            *style,
        );
        limit = right.saturating_sub(w + 3);
    }
    let mut x = row.x + 1;
    let shown = footer_fit(keys, usize::from(limit.saturating_sub(x)), pin_last);
    for (n, i) in shown.into_iter().enumerate() {
        let (k, what) = keys[i];
        if n > 0 {
            x = put(
                buf,
                x,
                row.y,
                &" ".repeat(usize::from(FOOTER_GAP)),
                limit,
                Style::new(),
            );
        }
        x = put(buf, x, row.y, k, limit, t.key);
        x = put(buf, x, row.y, " ", limit, Style::new());
        x = put(buf, x, row.y, what, limit, t.dim);
    }
    if live.is_none() {
        let name = Breakpoint::of(right, row.bottom()).name();
        let nx = right.saturating_sub(str_width(name) as u16 + 1);
        if nx >= x + FOOTER_GAP {
            put(buf, nx, row.y, name, right, t.faint);
        }
    }
}

// the sorry screen below the floor
pub fn draw_floor(buf: &mut Buffer, area: Rect, scope: &str, t: &Theme) {
    let r = area.right();
    let mut y = area.y;
    let mut line = |s: &str, st: Style| {
        if y < area.bottom() {
            put(buf, area.x, y, s, r, st);
            y += 1;
        }
    };
    line("proj", t.bold);
    line(scope, t.dim);
    line(&format!("needs {MIN_W}x{MIN_H}"), t.warn);
    line(&format!("is {}x{}", area.width, area.height), t.dim);
}

pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    for para in text.split('\n') {
        let mut line = String::new();
        for word in para.split_whitespace() {
            let w = ellipsize(word, width.max(1));
            if !line.is_empty() && str_width(&line) + 1 + str_width(&w) > width {
                out.push(std::mem::take(&mut line));
            }
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(&w);
        }
        out.push(line);
    }
    out
}

// an open card: a plain modal, or the folder prompt, which owns what it asks
pub struct Open {
    modal: Option<Modal>,
    input: Option<TextInput>,
    folder: Option<FolderPrompt>,
    // the first list row shown, and how many the last frame had room for
    scroll: usize,
    rows: usize,
}

#[derive(Default)]
pub struct Modals {
    stack: Vec<Open>,
}

pub enum ModalOut {
    Idle,
    Changed,
    Closed,
    // the modal closed and produced this effect
    Run(Effect),
}

impl Modals {
    pub fn open(&self) -> bool {
        !self.stack.is_empty()
    }

    pub fn captures_text(&self) -> bool {
        self.stack.last().is_some_and(|m| {
            m.input.is_some() || m.folder.as_ref().is_some_and(FolderPrompt::typing)
        })
    }

    // identifies the top card so the shell can dissolve when it changes
    pub fn id(&self) -> usize {
        self.stack.len()
    }

    pub fn push(&mut self, m: Modal) {
        let open = match m {
            Modal::Folder(ask) => Open {
                modal: None,
                input: None,
                folder: Some(FolderPrompt::new(*ask)),
                scroll: 0,
                rows: 0,
            },
            m => {
                let input = match &m {
                    Modal::Text { initial, .. } => Some(TextInput::single().with_text(initial)),
                    _ => None,
                };
                Open {
                    modal: Some(m),
                    input,
                    folder: None,
                    scroll: 0,
                    rows: 0,
                }
            }
        };
        self.stack.push(open);
    }

    pub fn close(&mut self) {
        self.stack.pop();
    }

    pub fn paste(&mut self, s: &str) -> bool {
        let Some(top) = self.stack.last_mut() else {
            return false;
        };
        if let Some(f) = top.folder.as_mut() {
            return f.paste(s);
        }
        top.input
            .as_mut()
            .is_some_and(|i| i.paste(s) == Out::Changed)
    }

    pub fn key(&mut self, k: KeyEvent) -> ModalOut {
        if k.kind == KeyEventKind::Release {
            return ModalOut::Idle;
        }
        let repeat = k.kind == KeyEventKind::Repeat;
        let Some(top) = self.stack.last_mut() else {
            return ModalOut::Idle;
        };
        if let Some(f) = top.folder.as_mut() {
            return match f.key(k) {
                Step::Idle => ModalOut::Idle,
                Step::Changed => ModalOut::Changed,
                Step::Cancel => {
                    self.stack.pop();
                    ModalOut::Closed
                }
                Step::Done(e) => {
                    self.stack.pop();
                    ModalOut::Run(e)
                }
            };
        }
        let Some(modal) = top.modal.as_ref() else {
            return ModalOut::Idle;
        };
        match modal {
            Modal::Confirm { .. } => match k.code {
                _ if repeat => ModalOut::Idle,
                KeyCode::Char('y' | 'Y') => match self.stack.pop() {
                    Some(Open {
                        modal: Some(Modal::Confirm { yes, .. }),
                        ..
                    }) => ModalOut::Run(*yes),
                    _ => ModalOut::Closed,
                },
                KeyCode::Char('n' | 'N') | KeyCode::Esc => {
                    self.stack.pop();
                    ModalOut::Closed
                }
                _ => ModalOut::Idle,
            },
            Modal::Folder(_) => ModalOut::Idle,
            Modal::List { items, .. } => {
                let (n, page) = (items.len(), top.rows.max(1));
                let last = n.saturating_sub(page);
                let to = match k.code {
                    KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') if !repeat => {
                        self.stack.pop();
                        return ModalOut::Closed;
                    }
                    KeyCode::Up | KeyCode::Char('k') => top.scroll.saturating_sub(1),
                    KeyCode::Down | KeyCode::Char('j') => top.scroll + 1,
                    KeyCode::PageUp => top.scroll.saturating_sub(page),
                    KeyCode::PageDown | KeyCode::Char(' ') => top.scroll + page,
                    KeyCode::Home | KeyCode::Char('g') => 0,
                    KeyCode::End | KeyCode::Char('G') => last,
                    _ => return ModalOut::Idle,
                };
                let to = to.min(last);
                if to == top.scroll {
                    return ModalOut::Idle;
                }
                top.scroll = to;
                ModalOut::Changed
            }
            Modal::Card { .. } => {
                if repeat {
                    return ModalOut::Idle;
                }
                if k.modifiers.contains(KeyModifiers::CONTROL) {
                    return ModalOut::Idle;
                }
                self.stack.pop();
                ModalOut::Closed
            }
            Modal::Text { .. } => {
                let Some(input) = top.input.as_mut() else {
                    return ModalOut::Idle;
                };
                match input.key(k) {
                    Out::Idle => ModalOut::Idle,
                    Out::Changed => ModalOut::Changed,
                    Out::Cancel => {
                        self.stack.pop();
                        ModalOut::Closed
                    }
                    Out::Submit => {
                        let text = input.text().trim().to_owned();
                        match self.stack.pop() {
                            Some(Open {
                                modal: Some(Modal::Text { submit, .. }),
                                ..
                            }) => ModalOut::Run(submit(text)),
                            _ => ModalOut::Closed,
                        }
                    }
                }
            }
        }
    }

    // draws the top card centred in `area`; returns the cursor cell for a text card or a typed folder
    pub fn draw(&mut self, f: &mut Frame, area: Rect, t: &Theme) -> Option<(u16, u16)> {
        let top = self.stack.last_mut()?;
        if let Some(fp) = top.folder.as_mut() {
            return fp.draw(f, area, t);
        }
        match top.modal.as_ref()? {
            Modal::Folder(_) => None,
            Modal::Confirm { title, body, .. } => {
                let w = area.width.saturating_sub(4).clamp(24, 60);
                let lines = wrap(body, usize::from(w.saturating_sub(4)));
                let h = (lines.len() as u16 + 4).min(area.height);
                let inner = card(f, area, w, h, title, t);
                let buf = f.buffer_mut();
                for (i, l) in lines.iter().enumerate() {
                    put(buf, inner.x, inner.y + i as u16, l, inner.right(), t.text);
                }
                let y = inner.y + lines.len() as u16 + 1;
                put_keys(buf, inner, y, &[("y", "yes"), ("n", "no")], t);
                None
            }
            Modal::List {
                title,
                lines,
                items,
            } => {
                let w = area.width.saturating_sub(4).clamp(24, 80);
                let head: Vec<String> = lines
                    .iter()
                    .flat_map(|l| wrap(l, usize::from(w.saturating_sub(4))))
                    .collect();
                // head, a gap, the rows, a gap, the position and keys
                let want = head.len() + 1 + items.len() + 2;
                let h = (want as u16 + 2).min(area.height);
                let inner = card(f, area, w, h, title, t);
                let rows = usize::from(inner.height)
                    .saturating_sub(head.len() + 3)
                    .max(1);
                top.rows = rows;
                top.scroll = top.scroll.min(items.len().saturating_sub(rows));
                let buf = f.buffer_mut();
                for (i, l) in head.iter().enumerate() {
                    put(buf, inner.x, inner.y + i as u16, l, inner.right(), t.text);
                }
                let y0 = inner.y + head.len() as u16 + 1;
                let g = crate::tui::ds::glyphs(t);
                for (i, item) in items.iter().skip(top.scroll).take(rows).enumerate() {
                    let x = put(buf, inner.x, y0 + i as u16, g.off, inner.right(), t.warn);
                    put(
                        buf,
                        x + 1,
                        y0 + i as u16,
                        &ellipsize(item, usize::from(inner.right().saturating_sub(x + 1))),
                        inner.right(),
                        t.text,
                    );
                }
                let y = inner.bottom().saturating_sub(1);
                if items.len() > rows {
                    let pos = format!(
                        "{}-{} of {}",
                        top.scroll + 1,
                        (top.scroll + rows).min(items.len()),
                        items.len()
                    );
                    put(buf, inner.x, y, &pos, inner.right(), t.dim);
                    put_keys(buf, inner, y, &[("j k", "scroll"), ("esc", "close")], t);
                } else {
                    put_keys(buf, inner, y, &[("esc", "close")], t);
                }
                None
            }
            Modal::Card { title, lines } => {
                let w = area.width.saturating_sub(4).clamp(24, 72);
                let wrapped: Vec<String> = lines
                    .iter()
                    .flat_map(|l| wrap(l, usize::from(w.saturating_sub(4))))
                    .collect();
                let h = (wrapped.len() as u16 + 4).min(area.height);
                let inner = card(f, area, w, h, title, t);
                let buf = f.buffer_mut();
                for (i, l) in wrapped.iter().enumerate() {
                    put(buf, inner.x, inner.y + i as u16, l, inner.right(), t.text);
                }
                put_keys(
                    buf,
                    inner,
                    inner.y + wrapped.len() as u16 + 1,
                    &[("any key", "close")],
                    t,
                );
                None
            }
            Modal::Text { title, label, .. } => {
                let w = area.width.saturating_sub(4).clamp(28, 64);
                let inner = card(f, area, w, 7.min(area.height), title, t);
                let buf = f.buffer_mut();
                put(buf, inner.x, inner.y, label, inner.right(), t.dim);
                let field = Rect::new(inner.x + 2, inner.y + 1, inner.width.saturating_sub(2), 1);
                put(buf, inner.x, inner.y + 1, "›", inner.right(), t.accent);
                let cursor = top
                    .input
                    .as_mut()
                    .and_then(|i| i.draw(buf, field, t, true, ""));
                put_keys(
                    buf,
                    inner,
                    inner.y + 3,
                    &[("enter", "ok"), ("esc", "cancel")],
                    t,
                );
                cursor
            }
        }
    }
}

pub(super) fn put_keys(buf: &mut Buffer, inner: Rect, y: u16, items: &[(&str, &str)], t: &Theme) {
    if y >= inner.bottom() {
        return;
    }
    let w: usize = items
        .iter()
        .map(|(k, v)| str_width(k) + 1 + str_width(v))
        .sum::<usize>()
        + 3 * items.len().saturating_sub(1);
    let mut x = inner.x + inner.width.saturating_sub(w as u16) / 2;
    for (i, (k, v)) in items.iter().enumerate() {
        if i > 0 {
            x = put(buf, x, y, "   ", inner.right(), Style::new());
        }
        x = put(buf, x, y, k, inner.right(), t.key);
        x = put(buf, x, y, " ", inner.right(), Style::new());
        x = put(buf, x, y, v, inner.right(), t.dim);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::theme::Depth;
    use ratatui::{Terminal, backend::TestBackend, crossterm::event::KeyEventState};

    fn press(c: KeyCode) -> KeyEvent {
        KeyEvent {
            code: c,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn text(buf: &Buffer, y: u16) -> String {
        (0..buf.area.width)
            .map(|x| buf[(x, y)].symbol())
            .collect::<String>()
            .trim_end()
            .to_owned()
    }

    #[test]
    fn the_floor_and_compact_breakpoints() {
        assert!(split(Rect::new(0, 0, 35, 24)).is_none());
        assert!(split(Rect::new(0, 0, 80, 7)).is_none());
        let f = split(Rect::new(0, 0, 80, 24)).unwrap();
        assert_eq!(
            (
                f.header.unwrap().y,
                f.tabs.y,
                f.rule.unwrap().y,
                f.content.y,
                f.content.height,
                f.footer.y
            ),
            (0, 1, 2, 3, 20, 23)
        );
        let c = split(Rect::new(0, 0, 80, 19)).unwrap();
        assert!(c.header.is_none() && c.rule.is_none());
        assert_eq!(
            (c.tabs.y, c.content.y, c.content.height, c.footer.y),
            (0, 1, 17, 18)
        );
        let min = split(Rect::new(0, 0, MIN_W, MIN_H)).unwrap();
        assert_eq!(min.content.height, 6);
    }

    #[test]
    fn wide_terminals_use_the_whole_width_and_every_row_shares_it() {
        let f = split(Rect::new(0, 0, 200, 50)).unwrap();
        assert_eq!((f.column.x, f.column.width), (0, 200));
        for r in [f.content, f.footer, f.rule.unwrap(), f.header.unwrap()] {
            assert_eq!((r.x, r.width), (0, 200));
        }
        assert_eq!(
            f.tabs.right(),
            200,
            "the tabs run to the right edge from under the wordmark"
        );
        let narrow = split(Rect::new(0, 0, 100, 30)).unwrap();
        assert_eq!((narrow.column.x, narrow.column.width), (0, 100));
    }

    #[test]
    fn the_top_bar_takes_two_rows_with_the_mark_across_them_and_the_tabs_under_the_wordmark() {
        let f = split(Rect::new(0, 0, 100, 30)).unwrap();
        let m = f.mark.expect("a wide bar has the diagonal mark");
        assert_eq!((m.x, m.y, m.height), (BAR_X, 0, 2));
        assert_eq!(f.tabs.y, 1);
        assert_eq!(
            f.tabs.x + 1,
            m.right() + BAR_GAP,
            "the first tab lines up with the wordmark"
        );
        let compact = split(Rect::new(0, 0, BAR_MIN_W - 1, 30)).unwrap();
        assert!(
            compact.mark.is_none(),
            "below the width threshold the mark is one row"
        );
        assert_eq!(
            (compact.tabs.x, compact.tabs.y, compact.header.unwrap().y),
            (0, 1, 0)
        );
    }

    #[test]
    fn the_header_draws_the_diagonal_mark_the_coloured_wordmark_and_a_clickable_breadcrumb() {
        let t = Theme::new(Depth::True);
        for (w, wide) in [(100u16, true), (BAR_MIN_W - 1, false)] {
            let f = split(Rect::new(0, 0, w, 30)).unwrap();
            let mut buf = Buffer::empty(Rect::new(0, 0, w, 3));
            let d = HeaderData {
                crumbs: vec!["Home".into(), "test-project".into()],
                git: None,
                badge: None,
                rates: None,
                status: HeaderStatus::default(),
            };
            let hits = draw_header(&mut buf, f.header.unwrap(), f.mark, &d, &t);
            let (r0, r1) = (text(&buf, 0), text(&buf, 1));
            if wide {
                assert!(r0.starts_with(" ██─┐  proj  Home › test-project"), "{r0:?}");
                assert!(
                    r1.starts_with("  └─┘"),
                    "the outlined square sits on the second row: {r1:?}"
                );
            } else {
                assert!(r0.starts_with(" ■□ proj  Home › test-project"), "{r0:?}");
                assert!(
                    r1.is_empty(),
                    "the compact bar leaves the second row to the tabs: {r1:?}"
                );
            }
            let px = r0
                .find("proj")
                .map(|b| r0[..b].chars().count() as u16)
                .unwrap();
            assert_eq!(
                buf[(px, 0)].fg,
                t.accent.fg.unwrap(),
                "proj takes the accent"
            );
            assert_eq!(hits.iter().map(|(_, i)| *i).collect::<Vec<_>>(), [0, 1]);
            let (home, _) = hits[0];
            assert_eq!(buf[(home.x, 0)].symbol(), "H");
            assert_eq!(home.width, 4);
        }
    }

    #[test]
    fn tabs_shorten_then_collapse_to_digits_as_the_width_shrinks() {
        let labels = [
            "Overview", "Sync", "Git", "Builds", "Machines", "Jobs", "Account", "Help",
        ];
        let full = TabBar::layout(0, 90, &labels, Route::Git);
        assert_eq!(full.len(), 8);
        assert!(full.windows(2).all(|w| w[0].x + w[0].w + TAB_GAP == w[1].x));
        assert_eq!(full[0].text, "Overview");
        let mid = TabBar::layout(0, 66, &labels, Route::Git);
        assert_eq!(mid[0].text, "Over", "short labels before digits");
        assert!(mid.iter().all(|t| !t.text.is_empty()));
        let tiny = TabBar::layout(0, 36, &labels, Route::Git);
        for lay in [&full, &mid, &tiny] {
            assert!(lay.iter().all(|t| t.x + t.w <= 90));
        }
        assert!(
            TabBar::layout(0, 36, &labels, Route::Git)
                .iter()
                .all(|t| t.x + t.w <= 36)
        );
    }

    #[test]
    fn narrow_tabs_keep_the_current_label_and_a_digit_for_the_rest_with_tight_gaps() {
        let labels = [
            "Overview", "Sync", "Git", "Builds", "Machines", "Jobs", "Account", "Help",
        ];
        for r in Route::ALL {
            let lay = TabBar::layout(0, 43, &labels, r);
            let shown: Vec<&str> = lay.iter().map(|t| t.text.as_str()).collect();
            assert_eq!(
                shown.iter().filter(|s| !s.is_empty()).count(),
                1,
                "{r:?}: one label: {shown:?}"
            );
            let cur = &lay[r.index()];
            assert_eq!(
                cur.text,
                labels[r.index()],
                "the current tab keeps its label"
            );
            assert!(lay.iter().all(|t| t.x + t.w <= 43));
            assert!(
                lay.windows(2)
                    .all(|w| w[1].x == w[0].x + w[0].w + TAB_TIGHT),
                "tight and even gaps: {lay:?}"
            );
        }
        let lay = TabBar::layout(0, 36, &labels, Route::Account);
        assert_eq!(lay[6].text, "Account");
        assert!(lay.iter().all(|t| t.x + t.w <= 36), "{lay:?}");
    }

    #[test]
    fn the_compact_bar_draws_the_current_label_and_the_project_after_the_tabs() {
        let t = Theme::new(Depth::True);
        let labels = [
            "Overview", "Sync", "Git", "Builds", "Machines", "Jobs", "Account", "Help",
        ];
        let f = split(Rect::new(0, 0, 44, 12)).unwrap();
        assert!(
            f.header.is_none(),
            "below the compact height there is no header row"
        );
        let mut buf = Buffer::empty(Rect::new(0, 0, 44, 1));
        let mut tabs = TabBar::new(Instant::now());
        let hits = tabs.draw(
            &mut buf,
            f.tabs,
            f.rule,
            Route::Builds,
            &labels,
            Instant::now(),
            Motion::Off,
            &t,
        );
        let end = hits.iter().map(|(r, _)| r.right()).max().unwrap();
        let scope = draw_scope(&mut buf, f.tabs, end, "my-project", &t)
            .expect("room for the project name beside the tabs");
        let row = text(&buf, 0);
        assert!(row.contains("4 Builds"), "{row:?}");
        assert!(
            ["1", "2", "3", "5", "6", "7", "8"]
                .iter()
                .all(|d| row.contains(d)),
            "{row:?}"
        );
        assert!(!row.contains("Sync") && !row.contains("Git"), "{row:?}");
        assert!(row.trim_end().ends_with("my-project"), "{row:?}");
        assert!(scope.x >= end + 2, "clear of the tabs: {scope:?} {end}");
        assert_eq!(hits.len(), 8, "every digit stays clickable");
        let mut tiny = Buffer::empty(Rect::new(0, 0, 36, 1));
        let end = Rect::new(0, 0, 36, 1).right() - 8;
        assert!(draw_scope(&mut tiny, Rect::new(0, 0, 36, 1), end, "site", &t).is_none());
    }

    #[test]
    fn the_underline_sits_under_the_active_tab_and_glides_to_the_next() {
        let t = Theme::new(Depth::True);
        let labels = [
            "Overview", "Sync", "Git", "Builds", "Machines", "Jobs", "Account", "Help",
        ];
        let tabs = Rect::new(0, 1, 80, 1);
        let rule = Rect::new(0, 2, 80, 1);
        let mut bar = TabBar::new(Instant::now());
        let mut buf = Buffer::empty(Rect::new(0, 0, 80, 3));
        let t0 = Instant::now();
        let hits = bar.draw(
            &mut buf,
            tabs,
            Some(rule),
            Route::Overview,
            &labels,
            t0,
            Motion::Full,
            &t,
        );
        let lay = TabBar::layout(0, 80, &labels, Route::Overview);
        let heavy = |buf: &Buffer| {
            (0..80u16)
                .filter(|x| buf[(*x, 2)].symbol() == "━")
                .collect::<Vec<_>>()
        };
        assert_eq!(heavy(&buf).first().copied(), Some(lay[0].x));
        assert_eq!(heavy(&buf).len(), usize::from(lay[0].w));
        assert_eq!(hits.len(), 8);
        bar.draw(
            &mut buf,
            tabs,
            Some(rule),
            Route::Git,
            &labels,
            t0,
            Motion::Full,
            &t,
        );
        assert!(bar.moving(t0 + Duration::from_millis(50)));
        let mut mid = Buffer::empty(Rect::new(0, 0, 80, 3));
        bar.draw(
            &mut mid,
            tabs,
            Some(rule),
            Route::Git,
            &labels,
            t0 + Duration::from_millis(100),
            Motion::Full,
            &t,
        );
        let m = heavy(&mid).first().copied().unwrap();
        assert!(m > lay[0].x && m < lay[2].x, "{m}");
        let mut end = Buffer::empty(Rect::new(0, 0, 80, 3));
        bar.draw(
            &mut end,
            tabs,
            Some(rule),
            Route::Git,
            &labels,
            t0 + SLIDE * 2,
            Motion::Full,
            &t,
        );
        assert_eq!(heavy(&end).first().copied(), Some(lay[2].x));
        assert!(!bar.moving(t0 + SLIDE * 2));
    }

    #[test]
    fn with_motion_off_the_underline_jumps() {
        let t = Theme::new(Depth::True);
        let labels = [
            "Overview", "Sync", "Git", "Builds", "Machines", "Jobs", "Account", "Help",
        ];
        let (tabs, rule) = (Rect::new(0, 1, 80, 1), Rect::new(0, 2, 80, 1));
        let mut bar = TabBar::new(Instant::now());
        let mut buf = Buffer::empty(Rect::new(0, 0, 80, 3));
        let t0 = Instant::now();
        bar.draw(
            &mut buf,
            tabs,
            Some(rule),
            Route::Overview,
            &labels,
            t0,
            Motion::Off,
            &t,
        );
        bar.draw(
            &mut buf,
            tabs,
            Some(rule),
            Route::Help,
            &labels,
            t0,
            Motion::Off,
            &t,
        );
        assert!(!bar.moving(t0));
    }

    #[test]
    fn a_toast_holds_fades_and_expires_on_a_simulated_clock() {
        let t0 = Instant::now();
        let mut ts = Toasts::default();
        assert_eq!(ts.deadline(t0), None);
        ts.push(Toast::Ok("pushed main".into()), t0);
        assert_eq!(ts.deadline(t0), Some(t0 + TOAST_HOLD));
        let mid = t0 + TOAST_HOLD + Duration::from_millis(500);
        assert_eq!(ts.deadline(mid), Some(mid + FRAME));
        ts.expire(mid);
        assert!(ts.active());
        ts.expire(t0 + TOAST_HOLD + TOAST_FADE);
        assert!(!ts.active());
        assert_eq!(ts.deadline(t0 + Duration::from_secs(9)), None);
    }

    #[test]
    fn the_footer_drops_whole_keys_that_do_not_fit_and_keeps_the_toast() {
        let t = Theme::new(Depth::Mono);
        let mut buf = Buffer::empty(Rect::new(0, 0, 40, 1));
        let mut ts = Toasts::default();
        let now = Instant::now();
        ts.push(Toast::Warn("conflict".into()), now);
        let keys = [
            ("r", "refresh"),
            ("enter", "open"),
            ("tab", "focus pane"),
            ("q", "quit"),
        ];
        draw_footer(&mut buf, Rect::new(0, 0, 40, 1), &keys, false, &ts, now, &t);
        let line = text(&buf, 0);
        assert!(line.ends_with("! conflict"), "{line:?}");
        assert!(line.contains("r refresh"), "{line:?}");
        assert!(!line.contains("focus pa"), "no half keys: {line:?}");
    }

    #[test]
    fn the_footer_keeps_at_most_six_keys_and_the_pinned_help_survives_a_narrow_row() {
        let keys = [
            ("enter", "open"),
            ("tab", "next"),
            ("c", "host on cloud"),
            ("M", "mount"),
            ("n", "new project"),
            ("f", "link folder"),
            ("w", "web"),
            ("?", "help"),
        ];
        let all = footer_fit(&keys, 200, true);
        assert_eq!(all.len(), FOOTER_KEYS);
        assert_eq!(all.last(), Some(&7), "help comes last");
        let narrow = footer_fit(&keys, 30, true);
        assert_eq!(narrow.last(), Some(&7), "{narrow:?}");
        assert!(narrow.len() < all.len());
        let t = Theme::new(Depth::True);
        let mut buf = Buffer::empty(Rect::new(0, 0, 80, 1));
        draw_footer(
            &mut buf,
            Rect::new(0, 0, 80, 1),
            &keys,
            true,
            &Toasts::default(),
            Instant::now(),
            &t,
        );
        let line = text(&buf, 0);
        let keys_only = line.trim_end_matches("compact").trim_end();
        assert!(keys_only.ends_with("? help"), "{line:?}");
        assert!(str_width(&line) <= 80);
        assert_eq!(buf[(1, 0)].fg, t.key.fg.unwrap(), "keys take the accent");
        assert_eq!(buf[(7, 0)].fg, t.dim.fg.unwrap(), "labels are muted");
    }

    #[test]
    fn the_header_keeps_the_breadcrumb_and_git_and_cuts_with_an_ellipsis() {
        let t = Theme::new(Depth::Mono);
        let mut buf = Buffer::empty(Rect::new(0, 0, 60, 1));
        let d = HeaderData {
            crumbs: vec!["Home".into(), "a-very-long-project-name-indeed".into()],
            git: Some(("main".into(), 4)),
            badge: Some(("●", "live".into(), theme::OK)),
            rates: Some((2048.0, 0.0)),
            status: HeaderStatus::default(),
        };
        draw_header(&mut buf, Rect::new(0, 0, 60, 1), None, &d, &t);
        let line = text(&buf, 0);
        assert!(line.starts_with(" ■□ proj  Home ›"), "{line:?}");
        assert!(
            line.ends_with("● live") || line.contains("live"),
            "{line:?}"
        );
        assert!(line.contains('…'), "{line:?}");
    }

    fn status(left: Option<(&str, Tone)>, top: Vec<Seg>, sub: &[&str]) -> HeaderStatus {
        HeaderStatus {
            left: left.map(|(s, t)| (s.to_owned(), t)),
            top,
            sub: sub.iter().map(|s| (*s).to_owned()).collect(),
            sub_key: None,
        }
    }

    fn builds_status() -> HeaderStatus {
        status(
            Some(("12 tasks", Tone::Dim)),
            vec![
                Seg::dot(Tone::Accent, "1 running"),
                Seg::text(Tone::Dim, "cache hit 94% today"),
            ],
            &["pnpm", "cargo", "turbo"],
        )
    }

    fn git_status() -> HeaderStatus {
        status(
            Some(("feat/billing ↑2", Tone::Dim)),
            vec![
                Seg::dot(Tone::Ok, "claim held"),
                Seg::text(Tone::Dim, "pr #52 checks 2/3"),
            ],
            &["github.com"],
        )
    }

    fn sync_status() -> HeaderStatus {
        status(
            None,
            vec![
                Seg::dot(Tone::Ok, "live"),
                Seg::text(Tone::Dim, "hosting on cloud"),
            ],
            &["2 guests", "up 2h 14m"],
        )
    }

    // the two header rows as the app draws them: the bar, the tabs, then the second-row status on the wide bar
    fn bar(w: u16, route: Route, s: HeaderStatus) -> (String, String, u16, Vec<(Rect, usize)>) {
        let t = Theme::new(Depth::True);
        let f = split(Rect::new(0, 0, w, 30)).unwrap();
        let mut buf = Buffer::empty(Rect::new(0, 0, w, 3));
        let crumbs = vec!["Home".into(), "myapp".into(), route.label().to_owned()];
        let d = HeaderData {
            crumbs,
            git: Some(("main".into(), 0)),
            badge: None,
            rates: None,
            status: s.clone(),
        };
        let hits = draw_header(&mut buf, f.header.unwrap(), f.mark, &d, &t);
        let labels = [
            "Overview", "Sync", "Git", "Builds", "Machines", "Jobs", "Account", "Help",
        ];
        let mut tabs = TabBar::new(Instant::now());
        let tab_hits = tabs.draw(
            &mut buf,
            f.tabs,
            f.rule,
            route,
            &labels,
            Instant::now(),
            Motion::Off,
            &t,
        );
        let end = tab_hits.iter().map(|(r, _)| r.right()).max().unwrap();
        if f.mark.is_some() {
            draw_status_sub(&mut buf, f.tabs, end, &s, &t);
        }
        (text(&buf, 0), text(&buf, 1), end, hits)
    }

    // no breadcrumb cell lies within two columns of the right-hand status
    fn assert_clear_of_crumbs(r0: &str, right_start: &str, hits: &[(Rect, usize)]) {
        let col = r0
            .find(right_start)
            .map(|b| r0[..b].chars().count() as u16)
            .unwrap_or_else(|| panic!("{right_start:?} missing: {r0:?}"));
        assert!(
            hits.iter().all(|(r, _)| r.right() + 2 <= col),
            "crumbs reach the status at {col}: {r0:?}"
        );
    }

    #[test]
    fn the_wide_bar_shows_a_views_status_on_both_rows() {
        let (r0, r1, _, hits) = bar(120, Route::Builds, builds_status());
        assert!(r0.ends_with("● 1 running   cache hit 94% today"), "{r0:?}");
        assert!(
            r0.contains("Home › myapp › Builds   12 tasks"),
            "the left status follows the crumbs: {r0:?}"
        );
        assert!(r1.ends_with("pnpm · cargo · turbo"), "{r1:?}");
        assert_clear_of_crumbs(&r0, "● 1 running", &hits);
        let (r0, r1, _, _) = bar(120, Route::Git, git_status());
        assert!(
            r0.contains("Home › myapp › Git   feat/billing ↑2"),
            "{r0:?}"
        );
        assert!(r0.ends_with("● claim held   pr #52 checks 2/3"), "{r0:?}");
        assert!(r1.ends_with("github.com"), "{r1:?}");
        let (r0, r1, _, _) = bar(120, Route::Sync, sync_status());
        assert!(r0.ends_with("● live   hosting on cloud"), "{r0:?}");
        assert!(r1.ends_with("2 guests · up 2h 14m"), "{r1:?}");
    }

    #[test]
    fn a_left_status_replaces_the_git_branch_and_without_one_the_branch_stays() {
        let (r0, _, _, _) = bar(100, Route::Sync, HeaderStatus::default());
        assert!(
            r0.contains("Home › myapp › Sync   main"),
            "no status leaves the branch: {r0:?}"
        );
        let (r0, _, _, _) = bar(100, Route::Sync, sync_status());
        assert!(
            r0.contains("Home › myapp › Sync   main"),
            "a status with no left part leaves the branch: {r0:?}"
        );
        let (r0, _, _, _) = bar(100, Route::Builds, builds_status());
        assert!(
            !r0.contains("main"),
            "a left part takes the branch's place: {r0:?}"
        );
    }

    #[test]
    fn without_a_view_status_the_badge_and_rates_keep_the_right_of_row_one() {
        let t = Theme::new(Depth::True);
        let mut buf = Buffer::empty(Rect::new(0, 0, 100, 1));
        let d = HeaderData {
            crumbs: vec!["Home".into()],
            git: None,
            badge: Some(("●", "2 guests live".into(), theme::OK)),
            rates: Some((2048.0, 0.0)),
            status: HeaderStatus::default(),
        };
        draw_header(&mut buf, Rect::new(0, 0, 100, 1), None, &d, &t);
        let line = text(&buf, 0);
        assert!(
            line.contains("● 2 guests live  ↓") && line.contains(" ↑-"),
            "{line:?}"
        );
    }

    #[test]
    fn the_compact_bar_shows_row_one_only_and_drops_parts_from_the_end() {
        let t = Theme::new(Depth::True);
        for (w, want, gone) in [
            (59, "● 1 running   cache hit 94% today", ""),
            (44, "● 1 running", "cache hit"),
            (36, "● 1 running", "cache hit"),
        ] {
            let (r0, r1, _, hits) = bar(w, Route::Builds, builds_status());
            assert!(r0.ends_with(want), "{w}: {r0:?}");
            assert!(gone.is_empty() || !r0.contains(gone), "{w}: {r0:?}");
            assert!(
                r1.is_empty() || !r1.contains("pnpm"),
                "the compact bar has no second-row status: {r1:?}"
            );
            assert_clear_of_crumbs(&r0, "● 1 running", &hits);
            assert!(str_width(&r0) <= usize::from(w));
        }
        let (r0, _, _, hits) = bar(44, Route::Git, git_status());
        assert!(r0.ends_with("● claim held"), "{r0:?}");
        assert!(!r0.contains("pr #52"), "{r0:?}");
        assert_clear_of_crumbs(&r0, "● claim held", &hits);
        assert_eq!(
            hits.first().map(|(r, _)| r.x),
            Some(1 + crate::tui::ds::logo_size(crate::tui::ds::LogoSize::Compact, t.ascii).0 + 2),
            "the crumbs start after the mark"
        );
    }

    #[test]
    fn a_part_too_wide_for_the_bar_is_dropped_whole_and_the_crumbs_stay() {
        let s = status(
            None,
            vec![
                Seg::dot(
                    Tone::Ok,
                    "a very long state that cannot fit in a narrow bar",
                ),
                Seg::text(Tone::Dim, "more"),
            ],
            &[],
        );
        let (r0, _, _, _) = bar(40, Route::Sync, s);
        assert!(r0.starts_with(" ■□ proj  Home"), "{r0:?}");
        assert!(!r0.contains("state") && !r0.contains("more"), "{r0:?}");
    }

    #[test]
    fn the_second_row_status_never_overlaps_the_tabs() {
        for w in [60u16, 64, 70, 80, 100, 140] {
            let (_, r1, end, _) = bar(w, Route::Sync, sync_status());
            let tail: String = r1
                .chars()
                .skip(usize::from(end))
                .collect::<String>()
                .trim()
                .to_owned();
            assert!(
                ["2 guests · up 2h 14m", "2 guests", ""].contains(&tail.as_str()),
                "{w}: {tail:?}"
            );
            let gap: String = r1.chars().skip(usize::from(end)).take(2).collect();
            assert!(gap.trim().is_empty(), "{w}: {gap:?}");
        }
        let (_, r1, _, _) = bar(140, Route::Sync, sync_status());
        assert!(r1.ends_with("2 guests · up 2h 14m"), "{r1:?}");
    }

    #[test]
    fn the_second_row_drops_parts_from_the_end_then_all_when_the_tabs_leave_no_room() {
        let t = Theme::new(Depth::True);
        let s = status(None, Vec::new(), &["2 guests", "up 2h 14m"]);
        for (from, want) in [(10, "2 guests · up 2h 14m"), (20, "2 guests"), (30, "")] {
            let mut buf = Buffer::empty(Rect::new(0, 0, 40, 1));
            draw_status_sub(&mut buf, Rect::new(0, 0, 40, 1), from, &s, &t);
            assert_eq!(text(&buf, 0).trim(), want, "from {from}");
        }
    }

    #[test]
    fn a_keyed_second_row_dims_the_key_and_reads_the_value_in_the_text_colour() {
        let t = Theme::new(Depth::True);
        let mut s = status(None, Vec::new(), &["zak@example.com", "pro plan"]);
        s.sub_key = Some("account");
        let mut buf = Buffer::empty(Rect::new(0, 0, 60, 1));
        draw_status_sub(&mut buf, Rect::new(0, 0, 60, 1), 10, &s, &t);
        let line = text(&buf, 0);
        assert!(
            line.ends_with("account zak@example.com · pro plan"),
            "{line:?}"
        );
        let k = line.find("account").unwrap() as u16;
        assert_eq!(buf[(k, 0)].fg, t.dim.fg.unwrap(), "the key is muted");
        assert_eq!(
            buf[(k + 8, 0)].fg,
            t.text.fg.unwrap_or(ratatui::style::Color::Reset),
            "the value is not"
        );
        assert_ne!(buf[(k, 0)].fg, buf[(k + 8, 0)].fg, "key and value differ");
        let mut tight = Buffer::empty(Rect::new(0, 0, 60, 1));
        draw_status_sub(&mut tight, Rect::new(0, 0, 60, 1), 30, &s, &t);
        let line = text(&tight, 0);
        assert!(
            line.ends_with("account zak@example.com") && !line.contains("pro plan"),
            "parts drop from the end with the key kept: {line:?}"
        );
    }

    #[test]
    fn keyed_status_parts_draw_a_dim_key_before_a_toned_value() {
        let t = Theme::new(Depth::True);
        let s = status(
            None,
            vec![
                Seg::kv("machines", Tone::Ok, "1 of 2 online"),
                Seg::kv("syncing", Tone::Text, "nothing"),
            ],
            &[],
        );
        let (r0, _, _, hits) = bar(120, Route::Overview, s);
        assert!(
            r0.ends_with("machines 1 of 2 online   syncing nothing"),
            "{r0:?}"
        );
        assert_clear_of_crumbs(&r0, "machines", &hits);
        let mut buf = Buffer::empty(Rect::new(0, 0, 120, 1));
        let d = HeaderData {
            crumbs: vec!["Home".into()],
            git: None,
            badge: None,
            rates: None,
            status: status(
                None,
                vec![Seg::kv("machines", Tone::Ok, "1 of 2 online")],
                &[],
            ),
        };
        draw_header(&mut buf, Rect::new(0, 0, 120, 1), None, &d, &t);
        let line = text(&buf, 0);
        let k = line[..line.find("machines").unwrap()].chars().count() as u16;
        assert_eq!(buf[(k, 0)].fg, t.dim.fg.unwrap(), "the key is muted");
        assert_eq!(
            buf[(k + 9, 0)].fg,
            t.ok.fg.unwrap(),
            "the value takes its tone"
        );
    }

    #[test]
    fn the_footer_names_the_breakpoint_at_the_right_when_there_is_room_and_not_over_a_toast() {
        let t = Theme::new(Depth::Mono);
        let keys = [("enter", "open"), ("?", "help")];
        for (w, h, name) in [
            (90u16, 24u16, "compact"),
            (135, 30, "two-column"),
            (180, 50, "full"),
        ] {
            let mut buf = Buffer::empty(Rect::new(0, 0, w, h));
            let row = Rect::new(0, h - 1, w, 1);
            draw_footer(
                &mut buf,
                row,
                &keys,
                true,
                &Toasts::default(),
                Instant::now(),
                &t,
            );
            let line = text(&buf, h - 1);
            assert!(line.ends_with(name), "{w}x{h}: {line:?}");
            assert!(line.starts_with(" enter open"), "{line:?}");
        }
        let mut buf = Buffer::empty(Rect::new(0, 0, 30, 24));
        let row = Rect::new(0, 23, 30, 1);
        draw_footer(
            &mut buf,
            row,
            &keys,
            true,
            &Toasts::default(),
            Instant::now(),
            &t,
        );
        assert!(
            !text(&buf, 23).contains("compact"),
            "no name when it would crowd the keys: {:?}",
            text(&buf, 23)
        );
        let mut buf = Buffer::empty(Rect::new(0, 0, 90, 24));
        let mut ts = Toasts::default();
        let now = Instant::now();
        ts.push(Toast::Ok("pushed".into()), now);
        draw_footer(&mut buf, Rect::new(0, 23, 90, 1), &keys, true, &ts, now, &t);
        assert!(text(&buf, 23).ends_with("✓ pushed"), "{:?}", text(&buf, 23));
    }

    #[test]
    fn confirm_needs_y_and_ignores_repeats_enter_and_other_keys() {
        let mut m = Modals::default();
        m.push(Modal::Confirm {
            title: "Revoke".into(),
            body: "revoke vm-1?".into(),
            yes: Box::new(Effect::Quit),
        });
        assert!(m.open());
        assert!(matches!(m.key(press(KeyCode::Enter)), ModalOut::Idle));
        let rep = KeyEvent {
            kind: KeyEventKind::Repeat,
            ..press(KeyCode::Char('y'))
        };
        assert!(matches!(m.key(rep), ModalOut::Idle));
        assert!(m.open());
        assert!(matches!(
            m.key(press(KeyCode::Char('y'))),
            ModalOut::Run(Effect::Quit)
        ));
        assert!(!m.open());
        m.push(Modal::Confirm {
            title: "x".into(),
            body: "y".into(),
            yes: Box::new(Effect::Quit),
        });
        assert!(matches!(m.key(press(KeyCode::Esc)), ModalOut::Closed));
    }

    #[test]
    fn a_text_modal_edits_submits_and_places_the_cursor() {
        let mut m = Modals::default();
        m.push(Modal::Text {
            title: "New branch".into(),
            label: "name".into(),
            initial: "fe".into(),
            submit: Box::new(Effect::Clipboard),
        });
        assert!(m.captures_text());
        m.key(press(KeyCode::Char('a')));
        m.paste("t");
        let t = Theme::new(Depth::True);
        let mut term = Terminal::new(TestBackend::new(60, 14)).unwrap();
        let mut cur = None;
        term.draw(|f| cur = m.draw(f, f.area(), &t)).unwrap();
        let (x, y) = cur.expect("a cursor in a text card");
        let b = term.backend().buffer();
        assert_eq!(
            b[(x - 1, y)].symbol(),
            "t",
            "the cursor sits right after the typed text"
        );
        match m.key(press(KeyCode::Enter)) {
            ModalOut::Run(Effect::Clipboard(s)) => assert_eq!(s, "feat"),
            _ => panic!("enter should submit"),
        }
    }

    #[test]
    fn cards_wrap_their_text_inside_the_card_and_any_key_closes_a_card() {
        let mut m = Modals::default();
        m.push(Modal::Card {
            title: "Hook output".into(),
            lines: vec!["one two three four five six seven eight nine ten eleven twelve".into()],
        });
        let t = Theme::new(Depth::Mono);
        let mut term = Terminal::new(TestBackend::new(40, 12)).unwrap();
        term.draw(|f| {
            m.draw(f, f.area(), &t);
        })
        .unwrap();
        let b = term.backend().buffer();
        let rows: Vec<String> = (0..12).map(|y| text(b, y)).collect();
        assert!(rows.iter().any(|r| r.contains("Hook output")));
        assert!(rows.iter().all(|r| str_width(r) <= 40));
        assert!(matches!(m.key(press(KeyCode::Char('x'))), ModalOut::Closed));
    }

    #[test]
    fn wrap_never_splits_a_word_and_cuts_overlong_ones_with_an_ellipsis() {
        assert_eq!(wrap("aa bb cc", 5), ["aa bb", "cc"]);
        assert_eq!(wrap("a\n\nb", 5), ["a", "", "b"]);
        let w = wrap("abcdefghij", 4);
        assert_eq!(w, ["abc…"]);
    }

    #[test]
    fn the_floor_notice_names_the_size_it_needs() {
        let t = Theme::new(Depth::Mono);
        let mut buf = Buffer::empty(Rect::new(0, 0, 20, 5));
        draw_floor(&mut buf, Rect::new(0, 0, 20, 5), "Account", &t);
        assert_eq!(text(&buf, 2), "needs 36x8");
        assert_eq!(text(&buf, 3), "is 20x5");
    }

    #[test]
    fn a_long_list_card_scrolls_within_its_rows_and_esc_closes_it() {
        let t = Theme::new(Depth::True);
        let mut m = Modals::default();
        let items: Vec<String> = (0..50).map(|i| format!("refused/{i:02}")).collect();
        m.push(Modal::List {
            title: "50 refused".into(),
            lines: vec!["pushed 10 files, but 50 paths were refused".into()],
            items,
        });
        let mut term = ratatui::Terminal::new(TestBackend::new(80, 20)).unwrap();
        let screen = |term: &mut ratatui::Terminal<TestBackend>, m: &mut Modals| {
            term.draw(|f| {
                m.draw(f, f.area(), &t);
            })
            .unwrap();
            let b = term.backend().buffer().clone();
            (0..b.area.height)
                .map(|y| text(&b, y))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let s = screen(&mut term, &mut m);
        assert!(s.contains("refused/00") && !s.contains("refused/49"), "{s}");
        assert!(s.contains("1-") && s.contains("of 50"), "{s}");
        assert!(
            matches!(m.key(press(KeyCode::Up)), ModalOut::Idle),
            "already at the top"
        );
        assert!(matches!(m.key(press(KeyCode::Down)), ModalOut::Changed));
        assert!(!screen(&mut term, &mut m).contains("refused/00"));
        assert!(matches!(m.key(press(KeyCode::End)), ModalOut::Changed));
        let s = screen(&mut term, &mut m);
        assert!(s.contains("refused/49") && s.contains("of 50"), "{s}");
        assert!(matches!(m.key(press(KeyCode::Esc)), ModalOut::Closed));
        assert!(!m.open());
    }
}
