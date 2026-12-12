// pieces the account-flavoured views share: time and path formatting, usage bars and the device sign-in card
use crate::{
    cloud::{api::MachineInfo, login::DeviceCode},
    proto::hs::Role,
    tui::{
        UiSnapshot,
        anim::{self, SPIN, SPINNER},
        app::{
            chrome::{HeaderStatus, Seg, Tone},
            cloud::{CloudReq, CloudResp},
            msg::{Effect, Modal, Toast},
            session::{self, Link, State},
        },
        theme::Theme,
        view::fmt_bytes,
        widgets::{BIG_ROWS, Fill, bar, big_text, big_width, card, ellipsize, put, str_width},
    },
};
use ratatui::{
    Frame,
    crossterm::event::{KeyCode, KeyEvent, KeyEventKind},
    layout::Rect,
    style::Style,
};
use std::{
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

// "45s", "12m", "2h 14m", "3d 4h": the two largest units
pub fn fmt_up(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m", s / 60),
        3600..=86_399 => format!("{}h {}m", s / 3600, s % 3600 / 60),
        _ => format!("{}d {}h", s / 86_400, s % 86_400 / 3600),
    }
}

// how the session's traffic travels, when that is known: cloud, relay or lan
fn session_mode(s: &UiSnapshot) -> Option<&'static str> {
    match session::link_of(s)? {
        Link::Cloud => Some("cloud"),
        Link::Relay | Link::Direct => Some("relay"),
        Link::Lan => Some("lan"),
    }
}

// the header status of a session in `st`, whose snapshot is `s`; `up` is how long it has run
pub fn status_of(st: &State, s: &UiSnapshot, up: Option<Duration>) -> HeaderStatus {
    let mut top = vec![Seg::dot(st.tone(), st.word())];
    if let Some(mode) = session_mode(s).filter(|_| !matches!(st, State::Degraded { .. })) {
        let what = if s.role == Role::Host {
            "hosting on"
        } else {
            "joined on"
        };
        top.push(Seg::text(Tone::Dim, format!("{what} {mode}")));
    }
    let mut sub = Vec::new();
    if let State::Connected(c) = st
        && c.rtt_us > 0
    {
        sub.push(format!(
            "rtt {}",
            crate::tui::view::fmt_rtt(c.rtt_us.min(u64::from(u32::MAX)) as u32)
        ));
    }
    if s.role == Role::Host {
        let n = s.peers.len();
        sub.push(format!("{n} {}", if n == 1 { "guest" } else { "guests" }));
    }
    if let Some(up) = up {
        sub.push(format!("up {}", fmt_up(up)));
    }
    HeaderStatus {
        left: None,
        top,
        sub,
        sub_key: None,
    }
}

// the header status of a running session, shared by the views that show one; nothing without a session
pub fn session_status(snap: Option<&UiSnapshot>, up: Option<Duration>) -> HeaderStatus {
    let Some(s) = snap else {
        return HeaderStatus::default();
    };
    status_of(&session::derive(s, false), s, up)
}

// the session of this process as one header part, named by its project: "site live", "site reconnecting, retry in 3s"
pub fn session_seg(o: &crate::tui::app::session::Own, now_ms: u64) -> Seg {
    let st = o.state();
    Seg::dot(
        st.tone(),
        format!(
            "{} {}",
            crate::tui::view::clean(&o.label(), 30),
            st.detail(now_ms)
        ),
    )
}

// days since 1970-01-01 for a civil date (Howard Hinnant's algorithm)
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

// "2026-01-02T03:04:05Z", with optional fraction and +hh:mm offset, as unix seconds
pub fn parse_rfc3339(s: &str) -> Option<u64> {
    let s = s.trim();
    let (date, rest) = s.split_once(['T', 't', ' '])?;
    let mut d = date.split('-');
    let (y, m, day) = (
        d.next()?.parse::<i64>().ok()?,
        d.next()?.parse::<i64>().ok()?,
        d.next()?.parse::<i64>().ok()?,
    );
    let (time, off) = match rest.find(['Z', 'z', '+', '-']) {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "Z"),
    };
    let mut t = time.split(':');
    let h = t.next()?.parse::<i64>().ok()?;
    let mi = t.next()?.parse::<i64>().ok()?;
    let sec = t
        .next()
        .map_or(Some(0), |x| x.split('.').next()?.parse::<i64>().ok())?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&day) || h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    let mut unix = days_from_civil(y, m, day) * 86_400 + h * 3600 + mi * 60 + sec;
    if let Some(sign) = off.chars().next().filter(|c| *c == '+' || *c == '-') {
        let body = &off[1..];
        let (oh, om) = body.split_once(':').unwrap_or((body, "0"));
        let secs = oh.parse::<i64>().ok()? * 3600 + om.parse::<i64>().ok()? * 60;
        unix -= if sign == '+' { secs } else { -secs };
    }
    u64::try_from(unix).ok()
}

