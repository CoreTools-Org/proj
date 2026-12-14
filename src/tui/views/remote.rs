// what the machines and jobs pages share: the fleet of the session, one line of typed text, and the words of a job row
use crate::{output::remote::JobRow, remote::fleet::Fleet, tui::app::msg::Ui};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

// the longest line a page takes: a stdin line for a job, a pattern for a machine
pub const LINE_MAX: usize = 2048;

// the fleet of this process's session, once its peer node publishes
pub fn fleet<'a>(ui: &Ui<'a>) -> Option<&'a Fleet> {
    ui.snap.map(|s| &s.fleet).filter(|f| f.live)
}

// the machine a fingerprint belongs to, else the fingerprint
pub fn who(f: &Fleet, fpr: &str) -> String {
    f.machines
        .iter()
        .find(|m| m.fpr == fpr)
        .map_or_else(|| fpr.to_owned(), |m| m.name.clone())
}

// where the page that has nothing to show says why
pub fn no_fleet(ui: &Ui) -> &'static str {
    match ui.snap {
        None => "no session on this machine",
        Some(_) => "the session runs no peer node yet",
    }
}

pub fn no_fleet_hint(ui: &Ui) -> &'static str {
    match ui.snap {
        None => "host or join a project in Sync; its machines and jobs show here",
        Some(_) => "machines and jobs show here once the node is up",
    }
}

// one line of typed text
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Line {
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Typed {
    // nothing for the caller to do; the bool says whether the line changed
    Edited(bool),
    Submit(String),
    Cancel,
}

impl Line {
    pub fn key(&mut self, k: KeyEvent) -> Typed {
        if k.kind == KeyEventKind::Release {
            return Typed::Edited(false);
        }
        if k.modifiers.contains(KeyModifiers::CONTROL) {
            return match k.code {
                KeyCode::Char('u') => {
                    let had = !self.text.is_empty();
                    self.text.clear();
                    Typed::Edited(had)
                }
                KeyCode::Char('c') => Typed::Cancel,
                _ => Typed::Edited(false),
            };
        }
        if k.modifiers.contains(KeyModifiers::ALT) {
            return Typed::Edited(false);
        }
        match k.code {
            KeyCode::Esc => Typed::Cancel,
            KeyCode::Enter if k.kind == KeyEventKind::Press => {
                Typed::Submit(std::mem::take(&mut self.text))
            }
            KeyCode::Backspace => Typed::Edited(self.text.pop().is_some()),
            KeyCode::Char(c) => Typed::Edited(self.push(c)),
            _ => Typed::Edited(false),
        }
    }

    pub fn paste(&mut self, s: &str) -> bool {
        let before = self.text.len();
        for c in s.chars() {
            if self.text.chars().count() >= LINE_MAX {
                break;
            }
            self.push(c);
        }
        self.text.len() != before
    }

    // a printable character; hidden and control characters never enter the line
    fn push(&mut self, c: char) -> bool {
        if c.is_control()
            || crate::tui::view::is_hidden_char(c)
            || self.text.chars().count() >= LINE_MAX
        {
            return false;
        }
        self.text.push(c);
        true
    }
}

// "12s", "3m", "2h", "4d"
pub fn age(since_ms: u64, now_ms: u64) -> String {
    let s = now_ms.saturating_sub(since_ms) / 1000;
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m", s / 60),
        3600..=86_399 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86_400),
    }
}

// the first characters of a job id, as `proj jobs` lists it
pub fn short_id(job: &str) -> &str {
    job.get(..8).unwrap_or(job)
}