pub fn rel_time(then: u64, now: u64) -> String {
    let d = now.saturating_sub(then);
    match d {
        0..=44 => "just now".to_owned(),
        45..=3_599 => format!("{} min ago", (d + 30) / 60),
        3_600..=86_399 => format!("{} h ago", d / 3_600),
        _ => format!("{} d ago", d / 86_400),
    }
}

// a machine is online when it was seen in the last two minutes
pub fn online(last_seen: Option<&str>, now: u64) -> bool {
    last_seen
        .and_then(parse_rfc3339)
        .is_some_and(|t| now.saturating_sub(t) <= 120)
}

pub fn seen_text(last_seen: Option<&str>, now: u64) -> String {
    match last_seen.and_then(parse_rfc3339) {
        Some(t) => rel_time(t, now),
        None => "never".to_owned(),
    }
}

// the card asking which folder to host `p` from or mount it at, offered from the folder proj was started in
pub fn ask_folder(
    purpose: crate::tui::app::folder::Purpose,
    p: &crate::tui::app::route::ProjectRef,
) -> Effect {
    let cwd = std::env::current_dir().unwrap_or_default();
    let dirs = crate::config::Dirs::discover().ok();
    let ask = crate::tui::app::folder::FolderAsk::new(purpose, p.clone(), cwd, dirs.as_ref());
    Effect::Modal(Modal::Folder(Box::new(ask)))
}

// the home directory as ~, then cut in the middle so the folder name stays
pub fn short_path(p: &Path, max: usize) -> String {
    let full = p.to_string_lossy().into_owned();
    let home = crate::config::user_home().map(|h| h.to_string_lossy().into_owned());
    let sep = std::path::MAIN_SEPARATOR;
    let text = match home {
        Some(h) if full == h => "~".to_owned(),
        Some(h) if full.starts_with(&format!("{h}{sep}")) => format!("~{}", &full[h.len()..]),
        _ => full,
    };
    crate::tui::widgets::mid_trunc(&crate::tui::view::clean(&text, 400), max)
}

pub fn ratio(used: u64, quota: u64) -> f64 {
    if quota == 0 {
        0.0
    } else {
        (used as f64 / quota as f64).clamp(0.0, 1.0)
    }
}

pub fn usage_text(used: u64, quota: u64) -> String {
    if quota == 0 {
        fmt_bytes(used)
    } else {
        format!("{} / {}", fmt_bytes(used), fmt_bytes(quota))
    }
}

// the confirm a machine revoke goes through; revoking the machine in use asks a second time
pub fn revoke_machine(m: &MachineInfo) -> Effect {
    let (id, name) = (m.id.clone(), crate::tui::view::clean(&m.name, 40));
    let go = Effect::Cloud(CloudReq::RevokeMachine { id });
    let yes = if m.current {
        Effect::Modal(Modal::Confirm {
            title: "This machine".into(),
            body: format!(
                "{name} is the machine you are using. revoking it signs you out here. revoke it anyway?"
            ),
            yes: Box::new(go),
        })
    } else {
        go
    };
    Effect::Modal(Modal::Confirm {
        title: "Revoke machine".into(),
        body: format!("revoke {name}? it will have to sign in again."),
        yes: Box::new(yes),
    })
}

pub fn rename_machine(m: &MachineInfo) -> Effect {
    let id = m.id.clone();
    Effect::Modal(Modal::Text {
        title: "Rename machine".into(),
        label: "name".into(),
        initial: m.name.clone(),
        submit: Box::new(move |name| {
            if name.is_empty() {
                Effect::Toast(Toast::Warn("a machine needs a name".into()))
            } else {
                Effect::Cloud(CloudReq::RenameMachine {
                    id: id.clone(),
                    name,
                })
            }
        }),
    })
}