// the command as it was typed: an argv listed by the job table as a json array reads as words
pub fn command_text(r: &JobRow) -> String {
    let words = r
        .cmd
        .strip_prefix('[')
        .filter(|_| r.cmd.ends_with(']'))
        .and_then(|_| serde_json::from_str::<Vec<String>>(&r.cmd).ok());
    match words {
        Some(w) => w
            .iter()
            .map(|a| {
                if a.is_empty() || a.contains(char::is_whitespace) {
                    format!("'{a}'")
                } else {
                    a.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(" "),
        None => r.cmd.clone(),
    }
}

// pending, running, or how it ended when that was not on its own
pub fn state_word(r: &JobRow) -> String {
    match (r.state.as_str(), r.reason.as_deref()) {
        ("exited", Some(why)) if why != "normal" => why.to_owned(),
        (s, _) => s.to_owned(),
    }
}

// the exit code, the signal that ended it, or a dash while it runs
pub fn exit_word(r: &JobRow) -> String {
    match (r.code, r.signal) {
        (Some(c), _) => c.to_string(),
        (None, Some(s)) => format!("sig {s}"),
        (None, None) => "-".to_owned(),
    }
}

pub fn live(r: &JobRow) -> bool {
    r.state != "exited"
}

#[cfg(test)]
pub mod fixture {
    use crate::{
        config::Dirs,
        output::remote::JobRow,
        remote::fleet::{Fleet, MachineRow},
        settings::{Motion, Theme as ThemePref, UiPrefs},
        tui::{
            UiSnapshot,
            app::{
                msg::{Fx, Msg, Ui},
                route::Scope,
                settings::Settings,
            },
            theme::{Depth, Theme},
            views::View,
        },
    };
    use ratatui::{
        Terminal,
        backend::TestBackend,
        crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers},
        layout::Rect,
    };
    use std::{path::PathBuf, time::Instant};

    // what a view reads besides its own state
    pub struct Env {
        pub settings: Settings,
        pub scope: Scope,
        pub runs: crate::run::RunManager,
        pub epoch: Instant,
    }

    pub fn env() -> Env {
        let (ev, _r) = crossbeam_channel::bounded(1);
        let (wk, _w) = crossbeam_channel::bounded(1);
        Env {
            settings: Settings::resolve(
                UiPrefs {
                    motion: Motion::Off,
                    theme: ThemePref::Dark,
                },
                Depth::True,
                None,
                true,
            ),
            scope: Scope::default(),
            runs: crate::run::RunManager::new(
                Dirs::under(&std::env::temp_dir().join("proj-fleet-view-test")),
                ev,
                wk,
            ),
            epoch: Instant::now(),
        }
    }

    pub fn ui<'a>(e: &'a Env, snap: Option<&'a UiSnapshot>, area: Rect) -> Ui<'a> {
        ui_at(e, snap, area, e.epoch)
    }

    pub fn ui_at<'a>(e: &'a Env, snap: Option<&'a UiSnapshot>, area: Rect, now: Instant) -> Ui<'a> {
        Ui {
            theme: Theme::new(Depth::True),
            now,
            wall_ms: 2_000_000_000_000,
            focused: true,
            epoch: e.epoch,
            motion: Motion::Off,
            settings: &e.settings,
            snap,
            sess: &crate::tui::app::session::NONE,
            scope: &e.scope,
            runs: &e.runs,
            area,
        }
    }

    pub fn press(code: KeyCode) -> Msg {
        key_of(code, KeyEventKind::Press)
    }

    pub fn key_of(code: KeyCode, kind: KeyEventKind) -> Msg {
        Msg::Key(KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind,
            state: KeyEventState::NONE,
        })
    }

    pub fn ch(c: char) -> Msg {
        press(KeyCode::Char(c))
    }

    // a session snapshot whose peer node published `fleet`
    pub fn snapshot(mut fleet: Fleet) -> UiSnapshot {
        fleet.live = true;
        let mut s = UiSnapshot::new(crate::proto::hs::Role::Host);
        s.fleet = fleet;
        s
    }

    pub fn machine(n: u8, name: &str, this: bool, online: bool) -> MachineRow {
        MachineRow {
            key: [n; 32],
            machine_id: format!("m{n}"),
            name: name.to_owned(),
            fpr: format!("{n:02x}{n:02x}{n:02x}{n:02x}{n:02x}{n:02x}{n:02x}{n:02x}"),
            this,
            online,
            stale: false,
            role: "editor".into(),
            os: if online {
                "macos".into()
            } else {
                String::new()
            },
            arch: if online {
                "aarch64".into()
            } else {
                String::new()
            },
            cpus: online.then_some(8),
            cpu_free_milli: online.then_some(620),
            mem_total: online.then_some(16 << 30),
            mem_avail: online.then_some(5 << 30),
            jobs_running: online.then_some(1),
            jobs_max: online.then_some(8),
            exec_mode: online.then(|| "ask".to_owned()),
            exec_you: online && !this,
            pty: online,
            ephemeral: false,
            sandbox: false,
            via: "lan".into(),
        }
    }

    pub fn job(
        machine: &str,
        name: &str,
        id: &str,
        cmd: &str,
        state: &str,
        created_ms: u64,
    ) -> JobRow {
        let exited = state == "exited";
        JobRow {
            machine: machine.to_owned(),
            name: name.to_owned(),
            job: id.to_owned(),
            cmd: cmd.to_owned(),
            label: None,
            caller: "0707070707070707".into(),
            state: state.to_owned(),
            code: exited.then_some(0),
            signal: None,
            reason: exited.then(|| "normal".to_owned()),
            elapsed_ms: exited.then_some(1200),
            created_ms,
            pty: false,
            first: 0,
            end: 0,
        }
    }

    // the rows the view draws into a terminal of `w` by `h`
    pub fn render(v: &mut dyn View, ui: &Ui, w: u16, h: u16) -> Vec<String> {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| {
            v.draw(f, Rect::new(0, 0, w, h), ui);
        })
        .unwrap();
        let b = term.backend().buffer().clone();
        (0..h)
            .map(|y| (0..w).map(|x| b[(x, y)].symbol()).collect::<String>())
            .collect()
    }

    pub fn text(rows: &[String]) -> String {
        rows.join("\n")
    }

    // sends a message and returns the effects it asked for
    pub fn send(v: &mut dyn View, ui: &Ui, m: Msg) -> (bool, Fx) {
        let mut fx = Fx::new(1);
        let changed = v.update(&m, ui, &mut fx);
        (changed, fx)
    }

    // a temporary directory, removed when it goes out of scope, also when a test fails
    pub struct TempDir(pub PathBuf);

    impl TempDir {
        pub fn new(tag: &str) -> Self {
            let mut r = [0u8; 6];
            getrandom::fill(&mut r).unwrap();
            let p = std::env::temp_dir()
                .join(format!("proj-view-{tag}-{}", crate::crypto::trust::hex(&r)));
            crate::sys::private::create_dir(&p).unwrap();
            Self(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::*;
    use super::*;
    use crate::tui::{UiSnapshot, app::msg::Msg};
    use ratatui::layout::Rect;

    fn key(m: Msg) -> KeyEvent {
        match m {
            Msg::Key(k) => k,
            _ => unreachable!(),
        }
    }

    #[test]
    fn a_line_takes_printable_text_edits_it_and_submits_or_cancels() {
        let mut l = Line::default();
        for c in "ls -l".chars() {
            assert_eq!(l.key(key(ch(c))), Typed::Edited(true));
        }
        assert_eq!(l.key(key(press(KeyCode::Backspace))), Typed::Edited(true));
        assert_eq!(l.text, "ls -");
        assert_eq!(
            l.key(key(press(KeyCode::Enter))),
            Typed::Submit("ls -".into())
        );
        assert_eq!(l.text, "", "a submitted line is taken");
        assert_eq!(l.key(key(press(KeyCode::Backspace))), Typed::Edited(false));
        assert_eq!(l.key(key(press(KeyCode::Esc))), Typed::Cancel);
        assert_eq!(
            l.key(key(press(KeyCode::Enter))),
            Typed::Submit(String::new()),
            "an empty line is still a line"
        );
    }

    #[test]
    fn a_line_refuses_control_and_hidden_characters_and_stops_at_its_limit() {
        let mut l = Line::default();
        assert!(
            l.paste("\u{1b}[31m"),
            "the escape is dropped, the rest is text"
        );
        assert_eq!(l.text, "[31m");
        let mut l = Line::default();
        assert!(!l.paste("\u{202e}\u{200b}\n\t"));
        assert_eq!(l.text, "");
        assert!(l.paste(&"x".repeat(LINE_MAX + 50)));
        assert_eq!(l.text.chars().count(), LINE_MAX);
        let mut ctrl = key(ch('u'));
        ctrl.modifiers = KeyModifiers::CONTROL;
        assert_eq!(l.key(ctrl), Typed::Edited(true));
        assert!(l.text.is_empty());
    }

    #[test]
    fn ages_are_short_and_never_negative() {
        assert_eq!(age(10_000, 10_000), "0s");
        assert_eq!(age(10_000, 69_999), "59s");
        assert_eq!(age(0, 60_000), "1m");
        assert_eq!(age(0, 3_600_000 * 5), "5h");
        assert_eq!(age(0, 86_400_000 * 3), "3d");
        assert_eq!(age(500, 100), "0s", "a job from the future is new");
    }

    #[test]
    fn job_words_say_how_it_ended() {
        let mut r = JobRow {
            machine: "m".into(),
            name: "box".into(),
            job: "0123456789abcdef".into(),
            cmd: "sleep 9".into(),
            label: None,
            caller: "ab".into(),
            state: "running".into(),
            code: None,
            signal: None,
            reason: None,
            elapsed_ms: None,
            created_ms: 0,
            pty: false,
            first: 0,
            end: 0,
        };
        assert_eq!(
            (short_id(&r.job), state_word(&r), exit_word(&r), live(&r)),
            ("01234567", "running".into(), "-".into(), true)
        );
        r.state = "exited".into();
        r.code = Some(3);
        r.reason = Some("normal".into());
        assert_eq!(
            (state_word(&r), exit_word(&r), live(&r)),
            ("exited".into(), "3".into(), false)
        );
        r.code = None;
        r.signal = Some(15);
        r.reason = Some("killed".into());
        assert_eq!(
            (state_word(&r), exit_word(&r)),
            ("killed".into(), "sig 15".into())
        );
        assert_eq!(short_id("abc"), "abc");
    }

    #[test]
    fn an_argv_reads_as_words_and_a_shell_string_as_it_was() {
        let mut r = crate::tui::views::remote::fixture::job(
            "m",
            "box",
            "00ff00ff00ff00ff",
            "",
            "running",
            0,
        );
        r.cmd = r#"["/usr/bin/git","commit","-m","a message"]"#.into();
        assert_eq!(command_text(&r), "/usr/bin/git commit -m 'a message'");
        r.cmd = "[ -f Cargo.toml ] && cargo build".into();
        assert_eq!(command_text(&r), "[ -f Cargo.toml ] && cargo build");
        r.cmd = "make -j8".into();
        assert_eq!(command_text(&r), "make -j8");
        r.cmd = r#"["",""]"#.into();
        assert_eq!(command_text(&r), "'' ''");
    }

    #[test]
    fn the_fleet_is_there_only_once_the_node_publishes_it() {
        let e = env();
        let area = Rect::new(0, 0, 80, 24);
        assert!(fleet(&ui(&e, None, area)).is_none());
        assert_eq!(no_fleet(&ui(&e, None, area)), "no session on this machine");
        let mut s = UiSnapshot::new(crate::proto::hs::Role::Host);
        assert!(fleet(&ui(&e, Some(&s), area)).is_none());
        assert_eq!(
            no_fleet(&ui(&e, Some(&s), area)),
            "the session runs no peer node yet"
        );
        s.fleet.live = true;
        assert!(fleet(&ui(&e, Some(&s), area)).is_some());
    }
}