// "2026-11-16" as "Nov 16"
pub fn short_date(ymd: &str) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let mut it = ymd.split('-');
    let (_, m, d) = (
        it.next(),
        it.next().and_then(|m| m.parse::<usize>().ok()),
        it.next().and_then(|d| d.parse::<u32>().ok()),
    );
    match (m, d) {
        (Some(m @ 1..=12), Some(d)) => format!("{} {d}", MONTHS[m - 1]),
        _ => ymd.to_owned(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoginKey {
    None,
    Open,
    Cancel,
}

#[derive(Default)]
pub struct LoginPane {
    pub code: Option<DeviceCode>,
    pub active: bool,
    pub error: Option<String>,
    started: Option<Instant>,
}

impl LoginPane {
    pub fn start(&mut self, now: Instant) {
        self.active = true;
        self.code = None;
        self.error = None;
        self.started = Some(now);
    }

    pub fn stop(&mut self) {
        self.active = false;
        self.code = None;
    }

    // true when the pane changed
    pub fn apply(&mut self, r: &CloudResp) -> bool {
        match r {
            CloudResp::LoginCode(dc) if self.active => {
                self.code = Some(dc.clone());
                true
            }
            CloudResp::Failed {
                what: "sign in",
                err,
            } => {
                self.active = false;
                self.code = None;
                self.error = Some(err.clone());
                true
            }
            _ => false,
        }
    }

    pub fn key(&self, k: KeyEvent) -> LoginKey {
        if k.kind != KeyEventKind::Press {
            return LoginKey::None;
        }
        match k.code {
            KeyCode::Char('o' | 'O') if self.code.is_some() => LoginKey::Open,
            KeyCode::Esc => LoginKey::Cancel,
            _ => LoginKey::None,
        }
    }

    pub fn deadline(&self, now: Instant, focused: bool) -> Option<Instant> {
        let s = self.started?;
        (focused && self.active).then(|| anim::next_spin(s, now, SPIN))
    }

    pub fn draw(&self, f: &mut Frame, area: Rect, t: &Theme, now: Instant) {
        let w = area.width.saturating_sub(4).clamp(30, 60);
        let big = self.code.as_ref().and_then(|c| {
            let text = c.user_code.to_uppercase();
            big_width(&text).filter(|bw| *bw + 4 <= w).map(|_| text)
        });
        let h = if big.is_some() { 12 } else { 9 };
        let inner = card(f, area, w, h.min(area.height), "Sign in to proj cloud", t);
        let buf = f.buffer_mut();
        let r = inner.right();
        let mut y = inner.y;
        let centre = |buf: &mut ratatui::buffer::Buffer, y: u16, s: &str, st: Style| {
            let s = ellipsize(s, usize::from(inner.width));
            put(
                buf,
                inner.x + inner.width.saturating_sub(str_width(&s) as u16) / 2,
                y,
                &s,
                r,
                st,
            );
        };
        match &self.code {
            None => {
                let spin = SPINNER[anim::spin_index(self.started.unwrap_or(now), now, SPIN)];
                centre(buf, y + 1, &format!("{spin} requesting a code"), t.dim);
            }
            Some(c) => {
                centre(buf, y, "confirm this code in your browser", t.dim);
                y += 2;
                match &big {
                    Some(text) => {
                        let bw = big_width(text).unwrap_or(0);
                        big_text(
                            buf,
                            inner.x + inner.width.saturating_sub(bw) / 2,
                            y,
                            text,
                            t,
                            0.5,
                        );
                        y += BIG_ROWS + 1;
                    }
                    None => {
                        centre(buf, y, &c.user_code, t.bold);
                        y += 2;
                    }
                }
                centre(buf, y, c.open_url(), t.info);
                y += 1;
                let bar_area = Rect::new(inner.x, y + 1, inner.width, 1);
                if let Some(s) = self.started {
                    let p = (now.saturating_duration_since(s).as_secs_f64()
                        / c.expires_in.max(1) as f64)
                        .clamp(0.0, 1.0);
                    bar(
                        buf,
                        bar_area,
                        1.0 - p,
                        t,
                        &Fill::Solid(crate::tui::theme::ACCENT),
                    );
                }
            }
        }
        let keys = if self.code.is_some() {
            "O open the page   esc cancel"
        } else {
            "esc cancel"
        };
        centre(buf, inner.bottom().saturating_sub(1), keys, t.dim);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::{ConnState, Via, theme::Depth};
    use ratatui::{
        Terminal,
        backend::TestBackend,
        crossterm::event::{KeyEventState, KeyModifiers},
    };
    use std::time::Duration;

    fn peer(state: ConnState) -> crate::tui::PeerView {
        crate::tui::PeerView {
            id: 1,
            name: crate::proto::Name::new("vm").unwrap(),
            fpr: [1; 8],
            state,
            rtt_us: 0,
        }
    }

    fn path(via: Option<Via>) -> crate::tui::PeerPath {
        crate::tui::PeerPath {
            id: 1,
            peer: None,
            via,
            rtt_us: 0,
            relay_up: false,
            direct_up: false,
            upgradable: false,
            since_ms: 0,
        }
    }

    #[test]
    fn uptime_shows_the_two_largest_units() {
        for (secs, want) in [
            (5, "5s"),
            (59, "59s"),
            (60, "1m"),
            (3599, "59m"),
            (8040, "2h 14m"),
            (86_400 + 4 * 3600, "1d 4h"),
        ] {
            assert_eq!(fmt_up(Duration::from_secs(secs)), want);
        }
    }

    #[test]
    fn a_host_session_reports_state_mode_guests_and_uptime_from_the_snapshot() {
        assert_eq!(
            session_status(None, Some(Duration::from_secs(5))),
            HeaderStatus::default(),
            "no session, no status"
        );
        let mut s = UiSnapshot::new(Role::Host);
        assert_eq!(
            session_status(Some(&s), None).top,
            [Seg::dot(Tone::Accent, "waiting")]
        );
        s.listen = Some("127.0.0.1:47480".parse().unwrap());
        s.peers = vec![peer(ConnState::Live), peer(ConnState::Live)];
        let st = session_status(Some(&s), Some(Duration::from_secs(8040)));
        assert_eq!(
            st.top,
            [
                Seg::dot(Tone::Ok, "live"),
                Seg::text(Tone::Dim, "hosting on lan")
            ]
        );
        assert_eq!(st.sub, ["2 guests", "up 2h 14m"]);
        s.paths = vec![path(Some(Via::Cloud))];
        assert_eq!(
            session_status(Some(&s), None).top[1],
            Seg::text(Tone::Dim, "hosting on cloud")
        );
        s.paths = vec![path(Some(Via::Direct))];
        assert_eq!(
            session_status(Some(&s), None).top[1],
            Seg::text(Tone::Dim, "hosting on relay")
        );
        s.paths = vec![path(None)];
        assert_eq!(
            session_status(Some(&s), None).top.len(),
            1,
            "no carrier up, so no mode is claimed"
        );
        s.peers = vec![peer(ConnState::Disconnected {
            since_ms: 0,
            reason: None,
        })];
        assert_eq!(
            session_status(Some(&s), None).top[0],
            Seg::dot(Tone::Err, "offline")
        );
        s.peers.clear();
        s.peers.push(peer(ConnState::Handshaking));
        assert_eq!(
            session_status(Some(&s), None).top[0],
            Seg::dot(Tone::Accent, "connecting")
        );
        assert_eq!(session_status(Some(&s), None).sub, ["1 guest"]);
    }

    #[test]
    fn a_guest_session_has_no_guest_count_and_a_lan_mode_only_for_an_address() {
        let mut s = UiSnapshot::new(Role::Guest);
        s.peers = vec![peer(ConnState::Live)];
        s.mounted = true;
        s.host_addr = Some("10.0.0.2:47480".into());
        let st = session_status(Some(&s), Some(Duration::from_secs(90)));
        assert_eq!(
            st.top,
            [
                Seg::dot(Tone::Ok, "live"),
                Seg::text(Tone::Dim, "joined on lan")
            ]
        );
        assert_eq!(st.sub, ["up 1m"]);
        s.host_addr = Some("my-project".into());
        assert_eq!(
            session_status(Some(&s), None).top.len(),
            1,
            "a cloud project name is not a lan address"
        );
    }

    #[test]
    fn rfc3339_parses_zulu_fractions_and_offsets() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339("2000-03-01T00:00:00Z"), Some(951_868_800));
        assert_eq!(
            parse_rfc3339("2000-03-01T00:00:00.123456Z"),
            Some(951_868_800)
        );
        assert_eq!(
            parse_rfc3339("2000-03-01T02:00:00+02:00"),
            Some(951_868_800)
        );
        assert_eq!(
            parse_rfc3339("2000-02-29T22:00:00-02:00"),
            Some(951_868_800)
        );
        assert_eq!(parse_rfc3339("not a time"), None);
        assert_eq!(parse_rfc3339("2000-13-01T00:00:00Z"), None);
        assert_eq!(parse_rfc3339("1969-12-31T23:59:59Z"), None);
    }

    #[test]
    fn relative_times_pick_the_coarsest_honest_unit() {
        assert_eq!(rel_time(100, 110), "just now");
        assert_eq!(rel_time(0, 120), "2 min ago");
        assert_eq!(rel_time(0, 7_300), "2 h ago");
        assert_eq!(rel_time(0, 3 * 86_400 + 5), "3 d ago");
        assert_eq!(
            rel_time(500, 100),
            "just now",
            "a clock behind never goes negative"
        );
    }

    #[test]
    fn online_means_seen_within_two_minutes() {
        let seen = "2000-03-01T00:00:00Z";
        assert!(online(Some(seen), 951_868_800 + 119));
        assert!(!online(Some(seen), 951_868_800 + 121));
        assert!(!online(None, 5));
        assert_eq!(seen_text(None, 5), "never");
        assert_eq!(seen_text(Some(seen), 951_868_800 + 3_700), "1 h ago");
    }

    #[test]
    fn dates_shorten_to_month_and_day_and_odd_input_passes_through() {
        assert_eq!(short_date("2026-11-16"), "Nov 16");
        assert_eq!(short_date("2026-01-05"), "Jan 5");
        assert_eq!(short_date("garbage"), "garbage");
    }

    #[test]
    fn revoking_the_current_machine_asks_twice_and_another_once() {
        let mk = |current| MachineInfo {
            id: "m1".into(),
            name: "mac".into(),
            os: String::new(),
            arch: String::new(),
            created_at: String::new(),
            last_seen_at: None,
            current,
        };
        match revoke_machine(&mk(true)) {
            Effect::Modal(Modal::Confirm { yes, .. }) => {
                assert!(matches!(*yes, Effect::Modal(Modal::Confirm { .. })))
            }
            _ => panic!("a confirm"),
        }
        match revoke_machine(&mk(false)) {
            Effect::Modal(Modal::Confirm { yes, .. }) => assert!(matches!(
                *yes,
                Effect::Cloud(CloudReq::RevokeMachine { .. })
            )),
            _ => panic!("a confirm"),
        }
    }

    #[test]
    fn paths_shorten_home_and_keep_the_tail() {
        let p = Path::new("/definitely/not/home/some/deeply/nested/project");
        let s = short_path(p, 20);
        assert!(s.contains('…') && s.ends_with("project"), "{s}");
        assert_eq!(short_path(Path::new("/tmp"), 20), "/tmp");
    }

    #[test]
    fn usage_ratios_clamp_and_text_handles_an_unknown_quota() {
        assert_eq!(ratio(5, 0), 0.0);
        assert_eq!(ratio(20, 10), 1.0);
        assert_eq!(usage_text(1024, 0), "1.0 KiB");
        assert_eq!(usage_text(1024, 2048), "1.0 KiB / 2.0 KiB");
    }

    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent {
            code: c,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn dc() -> DeviceCode {
        DeviceCode {
            device_code: "d".into(),
            user_code: "abcd-efgh".into(),
            verification_uri: "https://proj.sh/device".into(),
            verification_uri_complete: None,
            expires_in: 900,
            interval: 5,
        }
    }

    #[test]
    fn the_login_pane_shows_the_code_and_offers_open_and_cancel() {
        let t0 = Instant::now();
        let mut p = LoginPane::default();
        assert_eq!(
            p.key(key(KeyCode::Char('o'))),
            LoginKey::None,
            "nothing to open before a code"
        );
        p.start(t0);
        assert!(p.deadline(t0, true).is_some() && p.deadline(t0, false).is_none());
        assert!(p.apply(&CloudResp::LoginCode(dc())));
        assert_eq!(p.key(key(KeyCode::Char('O'))), LoginKey::Open);
        assert_eq!(p.key(key(KeyCode::Esc)), LoginKey::Cancel);
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        term.draw(|f| {
            p.draw(
                f,
                f.area(),
                &Theme::new(Depth::Mono),
                t0 + Duration::from_secs(1),
            )
        })
        .unwrap();
        let b = term.backend().buffer();
        let text: String = (0..24)
            .map(|y| (0..80).map(|x| b[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("https://proj.sh/device"), "{text}");
        assert!(text.contains("O open the page"), "{text}");
    }

    #[test]
    fn a_failed_sign_in_stops_the_pane_and_keeps_the_reason() {
        let mut p = LoginPane::default();
        p.start(Instant::now());
        assert!(p.apply(&CloudResp::Failed {
            what: "sign in",
            err: "the login was denied in the browser".into()
        }));
        assert!(!p.active);
        assert_eq!(
            p.error.as_deref(),
            Some("the login was denied in the browser")
        );
        assert!(!p.apply(&CloudResp::Failed {
            what: "refresh",
            err: "x".into()
        }));
    }
}
