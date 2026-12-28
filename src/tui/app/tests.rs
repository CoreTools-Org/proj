use super::*;
use crate::{
    proto::{Name, RelPath, hs::Role},
    settings::{Motion as Level, Theme as ThemePref, UiPrefs},
    tui::{
        ConnState, PairPrompt, PeerView,
        feed::{By, What},
        theme::Depth,
        view::{self, is_hidden_char},
    },
};
use ratatui::{Terminal, backend::TestBackend, crossterm::event::MouseEvent};

fn tmp(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("proj-app-test-{}-{tag}", std::process::id()));
    let _ = std::fs::create_dir_all(&p);
    p
}

fn settings(level: Level, theme: ThemePref, depth: Depth) -> Settings {
    Settings::resolve(
        UiPrefs {
            motion: level,
            theme,
        },
        depth,
        None,
        true,
    )
}

struct Opts {
    level: Level,
    theme: ThemePref,
    depth: Depth,
    session: bool,
    splash: bool,
    root: Option<PathBuf>,
    start: Route,
    maintenance: bool,
}

impl Default for Opts {
    fn default() -> Self {
        Self {
            level: Level::Off,
            theme: ThemePref::Dark,
            depth: Depth::True,
            session: false,
            splash: false,
            root: None,
            start: Route::Overview,
            maintenance: false,
        }
    }
}

fn make(o: Opts, t0: Instant) -> App {
    let (ev, _r) = bounded(8);
    let (wk, _w) = bounded(1);
    let runs = RunManager::new(Dirs::under(&tmp("runs")), ev, wk);
    let cfg = AppCfg {
        settings: settings(o.level, o.theme, o.depth),
        root: o.root,
        start: o.start,
        session: o.session,
        splash: o.splash,
        update_hint: None,
        maintenance: o.maintenance,
    };
    App::new(cfg, runs, t0)
}

fn term(w: u16, h: u16) -> Terminal<TestBackend> {
    Terminal::new(TestBackend::new(w, h)).unwrap()
}

fn paint(app: &mut App, t: &mut Terminal<TestBackend>, now: Instant) {
    t.draw(|f| app.draw(f, now, None)).unwrap();
}

fn rows(t: &Terminal<TestBackend>) -> Vec<String> {
    let b = t.backend().buffer();
    (0..b.area.height)
        .map(|y| {
            (0..b.area.width)
                .map(|x| b[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect()
}

fn key(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
}

fn ctrl(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
}

fn code(c: KeyCode) -> KeyEvent {
    KeyEvent::new(c, KeyModifiers::NONE)
}

fn drain(app: &mut App) -> Vec<Cmd> {
    app.take_cmds()
}

// frames at each deadline up to `until`, the clock moving with them; returns how many were drawn
fn settle(app: &mut App, t: &mut Terminal<TestBackend>, from: Instant, until: Instant) -> u64 {
    let before = app.redraws();
    let mut now = from;
    let mut guard = 0;
    while let Some(d) = app.deadline(now).filter(|d| *d <= until) {
        now = d.max(now);
        paint(app, t, now);
        guard += 1;
        assert!(guard < 5_000, "the app never settles");
    }
    app.redraws() - before
}

fn host_snap(pairing: bool) -> UiSnapshot {
    let (bus, _rx) = UiBus::new(Role::Host);
    bus.update(|s| {
        s.project = Name::new("site").ok();
        s.root = Some("/src/site".into());
        s.peers.push(PeerView {
            id: 1,
            name: Name::new("vm-1").unwrap(),
            fpr: [1; 8],
            state: ConnState::Live,
            rtt_us: 900,
        });
        s.stats.files = 12;
        if pairing {
            s.pairing = Some(PairPrompt {
                peer: 7,
                name: Name::new("g").unwrap(),
                sas: Some(*b"ABCDEFGH"),
                expires_ms: crate::tui::now_ms() + 100_000,
                relay: None,
            });
        }
    });
    bus.read()
}

// the session of this process, as `proj host` hands it to the console
fn seed(app: &mut App, s: UiSnapshot, now: Instant) {
    let owner = session::Owner::of(app.router.scope.project.as_ref());
    app.sess.started(s.clone(), owner, now);
    app.snapshot(s, now);
}

fn visible(buf: &Buffer) -> bool {
    buf.content
        .iter()
        .all(|c| !c.symbol().chars().any(is_hidden_char))
}

#[test]
fn every_view_lays_out_at_every_size_and_tone_without_escapes() {
    let t0 = Instant::now();
    let tones = [
        (Depth::True, ThemePref::Dark),
        (Depth::True, ThemePref::Light),
        (Depth::Mono, ThemePref::Dark),
        (Depth::Ansi16, ThemePref::Dark),
    ];
    for (depth, theme) in tones {
        for (w, h) in [
            (80, 24),
            (100, 30),
            (120, 40),
            (160, 50),
            (30, 8),
            (36, 8),
            (60, 12),
        ] {
            for route in Route::ALL {
                let mut app = make(
                    Opts {
                        depth,
                        theme,
                        root: Some(tmp("layout")),
                        ..Opts::default()
                    },
                    t0,
                );
                app.begin(t0);
                app.go(route, None, t0);
                let mut t = term(w, h);
                paint(&mut app, &mut t, t0);
                assert!(
                    visible(t.backend().buffer()),
                    "{route:?} {w}x{h} {depth:?} {theme:?}"
                );
                if w < chrome::MIN_W || h < chrome::MIN_H {
                    assert!(
                        rows(&t).iter().any(|r| r.contains("needs 36x8")),
                        "{route:?} {w}x{h}: {:?}",
                        rows(&t)
                    );
                }
            }
        }
    }
}

#[test]
fn the_chrome_at_80x24_is_header_tabs_rule_content_and_footer() {
    let t0 = Instant::now();
    let mut app = make(Opts::default(), t0);
    app.begin(t0);
    let mut t = term(80, 24);
    paint(&mut app, &mut t, t0);
    let r = rows(&t);
    assert!(
        r[0].starts_with(" ██─┐  proj") && r[0].contains("Home"),
        "the diagonal mark leads the two-row bar: {:?}",
        r[0]
    );
    assert!(
        r[1].starts_with("  └─┘"),
        "the outlined square sits on the tab row: {:?}",
        r[1]
    );
    assert!(
        r[1].contains("1 Home") && r[1].contains("2 Sync") && r[1].contains("8 Help"),
        "{:?}",
        r[1]
    );
    assert!(r[2].contains('━') && r[2].contains('─'), "{:?}", r[2]);
    assert!(
        r[23]
            .trim_end_matches("compact")
            .trim_end()
            .ends_with("? help"),
        "{:?}",
        r[23]
    );
    assert!(
        r[23].ends_with("compact"),
        "the footer names the layout at the right: {:?}",
        r[23]
    );
    assert!(
        r[3..23].iter().any(|l| !l.is_empty()),
        "the content area has the loading card"
    );
}

#[test]
fn the_footer_names_the_layout_the_terminal_size_picks() {
    let t0 = Instant::now();
    for (w, h, name) in [
        (100, 30, "compact"),
        (135, 40, "two-column"),
        (180, 50, "full"),
        (180, 30, "two-column"),
    ] {
        let mut app = make(Opts::default(), t0);
        app.begin(t0);
        let mut t = term(w, h);
        paint(&mut app, &mut t, t0);
        let foot = rows(&t)[usize::from(h) - 1].clone();
        assert!(foot.ends_with(name), "{w}x{h}: {foot:?}");
    }
}

#[test]
fn a_wide_terminal_gives_chrome_and_content_the_whole_width() {
    let t0 = Instant::now();
    let mut app = make(Opts::default(), t0);
    app.begin(t0);
    let mut t = term(200, 50);
    paint(&mut app, &mut t, t0);
    let r = rows(&t);
    assert!(
        !r[1].starts_with(&" ".repeat(4)),
        "the tab row starts at the left edge: {:?}",
        r[1]
    );
    assert!(!r[49].starts_with(&" ".repeat(4)));
    assert_eq!(app.content, Rect::new(0, 3, 200, 46));
}

#[test]
fn light_dark_and_mono_differ_only_in_style() {
    let t0 = Instant::now();
    let texts: Vec<Vec<String>> = [
        (Depth::True, ThemePref::Dark),
        (Depth::True, ThemePref::Light),
        (Depth::Mono, ThemePref::Dark),
    ]
    .into_iter()
    .map(|(depth, theme)| {
        let mut app = make(
            Opts {
                depth,
                theme,
                ..Opts::default()
            },
            t0,
        );
        app.begin(t0);
        app.go(Route::Help, None, t0);
        let mut t = term(100, 30);
        paint(&mut app, &mut t, t0);
        rows(&t)
    })
    .collect();
    assert_eq!(texts[0], texts[1]);
    assert_eq!(texts[0], texts[2]);
}

#[test]
fn a_view_switch_slides_for_240ms_on_a_simulated_clock_then_nothing_is_scheduled() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            level: Level::Full,
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    let mut t = term(100, 30);
    paint(&mut app, &mut t, t0);
    app.go(Route::Help, None, t0);
    assert!(app.motion.trans.is_some());
    let mut now = t0;
    let mut frames = 0;
    let mut mids = Vec::new();
    while let Some(d) = app.deadline(now) {
        now = d;
        paint(&mut app, &mut t, now);
        frames += 1;
        if frames == 4 {
            mids = rows(&t);
        }
        assert!(frames < 50);
    }
    let took = now - t0;
    assert!(
        took >= anim::SLIDE && took < anim::SLIDE + anim::FRAME * 3,
        "{took:?}"
    );
    assert!((6..=10).contains(&frames), "{frames}");
    assert_eq!(app.deadline(now), None, "settled");
    assert!(app.motion.trans.is_none());
    let mut still = make(
        Opts {
            level: Level::Off,
            ..Opts::default()
        },
        t0,
    );
    still.begin(t0);
    still.go(Route::Help, None, t0);
    let mut t2 = term(100, 30);
    paint(&mut still, &mut t2, t0);
    assert_eq!(rows(&t), rows(&t2), "the last frame is the plain frame");
    assert_ne!(mids, rows(&t2), "a mid frame shows both views");
    assert_eq!(still.deadline(t0), None);
}

#[test]
fn unfocused_the_app_schedules_nothing_even_mid_transition() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            level: Level::Full,
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    let mut t = term(100, 30);
    paint(&mut app, &mut t, t0);
    app.go(Route::Help, None, t0);
    assert!(app.deadline(t0).is_some());
    app.focus(false, t0);
    assert_eq!(app.deadline(t0), None);
    app.focus(true, t0);
    assert!(
        app.deadline(t0).is_some(),
        "focus brings the animation back"
    );
}

#[test]
fn a_still_console_never_redraws_for_a_simulated_minute() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            level: Level::Full,
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    let mut t = term(100, 30);
    paint(&mut app, &mut t, t0);
    app.go(Route::Help, None, t0);
    let n = settle(&mut app, &mut t, t0, t0 + Duration::from_secs(3));
    assert!(n >= 5, "the switch animates first: {n}");
    assert_eq!(app.deadline(t0 + Duration::from_secs(3)), None);
    let before = app.redraws();
    for s in 4..64 {
        let now = t0 + Duration::from_secs(s);
        assert!(!app.needs_frame(now), "t+{s}s");
    }
    assert_eq!(app.redraws(), before);
}

#[test]
fn motion_off_renders_the_final_frame_at_once() {
    let t0 = Instant::now();
    let mut app = make(Opts::default(), t0);
    app.begin(t0);
    let mut t = term(100, 30);
    paint(&mut app, &mut t, t0);
    app.go(Route::Help, None, t0);
    assert!(app.motion.trans.is_none());
    assert_eq!(app.deadline(t0), None);
    paint(&mut app, &mut t, t0);
    assert!(rows(&t).iter().any(|r| r.contains("Settings")));
}

#[test]
fn keys_go_to_the_modal_first_then_the_view_then_the_global_map() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            root: Some(tmp("keys")),
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    drain(&mut app);
    app.run_effects(
        Route::Overview,
        1,
        vec![Effect::Modal(Modal::Confirm {
            title: "Stop".into(),
            body: "stop it?".into(),
            yes: Box::new(Effect::Exit),
        })],
        t0,
    );
    app.key(key('5'), t0);
    assert_eq!(app.route(), Route::Overview, "a card swallows the digit");
    app.key(key('y'), t0);
    assert!(
        drain(&mut app).iter().any(|c| matches!(c, Cmd::Exit)),
        "y runs the card's effect"
    );
    assert!(!app.modals.open());
    app.key(code(KeyCode::Tab), t0);
    assert_eq!(app.route(), Route::Overview, "the view takes tab");
    app.key(key('2'), t0);
    assert_eq!(
        app.route(),
        Route::Sync,
        "a digit the view ignores switches view"
    );
    app.key(key(']'), t0);
    assert_eq!(app.route(), Route::Git);
    app.key(key('['), t0);
    assert_eq!(app.route(), Route::Sync);
}

#[test]
fn digits_and_shortcuts_are_text_while_an_input_is_active() {
    let t0 = Instant::now();
    let mut app = make(Opts::default(), t0);
    app.begin(t0);
    app.data(Data::Cloud(1, CloudResp::NotSignedIn), t0);
    app.key(key('n'), t0);
    let mut t = term(100, 30);
    paint(&mut app, &mut t, t0);
    app.key(ctrl('u'), t0);
    paint(&mut app, &mut t, t0);
    let before = app.cursor().expect("the folder field has a cursor");
    app.key(key('2'), t0);
    app.key(key('q'), t0);
    assert_eq!(app.route(), Route::Overview);
    assert!(
        !drain(&mut app).iter().any(|c| matches!(c, Cmd::Exit)),
        "q is typed, not quit"
    );
    paint(&mut app, &mut t, t0);
    let after = app.cursor().unwrap();
    assert_eq!(
        after.0,
        before.0 + 2,
        "two characters moved the cursor two cells"
    );
}

#[test]
fn the_real_cursor_sits_right_after_the_typed_text_and_hides_elsewhere() {
    let t0 = Instant::now();
    let mut app = make(Opts::default(), t0);
    app.begin(t0);
    app.data(Data::Cloud(1, CloudResp::NotSignedIn), t0);
    let mut t = term(100, 30);
    paint(&mut app, &mut t, t0);
    assert_eq!(app.cursor(), None, "no input, no cursor");
    app.key(key('n'), t0);
    paint(&mut app, &mut t, t0);
    let (x, y) = app.cursor().unwrap();
    assert!((3..29).contains(&y), "inside the content area");
    let cwd = std::env::current_dir()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let last = cwd.chars().last().unwrap().to_string();
    assert_eq!(
        t.backend().buffer()[(x - 1, y)].symbol(),
        last,
        "the caret follows the last typed character"
    );
    app.key(code(KeyCode::Esc), t0);
    paint(&mut app, &mut t, t0);
    assert_eq!(app.cursor(), None);
    app.go(Route::Help, None, t0);
    paint(&mut app, &mut t, t0);
    assert_eq!(app.cursor(), None);
}

#[test]
fn ctrl_c_and_q_quit_but_a_held_ctrl_c_is_ignored() {
    let t0 = Instant::now();
    let mut app = make(Opts::default(), t0);
    app.begin(t0);
    drain(&mut app);
    let held = KeyEvent {
        kind: KeyEventKind::Repeat,
        ..ctrl('c')
    };
    app.key(held, t0);
    assert!(drain(&mut app).is_empty());
    app.key(ctrl('c'), t0);
    assert!(drain(&mut app).iter().any(|c| matches!(c, Cmd::Exit)));
    app.go(Route::Help, None, t0);
    drain(&mut app);
    app.key(key('q'), t0);
    assert!(drain(&mut app).iter().any(|c| matches!(c, Cmd::Exit)));
}

#[test]
fn quitting_a_session_stops_it_first_and_a_second_press_forces() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            session: true,
            start: Route::Sync,
            root: Some(tmp("quit")),
            ..Opts::default()
        },
        t0,
    );
    seed(&mut app, host_snap(false), t0);
    app.begin(t0);
    drain(&mut app);
    app.key(key('q'), t0);
    assert!(
        drain(&mut app)
            .iter()
            .any(|c| matches!(c, Cmd::Ui(UiCmd::Quit)))
    );
    assert!(app.views.sync.quitting());
    app.key(key('q'), t0);
    assert!(drain(&mut app).iter().any(|c| matches!(c, Cmd::Force)));
}

#[test]
fn quitting_a_joined_session_with_local_outputs_asks_first() {
    let t0 = Instant::now();
    let store = tmp("outputs");
    std::fs::create_dir_all(store.join("target")).unwrap();
    for i in 0..1_001 {
        std::fs::write(store.join(format!("target/{i}")), b"x").unwrap();
    }
    let mut app = make(
        Opts {
            session: true,
            start: Route::Sync,
            root: Some(tmp("asks")),
            ..Opts::default()
        },
        t0,
    );
    let mut snap = host_snap(false);
    snap.role = Role::Guest;
    snap.local_store = Some(store);
    seed(&mut app, snap, t0);
    app.begin(t0);
    drain(&mut app);
    app.key(key('q'), t0);
    assert!(app.modals.open(), "a card asks");
    assert!(drain(&mut app).is_empty());
    app.key(key('y'), t0);
    assert!(
        drain(&mut app)
            .iter()
            .any(|c| matches!(c, Cmd::Ui(UiCmd::Quit)))
    );
}

#[test]
fn a_console_with_its_own_session_asks_before_quitting() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            root: Some(tmp("ask")),
            start: Route::Sync,
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    app.session_started(host_snap(false), t0);
    drain(&mut app);
    app.key(key('q'), t0);
    assert!(app.modals.open(), "a card asks");
    assert!(drain(&mut app).is_empty());
    app.key(key('y'), t0);
    let cmds = drain(&mut app);
    assert!(
        cmds.iter().any(|c| matches!(c, Cmd::Ui(UiCmd::Quit))),
        "y stops the session"
    );
    assert!(
        app.closing.is_some(),
        "the console is closing, waiting on the session"
    );
    assert!(
        !cmds.iter().any(|c| matches!(c, Cmd::Exit)),
        "it does not leave before the session ended"
    );
    app.session_ended(Ok(()), t0);
    assert!(
        drain(&mut app).iter().any(|c| matches!(c, Cmd::Exit)),
        "the console leaves once it ended"
    );
}

fn has_exit(cmds: &[Cmd]) -> bool {
    cmds.iter().any(|c| matches!(c, Cmd::Exit))
}

fn has_force(cmds: &[Cmd]) -> bool {
    cmds.iter().any(|c| matches!(c, Cmd::Force))
}

fn has_maintain(cmds: &[Cmd]) -> bool {
    cmds.iter().any(|c| matches!(c, Cmd::Maintain))
}

fn report(app: &mut App, step: Step, freed: u64, count: usize, now: Instant) {
    app.data(Data::Closing(Report { step, freed, count }), now);
}

fn screen_text(app: &mut App, w: u16, h: u16, now: Instant) -> String {
    let mut t = term(w, h);
    paint(app, &mut t, now);
    rows(&t).join("\n")
}

// a console that quit while a task that ignores interrupts runs; the task ends when `flag` exists
fn closing_on_a_task(tag: &str, level: Level, t0: Instant) -> (App, PathBuf) {
    let dir = tmp(tag);
    let flag = dir.join("release");
    let ready = dir.join("ready");
    for f in [&flag, &ready] {
        let _ = std::fs::remove_file(f);
    }
    let mut app = make(
        Opts {
            level,
            root: Some(dir.clone()),
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    let script = format!(
        "trap '' INT TERM; : > ready; while [ ! -e '{}' ]; do sleep 0.05; done",
        flag.display()
    );
    app.runs
        .handle(RunReq::Start {
            task: "t".into(),
            argv: vec!["sh".into(), "-c".into(), script],
            cwd: dir,
            env_cache: false,
        })
        .unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    while !ready.exists() {
        assert!(Instant::now() < until, "the task never began");
        std::thread::sleep(Duration::from_millis(5));
    }
    drain(&mut app);
    app.key(ctrl('c'), t0);
    assert!(app.modals.open(), "stopping tasks asks first");
    app.key(key('y'), t0);
    (app, flag)
}

fn release(app: &App, flag: &Path) {
    std::fs::write(flag, b"go").unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    while app.runs.active() > 0 {
        assert!(Instant::now() < until, "the task never ended");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn console_closing_with_maintenance(level: Level, t0: Instant) -> App {
    let mut app = make(
        Opts {
            level,
            root: Some(tmp("closing-maintenance")),
            maintenance: true,
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    drain(&mut app);
    app.key(ctrl('c'), t0);
    assert!(
        has_maintain(&drain(&mut app)),
        "with nothing else to stop the background steps start at once"
    );
    app
}

#[test]
fn with_nothing_to_clean_quitting_issues_exit_at_once_and_never_closes() {
    let t0 = Instant::now();
    let mut app = make(Opts::default(), t0);
    app.begin(t0);
    drain(&mut app);
    app.key(ctrl('c'), t0);
    assert!(has_exit(&drain(&mut app)));
    assert!(app.closing.is_none(), "no pointless screen");
}

#[test]
fn quitting_with_a_running_task_closes_through_a_stop_step_and_leaves_after_it() {
    let t0 = Instant::now();
    let (mut app, flag) = closing_on_a_task("closing-task", Level::Off, t0);
    let cmds = drain(&mut app);
    assert!(!has_exit(&cmds), "it waits for the task");
    assert!(app.closing.is_some());
    let s = screen_text(&mut app, 80, 24, t0);
    assert!(
        s.contains("Closing proj") && s.contains("stop tasks"),
        "{s}"
    );
    release(&app, &flag);
    app.data(Data::RunTick, Instant::now());
    assert!(
        has_exit(&drain(&mut app)),
        "the stop step completed, so the console leaves"
    );
    let _ = std::fs::remove_file(&flag);
}

#[test]
fn the_stop_step_reports_how_many_tasks_it_stopped_before_the_farewell_ends() {
    let t0 = Instant::now();
    let (mut app, flag) = closing_on_a_task("closing-count", Level::Full, t0);
    release(&app, &flag);
    let done = Instant::now();
    app.data(Data::RunTick, done);
    assert!(!has_exit(&drain(&mut app)), "full motion holds a farewell");
    let s = screen_text(&mut app, 80, 24, done);
    assert!(s.contains("Closed") && s.contains("1 stopped"), "{s}");
    assert!(s.contains("1 task stopped"), "{s}");
    let end = done.max(t0 + Duration::from_millis(900)) + Duration::from_millis(300);
    app.tick(end - Duration::from_millis(1));
    assert!(
        !has_exit(&drain(&mut app)),
        "the card stays readable before it fades"
    );
    app.tick(end);
    assert!(has_exit(&drain(&mut app)));
    let _ = std::fs::remove_file(&flag);
}

#[test]
fn only_quit_keys_act_while_closing_and_a_held_one_does_not() {
    let t0 = Instant::now();
    let (mut app, flag) = closing_on_a_task("closing-keys", Level::Off, t0);
    drain(&mut app);
    let route = app.route();
    for k in [key('2'), key('r'), code(KeyCode::Enter), code(KeyCode::Esc)] {
        app.key(k, t0);
    }
    app.paste("text".into(), t0);
    app.key(
        KeyEvent {
            kind: KeyEventKind::Repeat,
            ..key('q')
        },
        t0,
    );
    assert!(drain(&mut app).is_empty());
    assert_eq!(app.route(), route);
    release(&app, &flag);
    let _ = std::fs::remove_file(&flag);
}

#[test]
fn a_second_ctrl_c_forces_while_a_session_stops() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            session: true,
            start: Route::Sync,
            root: Some(tmp("closing-force")),
            ..Opts::default()
        },
        t0,
    );
    seed(&mut app, host_snap(false), t0);
    app.begin(t0);
    drain(&mut app);
    app.key(ctrl('c'), t0);
    let first = drain(&mut app);
    assert!(first.iter().any(|c| matches!(c, Cmd::Ui(UiCmd::Quit))));
    assert!(!has_force(&first) && !has_exit(&first));
    app.key(ctrl('c'), t0);
    let second = drain(&mut app);
    assert!(has_force(&second), "the second press stops waiting");
}

#[test]
fn a_second_q_with_only_tasks_left_leaves_without_the_forced_error() {
    let t0 = Instant::now();
    let (mut app, flag) = closing_on_a_task("closing-second-q", Level::Off, t0);
    drain(&mut app);
    app.key(key('q'), t0);
    let cmds = drain(&mut app);
    assert!(has_exit(&cmds) && !has_force(&cmds));
    release(&app, &flag);
    let _ = std::fs::remove_file(&flag);
}

#[test]
fn a_session_is_stopped_before_the_background_steps_start() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            root: Some(tmp("closing-order")),
            start: Route::Sync,
            maintenance: true,
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    app.session_started(host_snap(false), t0);
    drain(&mut app);
    app.key(key('q'), t0);
    app.key(key('y'), t0);
    let cmds = drain(&mut app);
    assert!(cmds.iter().any(|c| matches!(c, Cmd::Ui(UiCmd::Quit))));
    assert!(
        !has_maintain(&cmds) && !has_exit(&cmds),
        "the session goes first"
    );
    let s = screen_text(&mut app, 80, 24, t0);
    assert!(s.contains("stop serving"), "{s}");
    app.session_ended(Ok(()), t0);
    assert!(
        has_maintain(&drain(&mut app)),
        "then the cache and stale files"
    );
    report(&mut app, Step::Cache, 0, 0, t0);
    report(&mut app, Step::Tidy, 0, 0, t0);
    assert!(has_exit(&drain(&mut app)));
}

#[test]
fn a_session_launch_that_ends_closes_the_same_way_and_a_guest_unmounts() {
    let t0 = Instant::now();
    let mut guest = host_snap(false);
    guest.role = Role::Guest;
    let mut app = make(
        Opts {
            session: true,
            start: Route::Sync,
            root: Some(tmp("closing-launch")),
            maintenance: true,
            ..Opts::default()
        },
        t0,
    );
    seed(&mut app, guest, t0);
    app.begin(t0);
    drain(&mut app);
    app.key(key('q'), t0);
    let s = screen_text(&mut app, 80, 24, t0);
    assert!(s.contains("unmount"), "{s}");
    assert!(!has_exit(&drain(&mut app)));
    app.session_closed(true, t0);
    assert!(has_maintain(&drain(&mut app)));
    report(&mut app, Step::Cache, 0, 0, t0);
    report(&mut app, Step::Tidy, 0, 0, t0);
    assert!(has_exit(&drain(&mut app)));
}

#[test]
fn a_session_that_ends_on_its_own_still_runs_the_closing_steps() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            session: true,
            start: Route::Sync,
            root: Some(tmp("closing-own-end")),
            ..Opts::default()
        },
        t0,
    );
    seed(&mut app, host_snap(false), t0);
    app.begin(t0);
    drain(&mut app);
    app.session_closed(false, t0);
    let cmds = drain(&mut app);
    assert!(
        has_exit(&cmds) && !has_force(&cmds),
        "it ended, so nothing is left to wait for"
    );
}

#[test]
fn motion_off_skips_the_farewell_and_full_and_reduced_hold_it() {
    let t0 = Instant::now();
    let mut off = console_closing_with_maintenance(Level::Off, t0);
    report(&mut off, Step::Cache, 182 << 20, 0, t0);
    report(&mut off, Step::Tidy, 0, 2, t0);
    assert!(
        has_exit(&drain(&mut off)),
        "off leaves as the last step ends"
    );

    let mut full = console_closing_with_maintenance(Level::Full, t0);
    report(&mut full, Step::Cache, 182 << 20, 0, t0);
    report(&mut full, Step::Tidy, 0, 2, t0);
    assert!(!has_exit(&drain(&mut full)));
    let s = screen_text(&mut full, 80, 24, t0);
    assert!(s.contains("Closed") && s.contains("182 MiB freed"), "{s}");
    assert!(s.contains("freed 182 MiB · 2 stale files removed"), "{s}");
    full.tick(t0 + Duration::from_millis(1199));
    assert!(!has_exit(&drain(&mut full)));
    full.tick(t0 + Duration::from_millis(1200));
    assert!(has_exit(&drain(&mut full)));

    let mut reduced = console_closing_with_maintenance(Level::Reduced, t0);
    report(&mut reduced, Step::Cache, 1 << 20, 0, t0);
    report(&mut reduced, Step::Tidy, 0, 0, t0);
    reduced.tick(t0 + Duration::from_millis(819));
    assert!(!has_exit(&drain(&mut reduced)));
    reduced.tick(t0 + Duration::from_millis(820));
    assert!(
        has_exit(&drain(&mut reduced)),
        "reduced is shorter than full"
    );
}

#[test]
fn steps_that_find_nothing_never_show_a_screen_and_slow_ones_do() {
    let t0 = Instant::now();
    let mut quick = console_closing_with_maintenance(Level::Full, t0);
    let soon = t0 + Duration::from_millis(10);
    let before = screen_text(&mut quick, 80, 24, soon);
    assert!(!before.contains("Closing proj"), "{before}");
    report(&mut quick, Step::Cache, 0, 0, soon);
    report(&mut quick, Step::Tidy, 0, 0, soon);
    assert!(
        has_exit(&drain(&mut quick)),
        "nothing to do, nothing to show"
    );

    let mut slow = console_closing_with_maintenance(Level::Full, t0);
    let late = t0 + closing::GRACE;
    let s = screen_text(&mut slow, 80, 24, late);
    assert!(
        s.contains("Closing proj") && s.contains("prune build cache"),
        "{s}"
    );
    assert!(
        slow.deadline(late).is_some_and(|d| d <= late + anim::SPIN),
        "the spinner keeps the screen animating"
    );
    assert!(!has_exit(&drain(&mut slow)));
}

#[test]
fn the_phase_cap_exits_anyway_and_names_what_did_not_finish() {
    let t0 = Instant::now();
    let mut off = console_closing_with_maintenance(Level::Off, t0);
    off.tick(t0 + closing::CAP - Duration::from_millis(1));
    assert!(!has_exit(&drain(&mut off)));
    off.tick(t0 + closing::CAP);
    let cmds = drain(&mut off);
    assert!(has_exit(&cmds) && !has_force(&cmds));

    let mut full = console_closing_with_maintenance(Level::Full, t0);
    let at = t0 + closing::CAP;
    full.tick(at);
    assert!(
        !has_exit(&drain(&mut full)),
        "the farewell says what was left"
    );
    let s = screen_text(&mut full, 80, 24, at);
    assert!(s.contains("not finished"), "{s}");
    assert!(
        s.contains("unfinished: prune build cache, clear stale fi…"),
        "{s}"
    );
    assert!(
        s.contains("clear stale files") && s.contains("skipped"),
        "{s}"
    );
    full.tick(at + Duration::from_millis(1199));
    assert!(!has_exit(&drain(&mut full)));
    full.tick(at + Duration::from_millis(1200));
    assert!(has_exit(&drain(&mut full)));

    let mut session = make(
        Opts {
            session: true,
            start: Route::Sync,
            root: Some(tmp("closing-cap-session")),
            ..Opts::default()
        },
        t0,
    );
    seed(&mut session, host_snap(false), t0);
    session.begin(t0);
    session.key(ctrl('c'), t0);
    drain(&mut session);
    session.tick(t0 + closing::CAP);
    assert!(
        has_force(&drain(&mut session)),
        "a session that never finished stopping is a forced exit"
    );
}

#[test]
fn a_pairing_request_overlays_the_git_view_and_a_answers_it() {
    // a card takes answers only once it has been up a moment, so this one came up a while ago
    let t0 = Instant::now().checked_sub(Duration::from_secs(2)).unwrap();
    let mut app = make(
        Opts {
            session: true,
            start: Route::Sync,
            root: Some(tmp("prompt")),
            ..Opts::default()
        },
        t0,
    );
    seed(&mut app, host_snap(false), t0);
    app.begin(t0);
    app.go(Route::Git, None, t0);
    drain(&mut app);
    app.snapshot(host_snap(true), t0);
    let mut t = term(100, 30);
    paint(&mut app, &mut t, t0);
    assert!(
        rows(&t).iter().any(|r| r.contains("accept")),
        "the card and its keys show over the git view: {:?}",
        rows(&t)
    );
    app.key(key('a'), t0);
    assert_eq!(app.route(), Route::Git, "the view underneath stays");
    assert!(
        drain(&mut app)
            .iter()
            .any(|c| matches!(c, Cmd::Ui(UiCmd::Accept(7, None))))
    );
    app.key(key('5'), t0);
    assert_eq!(
        app.route(),
        Route::Git,
        "digits do not leave a pending prompt"
    );
}

#[test]
fn a_prompt_that_appears_while_unfocused_rings_and_redraws_at_once() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            session: true,
            start: Route::Sync,
            root: Some(tmp("bell")),
            ..Opts::default()
        },
        t0,
    );
    seed(&mut app, host_snap(false), t0);
    app.begin(t0);
    app.focus(false, t0);
    drain(&mut app);
    app.snapshot(host_snap(true), t0);
    assert!(drain(&mut app).iter().any(|c| matches!(c, Cmd::Bell)));
    assert!(app.urgent());
    assert!(app.is_dirty());
    assert_eq!(app.deadline(t0), None, "unfocused still schedules nothing");
}

#[test]
fn key_repeat_never_answers_a_prompt() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            session: true,
            start: Route::Sync,
            root: Some(tmp("repeat")),
            ..Opts::default()
        },
        t0,
    );
    seed(&mut app, host_snap(true), t0);
    app.begin(t0);
    drain(&mut app);
    app.key(
        KeyEvent {
            kind: KeyEventKind::Repeat,
            ..key('a')
        },
        t0,
    );
    assert!(drain(&mut app).is_empty());
}

#[test]
fn answers_come_back_to_the_view_that_asked() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            root: Some(tmp("owner")),
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    let cmds = drain(&mut app);
    let generation = cmds.iter().find_map(|c| match c {
        Cmd::Git(g, GitReq::Status) => Some(*g),
        _ => None,
    });
    let generation = generation.expect("the overview asks for the git status");
    app.data(Data::Git(generation, GitResp::NotRepo), t0);
    let mut t = term(100, 30);
    paint(&mut app, &mut t, t0);
    assert!(
        rows(&t).iter().any(|r| r.contains("not a git repository")),
        "{:?}",
        rows(&t)
    );
}

#[test]
fn a_remote_makes_the_shell_start_the_forge_before_the_view_sees_it() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            root: Some(tmp("forge")),
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    let generation = drain(&mut app).iter().find_map(|c| match c {
        Cmd::Git(g, GitReq::Remote) => Some(*g),
        _ => None,
    });
    app.data(
        Data::Git(
            generation.unwrap(),
            GitResp::Remote(Some("git@github.com:o/r.git".into())),
        ),
        t0,
    );
    let cmds = drain(&mut app);
    assert!(
        matches!(cmds.first(), Some(Cmd::SpawnForge(u)) if u == "git@github.com:o/r.git"),
        "the worker starts first"
    );
}

#[test]
fn opening_a_project_scopes_the_console_and_rises_into_its_overview() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            start: Route::Account,
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    drain(&mut app);
    let root = tmp("open");
    app.run_effects(
        Route::Account,
        3,
        vec![Effect::OpenProject(ProjectRef {
            id: Some("p1".into()),
            name: "site".into(),
            root: Some(root.clone()),
            mode: None,
        })],
        t0,
    );
    assert_eq!(app.route(), Route::Overview);
    assert_eq!(app.scope().name(), Some("site"));
    let cmds = drain(&mut app);
    assert!(cmds.iter().any(|c| matches!(c, Cmd::ResetWorkers)));
    assert!(
        cmds.iter().any(
            |c| matches!(c, Cmd::Remember(r) if r.path == root && r.id.as_deref() == Some("p1"))
        )
    );
    let mut t = term(100, 30);
    paint(&mut app, &mut t, t0);
    assert!(rows(&t)[0].contains("Home › site"), "{:?}", rows(&t)[0]);
    assert!(rows(&t)[1].contains("1 Overview"));
}

fn open_site(app: &mut App, t0: Instant) -> PathBuf {
    let root = tmp("crumbs");
    app.run_effects(
        Route::Account,
        3,
        vec![Effect::OpenProject(ProjectRef {
            id: Some("p1".into()),
            name: "site".into(),
            root: Some(root.clone()),
            mode: None,
        })],
        t0,
    );
    root
}

#[test]
fn esc_and_backspace_climb_the_breadcrumb_one_level_at_a_time() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            start: Route::Account,
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    open_site(&mut app, t0);
    app.go(Route::Help, None, t0);
    assert_eq!(app.crumbs(), ["Home", "site", "Help"]);
    app.key(code(KeyCode::Esc), t0);
    assert_eq!(
        (app.route(), app.scope().name()),
        (Route::Overview, Some("site")),
        "a view goes back to its project"
    );
    app.key(code(KeyCode::Esc), t0);
    assert_eq!(
        (app.route(), app.scope().name()),
        (Route::Overview, None),
        "the project goes back to the dashboard"
    );
    assert!(
        drain(&mut app)
            .iter()
            .any(|c| matches!(c, Cmd::ResetWorkers))
    );
    app.key(code(KeyCode::Esc), t0);
    assert_eq!(
        (app.route(), app.scope().name()),
        (Route::Overview, None),
        "the dashboard is the top"
    );
    assert!(
        !drain(&mut app).iter().any(|c| matches!(c, Cmd::Exit)),
        "esc never quits"
    );
    open_site(&mut app, t0);
    app.go(Route::Help, None, t0);
    app.key(code(KeyCode::Backspace), t0);
    assert_eq!(
        app.route(),
        Route::Overview,
        "backspace climbs too when nothing is typed"
    );
}

#[test]
fn a_click_on_a_breadcrumb_segment_climbs_to_it() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            start: Route::Account,
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    open_site(&mut app, t0);
    app.go(Route::Builds, None, t0);
    let mut t = term(100, 30);
    paint(&mut app, &mut t, t0);
    assert!(
        rows(&t)[0].contains("Home › site › Builds"),
        "{:?}",
        rows(&t)[0]
    );
    let (home, _) = app
        .crumb_hits
        .iter()
        .find(|(_, d)| *d == 0)
        .copied()
        .unwrap();
    let click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: home.x,
        row: home.y,
        modifiers: KeyModifiers::NONE,
    };
    app.mouse(click, t0);
    assert_eq!(
        (app.route(), app.scope().name()),
        (Route::Overview, None),
        "Home goes straight to the dashboard"
    );
}

#[test]
fn a_double_click_on_an_item_opens_it_and_single_clicks_only_select() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            root: Some(tmp("double")),
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    let mut t = term(100, 30);
    paint(&mut app, &mut t, t0);
    drain(&mut app);
    let (r, id) = app
        .hits
        .regions
        .iter()
        .find(|(_, id)| matches!(id, HitId::Row { index: 1, .. }))
        .copied()
        .expect("the overview's git section is clickable");
    let click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: r.x,
        row: r.y,
        modifiers: KeyModifiers::NONE,
    };
    app.mouse(click, t0);
    assert_eq!(
        app.route(),
        Route::Overview,
        "one click selects the section"
    );
    app.mouse(click, t0 + Duration::from_secs(2));
    assert_eq!(
        app.route(),
        Route::Overview,
        "two slow clicks are two selections"
    );
    app.mouse(
        click,
        t0 + Duration::from_secs(2) + Duration::from_millis(150),
    );
    assert_eq!(
        app.route(),
        Route::Git,
        "a double click opens it the way enter does: {id:?}"
    );
}

#[test]
fn every_footer_fits_80_columns_and_ends_on_help() {
    let t0 = Instant::now();
    for route in Route::ALL {
        let mut app = make(
            Opts {
                root: Some(tmp("footer")),
                ..Opts::default()
            },
            t0,
        );
        app.begin(t0);
        app.go(route, None, t0);
        let mut t = term(80, 24);
        paint(&mut app, &mut t, t0);
        let line = rows(&t)[23].clone();
        let foot = line.trim_end_matches("compact").trim_end().to_owned();
        assert!(foot.ends_with("? help"), "{route:?}: {line:?}");
        assert!(crate::tui::widgets::str_width(&foot) <= 80);
        let pairs = foot.split("   ").filter(|s| !s.trim().is_empty()).count();
        assert!(
            pairs <= chrome::FOOTER_KEYS,
            "{route:?}: {pairs} keys in {foot:?}"
        );
    }
}

#[test]
fn the_folder_prompt_checks_the_path_then_reopens_the_project_on_it_and_starts_hosting() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            start: Route::Account,
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    let here = tmp("prompt-cwd");
    let folder = tmp("prompt-target");
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let project = ProjectRef {
        id: Some("p1".into()),
        name: "test-project".into(),
        root: None,
        mode: Some("relay".into()),
    };
    let ask = folder::FolderAsk::new(folder::Purpose::Host, project, here, None);
    app.run_effects(
        Route::Overview,
        1,
        vec![Effect::Modal(Modal::Folder(Box::new(ask)))],
        t0,
    );
    drain(&mut app);
    let mut t = term(100, 30);
    paint(&mut app, &mut t, t0);
    assert!(
        rows(&t)
            .iter()
            .any(|r| r.contains("Host test-project from which folder?")),
        "{:?}",
        rows(&t)
    );
    app.key(code(KeyCode::Down), t0);
    for c in "/no/such/folder".chars() {
        app.key(key(c), t0);
    }
    paint(&mut app, &mut t, t0);
    assert!(app.cursor().is_some(), "the path field has a real caret");
    app.key(code(KeyCode::Enter), t0);
    assert!(app.modals.open(), "a missing folder keeps the card open");
    paint(&mut app, &mut t, t0);
    assert!(
        rows(&t).iter().any(|r| r.contains("no such folder")),
        "{:?}",
        rows(&t)
    );
    app.key(ctrl('u'), t0);
    app.paste(folder.to_string_lossy().into_owned(), t0);
    app.key(code(KeyCode::Enter), t0);
    assert!(!app.modals.open());
    assert_eq!(
        app.scope().root(),
        Some(folder.as_path()),
        "the project is reopened on the chosen folder"
    );
    assert_eq!(app.route(), Route::Sync, "the session starts on Sync");
    let cmds = drain(&mut app);
    assert!(
        cmds.iter()
            .any(|c| matches!(c, Cmd::Remember(r) if r.path == folder)),
        "the folder is remembered for the project"
    );
    assert!(cmds.iter().any(|c| matches!(c, Cmd::StartCloud(attach::CloudStart::Host { root, name }) if *root == folder && name == "test-project")));
    let _ = std::fs::remove_dir_all(&folder);
}

#[test]
fn clicking_a_tab_switches_view_and_other_clicks_reach_the_view() {
    let t0 = Instant::now();
    let mut app = make(Opts::default(), t0);
    app.begin(t0);
    let mut t = term(100, 30);
    paint(&mut app, &mut t, t0);
    let (r, _) = app
        .tab_hits
        .iter()
        .find(|(_, route)| *route == Route::Git)
        .copied()
        .unwrap();
    let click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: r.x + 1,
        row: r.y,
        modifiers: KeyModifiers::NONE,
    };
    app.mouse(click, t0);
    assert_eq!(app.route(), Route::Git);
}

#[test]
fn a_resize_redraws_cleanly_and_matches_a_fresh_frame_at_the_new_size() {
    let t0 = Instant::now();
    let mut app = make(Opts::default(), t0);
    app.begin(t0);
    app.go(Route::Help, None, t0);
    let mut t = term(100, 30);
    paint(&mut app, &mut t, t0);
    t.backend_mut().resize(80, 24);
    app.resize();
    assert!(app.is_dirty());
    paint(&mut app, &mut t, t0);
    let mut fresh = make(Opts::default(), t0);
    fresh.begin(t0);
    fresh.go(Route::Help, None, t0);
    let mut t2 = term(80, 24);
    paint(&mut fresh, &mut t2, t0);
    assert_eq!(rows(&t), rows(&t2));
    assert_eq!(app.shown.area, Rect::new(0, 0, 80, 24));
}

// the tab rule is the one row that may still be gliding
fn without_rule(r: Vec<String>) -> Vec<String> {
    r.into_iter()
        .enumerate()
        .filter(|(i, _)| *i != 2)
        .map(|(_, l)| l)
        .collect()
}

#[test]
fn a_resize_during_a_slide_drops_the_transition_instead_of_leaving_stale_cells() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            level: Level::Full,
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    let mut t = term(100, 30);
    paint(&mut app, &mut t, t0);
    app.go(Route::Help, None, t0);
    t.backend_mut().resize(90, 28);
    paint(&mut app, &mut t, t0 + anim::FRAME);
    assert!(app.motion.trans.is_none());
    let mut fresh = make(Opts::default(), t0);
    fresh.begin(t0);
    fresh.go(Route::Help, None, t0);
    let mut t2 = term(90, 28);
    paint(&mut fresh, &mut t2, t0);
    assert_eq!(without_rule(rows(&t)), without_rule(rows(&t2)));
}

#[test]
fn the_splash_shows_at_once_until_the_target_is_ready_and_any_key_skips_it() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            splash: true,
            level: Level::Full,
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    assert!(app.splash_visible(t0), "no delay before it shows");
    assert!(app.splash_visible(t0 + Duration::from_millis(200)));
    assert!(
        app.splash_visible(t0 + Duration::from_millis(2400)),
        "a slow target keeps it up"
    );
    assert!(
        !app.splash_visible(t0 + Duration::from_millis(2501)),
        "never past 2.5 s"
    );
    let mut t = term(100, 30);
    let at = t0 + Duration::from_millis(200);
    assert!(app.deadline(at).is_some(), "the animation asks for frames");
    paint(&mut app, &mut t, at);
    let text = rows(&t).join("\n");
    assert!(
        text.contains(&format!("proj {}", env!("CARGO_PKG_VERSION"))),
        "{text}"
    );
    assert!(text.contains("loading overview"), "{text}");
    assert!(!text.contains("1 Home"), "no chrome under the splash");
    app.key(key('x'), at);
    assert!(!app.splash_visible(at));
    paint(&mut app, &mut t, at + Duration::from_millis(1));
    assert!(app.fade.is_some(), "leaving the splash dissolves");
    let end = at + anim::TRANSITION + Duration::from_millis(5);
    paint(&mut app, &mut t, end);
    assert!(app.fade.is_none());
    assert!(rows(&t)[1].contains("1 Home"));
}

#[test]
fn a_target_that_is_ready_in_time_with_motion_off_never_holds_the_splash() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            splash: true,
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    app.data(
        Data::Cloud(1, CloudResp::NotSignedIn),
        t0 + Duration::from_millis(40),
    );
    assert!(!app.splash_visible(t0 + Duration::from_millis(200)));
    let mut t = term(100, 30);
    paint(&mut app, &mut t, t0 + Duration::from_millis(200));
    assert!(rows(&t)[1].contains("1 Home"));
    assert!(app.fade.is_none(), "nothing to dissolve from");
}

#[test]
fn a_ready_target_still_plays_the_whole_intro_before_the_first_view() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            splash: true,
            level: Level::Full,
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    app.data(
        Data::Cloud(1, CloudResp::NotSignedIn),
        t0 + Duration::from_millis(40),
    );
    assert!(app.splash_visible(t0 + Duration::from_millis(200)));
    assert!(app.splash_visible(t0 + Duration::from_millis(899)));
    assert!(!app.splash_visible(t0 + Duration::from_millis(900)));
    let mut t = term(100, 30);
    paint(&mut app, &mut t, t0 + Duration::from_millis(200));
    paint(&mut app, &mut t, t0 + Duration::from_millis(901));
    assert!(app.fade.is_some(), "leaving the splash dissolves");
}

#[test]
fn a_target_with_nothing_to_load_skips_the_splash_with_motion_off_and_plays_the_intro_otherwise() {
    let t0 = Instant::now();
    let make_help = |level| {
        make(
            Opts {
                splash: true,
                start: Route::Help,
                level,
                ..Opts::default()
            },
            t0,
        )
    };
    let mut off = make_help(Level::Off);
    off.begin(t0);
    assert!(!off.splash_visible(t0 + Duration::from_millis(200)));
    let mut full = make_help(Level::Full);
    full.begin(t0);
    assert!(full.splash_visible(t0 + Duration::from_millis(200)));
    assert!(!full.splash_visible(t0 + Duration::from_millis(900)));
}

#[test]
fn steady_live_host_never_redraws_but_waiting_spins_at_10fps() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            session: true,
            start: Route::Sync,
            level: Level::Full,
            root: Some(tmp("steady")),
            ..Opts::default()
        },
        t0,
    );
    seed(&mut app, host_snap(false), t0);
    app.begin(t0);
    let mut t = term(80, 24);
    paint(&mut app, &mut t, t0);
    assert!(
        app.views.sync.vs.trans.is_some(),
        "the first frame dissolves in"
    );
    let n = settle(&mut app, &mut t, t0, t0 + Duration::from_secs(3));
    assert!(n >= 10, "intro and pulse should animate, got {n}");
    assert_eq!(app.deadline(t0 + Duration::from_secs(3)), None);
    let idle = settle(
        &mut app,
        &mut t,
        t0 + Duration::from_secs(3),
        t0 + Duration::from_secs(13),
    );
    assert_eq!(idle, 0);
    let mut waiting = host_snap(false);
    waiting.peers.clear();
    let t1 = t0 + Duration::from_secs(13);
    app.snapshot(waiting, t1);
    paint(&mut app, &mut t, t1);
    let spins = settle(&mut app, &mut t, t1, t1 + Duration::from_secs(10));
    assert!((95..=105).contains(&spins), "{spins}");
}

#[test]
fn pairing_modal_dissolves_in_and_settles_on_the_plain_frame() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            session: true,
            start: Route::Sync,
            level: Level::Full,
            root: Some(tmp("dissolve")),
            ..Opts::default()
        },
        t0,
    );
    seed(&mut app, host_snap(false), t0);
    app.begin(t0);
    let mut t = term(100, 30);
    paint(&mut app, &mut t, t0);
    settle(&mut app, &mut t, t0, t0 + Duration::from_secs(3));
    let before = app.shown.clone();
    let t1 = t0 + Duration::from_secs(4);
    app.snapshot(host_snap(true), t1);
    paint(&mut app, &mut t, t1);
    assert_eq!(app.shown, before, "t=0 of the dissolve is the old frame");
    let mid = t1 + anim::TRANSITION / 2;
    paint(&mut app, &mut t, mid);
    let halfway = app.shown.clone();
    assert_ne!(halfway, before);
    let end = t1 + anim::TRANSITION + Duration::from_millis(1);
    paint(&mut app, &mut t, end);
    assert!(app.fade.is_none());
    // truecolor cross-fades blend each cell's colour, so halfway cells match neither end
    let between = halfway
        .content
        .iter()
        .zip(&before.content)
        .zip(&app.shown.content)
        .filter(|((m, b), e)| m != b && m != e)
        .count();
    assert!(between > 20, "{between}");
    assert_eq!(
        app.shown
            .content
            .iter()
            .filter(|c| matches!(c.symbol(), "▒" | "░"))
            .count(),
        0,
        "the settled frame has no shade"
    );
    assert!(
        app.deadline(end).is_some(),
        "the pairing countdown keeps ticking"
    );
}

#[test]
fn the_screen_copies_only_the_rows_the_panel_shows() {
    let t0 = Instant::now();
    let (bus, _wake) = UiBus::new(Role::Host);
    bus.feed().enable();
    let entry = |id: u64| Entry {
        id,
        ts_ms: id,
        what: What::Modified,
        by: By::Host,
        path: RelPath::new(&format!("f{id}")).unwrap(),
        from: None,
        size: 0,
        old: None,
        new: None,
        ver: 0,
        merged: false,
    };
    for i in 1..=100 {
        bus.feed().push_batch([entry(i)]);
    }
    let mut app = make(
        Opts {
            session: true,
            start: Route::Sync,
            root: Some(tmp("feed")),
            ..Opts::default()
        },
        t0,
    );
    seed(&mut app, host_snap(false), t0);
    app.begin(t0);
    let mut t = term(80, 24);
    t.draw(|f| app.draw(f, t0, Some(bus.feed()))).unwrap();
    let snap = host_snap(false);
    let want = view::body_feed_rows(&snap, SyncView::session_rect(app.content));
    assert!(want > 0 && want < 100, "{want}");
    assert_eq!(app.views.sync.vs.feed.rows.len(), want);
    assert_eq!(app.views.sync.vs.feed.len, 100);
    assert_eq!(app.views.sync.vs.feed.rows[0].id, 100);
    assert!(!app.views.sync.vs.feed.needs(want, bus.feed().version()));
    bus.feed().push_batch([entry(101)]);
    assert!(app.views.sync.vs.feed.needs(want, bus.feed().version()));
    app.feed_changed(bus.feed(), t0);
    t.draw(|f| app.draw(f, t0, Some(bus.feed()))).unwrap();
    assert_eq!(app.views.sync.vs.feed.rows.len(), want);
    assert_eq!(app.views.sync.vs.feed.rows[0].id, 101);
}

#[test]
fn a_toast_shows_in_the_footer_and_leaves_on_its_own() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            level: Level::Full,
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    app.go(Route::Help, None, t0);
    app.toast(Toast::Ok("pushed main".into()), t0);
    let mut t = term(100, 30);
    paint(&mut app, &mut t, t0);
    assert!(
        rows(&t)[29].ends_with("✓ pushed main"),
        "{:?}",
        rows(&t)[29]
    );
    let n = settle(&mut app, &mut t, t0, t0 + Duration::from_secs(10));
    assert!(n >= 20, "the fade animates: {n}");
    assert!(!rows(&t)[29].contains("pushed main"));
    assert_eq!(app.deadline(t0 + Duration::from_secs(10)), None);
}

#[test]
fn help_from_a_view_puts_that_views_keys_first() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            root: Some(tmp("help")),
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    app.key(key('?'), t0);
    assert_eq!(app.route(), Route::Help);
    let mut t = term(120, 40);
    paint(&mut app, &mut t, t0);
    let text = rows(&t)[3..].join("\n");
    let (a, b) = (text.find("Overview"), text.find("Global"));
    assert!(a.is_some() && b.is_some() && a < b, "{text}");
}

#[test]
fn help_lights_shown_keys_instead_of_running_them_and_esc_leaves() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            root: Some(tmp("help-keys")),
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    app.go(Route::Builds, None, t0);
    app.key(key('?'), t0);
    assert_eq!(app.route(), Route::Help, "help opens on the builds sheet");
    let mut t = term(120, 40);
    paint(&mut app, &mut t, t0);
    drain(&mut app);
    for c in ['x', 'R', 'r', 'D', '2', ']'] {
        app.key(key(c), t0);
    }
    assert_eq!(
        app.route(),
        Route::Help,
        "no key on the sheet switched views"
    );
    assert!(
        drain(&mut app).is_empty(),
        "no key on the sheet ran its action"
    );
    // the global sheet shows the redraw combo, so there it lights instead of redrawing
    app.key(code(KeyCode::Home), t0);
    paint(&mut app, &mut t, t0);
    let before = app.shown.area;
    app.key(ctrl('l'), t0);
    assert_eq!(
        app.shown.area, before,
        "ctrl-l lit its cap and did not clear the screen"
    );
    app.key(code(KeyCode::Esc), t0);
    assert_eq!(app.route(), Route::Overview, "esc leaves the sheet");
}

#[test]
fn clipboard_text_is_base64_encoded_for_osc52() {
    assert_eq!(base64(b""), "");
    assert_eq!(base64(b"f"), "Zg==");
    assert_eq!(base64(b"fo"), "Zm8=");
    assert_eq!(base64(b"foo"), "Zm9v");
    assert_eq!(base64(b"foobar"), "Zm9vYmFy");
}

#[test]
fn the_start_folder_is_the_nearest_proj_marker() {
    let root = tmp("marker");
    let deep = root.join("a/b");
    std::fs::create_dir_all(&deep).unwrap();
    assert_eq!(marker_root(&deep), None);
    std::fs::write(root.join(".proj"), "").unwrap();
    assert_eq!(marker_root(&deep), Some(root.clone()));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_editor_setting_splits_into_a_program_and_its_arguments() {
    let (prog, args) = split_editor("code -w --reuse-window").unwrap();
    assert_eq!(prog, "code");
    assert_eq!(args, ["-w", "--reuse-window"]);
    assert_eq!(
        split_editor("  vim ").map(|(p, a)| (p, a.len())),
        Some(("vim".to_owned(), 0))
    );
    assert!(split_editor("   ").is_none());
}

#[test]
fn a_changed_setting_applies_to_the_running_interface() {
    let t0 = Instant::now();
    let mut app = make(Opts::default(), t0);
    app.begin(t0);
    app.settings_changed(settings(Level::Full, ThemePref::Light, Depth::True), t0);
    assert_eq!(app.settings.motion, Level::Full);
    assert_eq!(app.theme.tone, crate::tui::theme::Tone::Light);
    assert!(app.is_dirty());
}

#[test]
fn a_cloud_answer_without_an_owner_reaches_the_account_view() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            start: Route::Account,
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    drain(&mut app);
    app.data(Data::Cloud(999, CloudResp::NotSignedIn), t0);
    let mut t = term(100, 30);
    paint(&mut app, &mut t, t0);
    assert!(
        rows(&t).iter().any(|r| r.contains("Sign in to proj cloud")),
        "{:?}",
        rows(&t)
    );
    assert_eq!(app.logged_in, Some(false));
}

#[test]
fn a_cloud_start_opens_sync_with_a_loading_card_and_a_failure_with_fixes_becomes_a_card() {
    let t0 = Instant::now();
    let root = tmp("cloud-start");
    let mut app = make(
        Opts {
            root: Some(root.clone()),
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    drain(&mut app);
    let req = attach::CloudStart::Host {
        root,
        name: "site".into(),
    };
    app.run_effects(
        Route::Overview,
        1,
        vec![Effect::StartCloud(req.clone())],
        t0,
    );
    assert_eq!(app.route(), Route::Sync);
    assert!(
        drain(&mut app)
            .iter()
            .any(|c| matches!(c, Cmd::StartCloud(r) if *r == req))
    );
    let mut t = term(100, 30);
    paint(&mut app, &mut t, t0);
    assert!(
        rows(&t)
            .iter()
            .any(|r| r.contains("hosting site on proj cloud")),
        "{:?}",
        rows(&t)
    );
    app.start_failed(
        "cannot mount\nFSKit module: not enabled\n  fix: enable it in System Settings".into(),
        t0,
    );
    assert!(app.modals.open(), "a reason with fixes is a card");
    paint(&mut app, &mut t, t0);
    assert!(
        rows(&t).iter().any(|r| r.contains("FSKit module")),
        "{:?}",
        rows(&t)
    );
    assert!(
        !rows(&t)
            .iter()
            .any(|r| r.contains("hosting site on proj cloud")),
        "the loading card is gone"
    );
}

#[test]
fn the_mounting_checks_that_fail_become_lines_with_their_fix() {
    use crate::doctor::{Check, Level as Lv};
    let checks = vec![
        Check {
            name: "FSKit module",
            level: Lv::Fail,
            detail: "not enabled".into(),
            fix: Some("System Settings > General > Login Items".into()),
            run: None,
        },
        Check {
            name: "libfuse3",
            level: Lv::Pass,
            detail: "loads".into(),
            fix: None,
            run: None,
        },
        Check {
            name: "git",
            level: Lv::Fail,
            detail: "missing".into(),
            fix: Some("install git".into()),
            run: None,
        },
    ];
    let lines = attach::mount_lines(&checks);
    assert_eq!(
        lines,
        [
            "FSKit module: not enabled",
            "  fix: System Settings > General > Login Items"
        ],
        "only failing mounting checks"
    );
}

// ---- the session state across scopes ----

fn cloud_project(id: &str, name: &str, root: Option<PathBuf>) -> ProjectRef {
    ProjectRef {
        id: Some(id.into()),
        name: name.into(),
        root,
        mode: Some("cloud".into()),
    }
}

fn guest_live(project: &str, mount: &Path) -> UiSnapshot {
    let (bus, _rx) = UiBus::new(Role::Guest);
    bus.update(|s| {
        s.project = Name::new(project).ok();
        s.mount = Some(mount.to_path_buf());
        s.mounted = true;
        s.host_addr = Some(format!("proj.test/{project}"));
        s.peers.push(PeerView {
            id: 1,
            name: Name::new(project).unwrap(),
            fpr: [2; 8],
            state: ConnState::Live,
            rtt_us: 4000,
        });
        s.paths.push(crate::tui::PeerPath {
            id: 1,
            peer: None,
            via: Some(crate::tui::Via::Cloud),
            rtt_us: 4000,
            relay_up: true,
            direct_up: false,
            upgradable: false,
            since_ms: 1,
        });
    });
    bus.read()
}

fn screen(app: &mut App, now: Instant) -> String {
    let mut t = term(120, 32);
    paint(app, &mut t, now);
    rows(&t).join("\n")
}

#[test]
fn a_session_joined_in_one_project_never_shows_as_another_projects_session() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            start: Route::Account,
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    let mount = tmp("ghost-mount");
    app.run_effects(
        Route::Account,
        3,
        vec![Effect::OpenProject(cloud_project(
            "p1",
            "test-project",
            None,
        ))],
        t0,
    );
    app.go(Route::Sync, None, t0);
    app.run_effects(
        Route::Sync,
        4,
        vec![Effect::StartCloud(attach::CloudStart::Join {
            project: "p1".into(),
            mount: Some(mount.clone()),
        })],
        t0,
    );
    app.session_started(guest_live("test-project", &mount), t0);
    assert!(screen(&mut app, t0).contains("Joined test-project"));
    app.key(code(KeyCode::Esc), t0);
    app.key(code(KeyCode::Esc), t0);
    assert_eq!(app.scope().name(), None, "back on the dashboard");
    app.run_effects(
        Route::Overview,
        5,
        vec![Effect::OpenProject(cloud_project("p2", "other", None))],
        t0,
    );
    app.go(Route::Sync, None, t0);
    let s = screen(&mut app, t0);
    assert!(
        !s.contains("Joined test-project"),
        "another project's sync page claims the session: {s}"
    );
    assert!(
        s.contains("Nobody is hosting") || s.contains("Checking who hosts"),
        "the other project shows its own state: {s}"
    );
    assert!(
        s.lines().next().is_some_and(|l| l.contains("test-project")),
        "the running session stays in the header: {s}"
    );
    // coming back to the project shows the same live session again
    app.key(code(KeyCode::Esc), t0);
    app.key(code(KeyCode::Esc), t0);
    app.run_effects(
        Route::Overview,
        6,
        vec![Effect::OpenProject(cloud_project(
            "p1",
            "test-project",
            Some(mount.clone()),
        ))],
        t0,
    );
    app.go(Route::Sync, None, t0);
    assert!(
        screen(&mut app, t0).contains("Joined test-project"),
        "re-entering the project reattaches"
    );
}

#[test]
fn a_session_read_from_one_project_folder_does_not_outlive_the_scope() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            start: Route::Account,
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    let root = tmp("ghost-attached");
    app.run_effects(
        Route::Account,
        3,
        vec![Effect::OpenProject(cloud_project(
            "p1",
            "test-project",
            Some(root.clone()),
        ))],
        t0,
    );
    app.go(Route::Sync, None, t0);
    app.attached(Some(guest_live("test-project", &root)), t0);
    assert!(
        screen(&mut app, t0).contains("read only"),
        "a session of another process here is shown read-only"
    );
    app.key(code(KeyCode::Esc), t0);
    app.key(code(KeyCode::Esc), t0);
    app.run_effects(
        Route::Overview,
        5,
        vec![Effect::OpenProject(cloud_project("p2", "other", None))],
        t0,
    );
    app.go(Route::Sync, None, t0);
    let s = screen(&mut app, t0);
    assert!(
        !s.contains("read only") && !s.contains("Joined test-project"),
        "a stale snapshot of another folder rules this page: {s}"
    );
    app.data(Data::Cloud(1, CloudResp::LoggedIn("me@test".into())), t0);
    drain(&mut app);
    app.key(key('m'), t0);
    assert!(
        app.modals.open(),
        "the start keys work again: m asks where to mount"
    );
}

#[test]
fn a_guest_whose_link_dropped_reads_as_reconnecting_within_the_next_frame() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            start: Route::Account,
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    let mount = tmp("ghost-drop");
    app.run_effects(
        Route::Account,
        3,
        vec![Effect::OpenProject(cloud_project(
            "p1",
            "test-project",
            Some(mount.clone()),
        ))],
        t0,
    );
    app.go(Route::Sync, None, t0);
    let live = guest_live("test-project", &mount);
    app.session_started(live.clone(), t0);
    assert!(
        screen(&mut app, t0)
            .lines()
            .next()
            .is_some_and(|l| l.contains("live"))
    );
    let mut dropped = live;
    if let Some(p) = dropped.paths.first_mut() {
        (p.via, p.relay_up, p.since_ms) = (None, false, crate::tui::now_ms());
    }
    let t1 = t0 + Duration::from_millis(100);
    app.snapshot(dropped, t1);
    let s = screen(&mut app, t1);
    let head = s.lines().next().unwrap_or_default().to_owned();
    assert!(
        !head.contains("live"),
        "a guest with no carrier is not live: {head}"
    );
    assert!(head.contains("reconnecting"), "{head}");
    assert!(!s.contains("Everything is in sync"), "{s}");
}

#[test]
fn s_stops_a_background_session_without_leaving_the_console_and_o_goes_back_to_it() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            start: Route::Account,
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    let mount = tmp("bg-stop");
    app.run_effects(
        Route::Account,
        3,
        vec![Effect::OpenProject(cloud_project(
            "p1",
            "test-project",
            None,
        ))],
        t0,
    );
    app.run_effects(
        Route::Sync,
        4,
        vec![Effect::StartCloud(attach::CloudStart::Join {
            project: "p1".into(),
            mount: Some(mount.clone()),
        })],
        t0,
    );
    app.session_started(guest_live("test-project", &mount), t0);
    app.run_effects(
        Route::Overview,
        5,
        vec![Effect::OpenProject(cloud_project("p2", "other", None))],
        t0,
    );
    app.go(Route::Sync, None, t0);
    let s = screen(&mut app, t0);
    assert!(s.contains("test-project syncs in the background"), "{s}");
    drain(&mut app);
    app.run_effects(
        Route::Sync,
        6,
        vec![Effect::StartCloud(attach::CloudStart::Join {
            project: "p2".into(),
            mount: None,
        })],
        t0,
    );
    assert!(
        !drain(&mut app)
            .iter()
            .any(|c| matches!(c, Cmd::StartCloud(_))),
        "one session per console: a second start is refused"
    );
    app.key(key('o'), t0);
    assert_eq!(
        (app.scope().name(), app.route()),
        (Some("test-project"), Route::Sync),
        "o opens the session's project on Sync"
    );
    assert!(screen(&mut app, t0).contains("Joined test-project"));
    app.key(key('s'), t0);
    assert!(app.modals.open(), "stopping asks first");
    app.key(key('y'), t0);
    let cmds = drain(&mut app);
    assert!(
        cmds.iter().any(|c| matches!(c, Cmd::Ui(UiCmd::Quit))),
        "the session is told to stop"
    );
    assert!(
        !cmds.iter().any(|c| matches!(c, Cmd::Exit)) && app.closing.is_none(),
        "the console stays"
    );
    assert!(
        screen(&mut app, t0)
            .lines()
            .next()
            .is_some_and(|l| l.contains("stopping"))
    );
    app.session_ended(Ok(()), t0);
    assert!(!app.has_session());
    assert!(
        !screen(&mut app, t0)
            .lines()
            .next()
            .unwrap_or_default()
            .contains("test-project live")
    );
}

#[test]
fn the_dashboard_header_and_strip_name_a_running_session() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            start: Route::Account,
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    let mount = tmp("home-strip");
    app.run_effects(
        Route::Account,
        3,
        vec![Effect::OpenProject(cloud_project(
            "p1",
            "test-project",
            None,
        ))],
        t0,
    );
    app.run_effects(
        Route::Sync,
        4,
        vec![Effect::StartCloud(attach::CloudStart::Join {
            project: "p1".into(),
            mount: Some(mount.clone()),
        })],
        t0,
    );
    app.session_started(guest_live("test-project", &mount), t0);
    app.key(code(KeyCode::Esc), t0);
    app.key(code(KeyCode::Esc), t0);
    assert_eq!(app.scope().name(), None);
    let s = screen(&mut app, t0);
    let head = s.lines().next().unwrap_or_default();
    assert!(head.contains("test-project live"), "{head}");
    assert!(
        s.contains("test-project live: joined on cloud"),
        "Home lists the session: {s}"
    );
}

#[test]
fn sync_says_who_hosts_the_project_and_leads_with_the_action_that_fits() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            start: Route::Account,
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    app.data(Data::Cloud(1, CloudResp::LoggedIn("me@test".into())), t0);
    app.run_effects(
        Route::Account,
        3,
        vec![Effect::OpenProject(ProjectRef {
            id: Some("p1".into()),
            name: "test-project".into(),
            root: Some(tmp("hosted")),
            mode: Some("relay".into()),
        })],
        t0,
    );
    drain(&mut app);
    app.go(Route::Sync, None, t0);
    assert!(
        app.ask_presence(t0),
        "Sync asks proj cloud who hosts the project"
    );
    assert!(
        drain(&mut app)
            .iter()
            .any(|c| matches!(c, Cmd::Cloud(_, CloudReq::Host(id)) if id == "p1"))
    );
    assert!(
        !app.ask_presence(t0 + Duration::from_secs(1)),
        "not again before the poll"
    );
    assert!(screen(&mut app, t0).contains("Checking who hosts it"));
    app.data(
        Data::Cloud(
            9,
            CloudResp::Host(
                "p1".into(),
                Some(session::CloudHost {
                    mode: "relay".into(),
                    online: false,
                    ..Default::default()
                }),
            ),
        ),
        t0,
    );
    let s = screen(&mut app, t0);
    assert!(
        s.contains("Nobody is hosting") && s.contains("h  host here"),
        "{s}"
    );
    let found = crate::net::discover::HostAd {
        fullname: "test-project-ab._proj._tcp.local.".into(),
        label: Name::new("test-project-ab").unwrap(),
        project: Name::new("test-project").unwrap(),
        proto: 1,
        fpr: [0; 8],
        addrs: vec!["10.0.0.3:7000".parse().unwrap()],
        machine: Some("studio".into()),
    };
    let mut stranger = found.clone();
    stranger.fullname = "test-project-cd._proj._tcp.local.".into();
    stranger.fpr = [9; 8];
    stranger.machine = Some("studio-lookalike".into());
    app.lan_event(
        crate::net::discover::Found::Added(stranger),
        crate::tui::now_ms(),
    );
    let s = screen(&mut app, t0);
    assert!(
        s.contains("Unpaired host on this network (09090909)"),
        "{s}"
    );
    assert!(
        !s.contains("lookalike"),
        "an unpaired advert's claimed name is not shown: {s}"
    );
    assert!(
        s.contains("j  join unpaired host 09090909") && !s.contains("Hosted by"),
        "{s}"
    );
    let first_key = s
        .lines()
        .find(|l| l.contains("host here") || l.contains("join unpaired"))
        .unwrap();
    assert!(
        first_key.contains("host here"),
        "j is not the primary action for an unpaired host: {s}"
    );
    app.lan_event(
        crate::net::discover::Found::Removed {
            fullname: "test-project-cd._proj._tcp.local.".into(),
        },
        crate::tui::now_ms(),
    );
    app.set_trusted_hosts(vec![([0; 8], "studio".into())]);
    app.lan_event(
        crate::net::discover::Found::Added(found),
        crate::tui::now_ms(),
    );
    let s = screen(&mut app, t0);
    assert!(
        s.contains("Hosted by studio (lan)") && s.contains("j  join studio on this network"),
        "{s}"
    );
    assert!(
        s.lines().any(|l| l.contains("studio") && l.contains("lan")),
        "the hosts table: {s}"
    );
    app.data(
        Data::Cloud(
            9,
            CloudResp::Host(
                "p1".into(),
                Some(session::CloudHost {
                    mode: "relay".into(),
                    online: true,
                    machine: Some("mini".into()),
                    since: Some("2026-11-30T10:00:00Z".into()),
                    ..Default::default()
                }),
            ),
        ),
        t0,
    );
    let s = screen(&mut app, t0);
    assert!(
        s.contains("Hosted by mini (relay)") && s.contains("m  mount it from proj cloud"),
        "the cloud host leads: {s}"
    );
    app.data(
        Data::Cloud(
            9,
            CloudResp::Host(
                "p2".into(),
                Some(session::CloudHost {
                    mode: "cloud".into(),
                    online: true,
                    ..Default::default()
                }),
            ),
        ),
        t0,
    );
    assert!(
        !screen(&mut app, t0).contains("Hosted on proj cloud"),
        "an answer for another project is dropped"
    );
    app.go(Route::Git, None, t0);
    assert!(
        app.wants_presence().is_none() && app.presence_due(t0).is_none(),
        "nothing is polled off Sync and Overview"
    );
}

// the advert's fingerprint is all that marks it paired, and any lan peer can replay it with a name of its own
#[test]
fn a_paired_lan_host_is_named_from_the_trust_store_not_the_advert() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            start: Route::Account,
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    app.data(Data::Cloud(1, CloudResp::LoggedIn("me@test".into())), t0);
    app.run_effects(
        Route::Account,
        3,
        vec![Effect::OpenProject(ProjectRef {
            id: Some("p1".into()),
            name: "test-project".into(),
            root: Some(tmp("paired-name")),
            mode: Some("relay".into()),
        })],
        t0,
    );
    drain(&mut app);
    app.go(Route::Sync, None, t0);
    app.data(
        Data::Cloud(
            9,
            CloudResp::Host(
                "p1".into(),
                Some(session::CloudHost {
                    mode: "relay".into(),
                    online: false,
                    ..Default::default()
                }),
            ),
        ),
        t0,
    );
    let replayed = crate::net::discover::HostAd {
        fullname: "test-project-ef._proj._tcp.local.".into(),
        label: Name::new("test-project-ef").unwrap(),
        project: Name::new("test-project").unwrap(),
        proto: 1,
        fpr: [7; 8],
        addrs: vec!["10.0.0.66:7000".parse().unwrap()],
        machine: Some("payroll-server".into()),
    };
    app.set_trusted_hosts(vec![([7; 8], "studio".into())]);
    app.lan_event(
        crate::net::discover::Found::Added(replayed.clone()),
        crate::tui::now_ms(),
    );
    let s = screen(&mut app, t0);
    assert!(
        !s.contains("payroll-server"),
        "the advert's claimed name is never shown: {s}"
    );
    assert!(
        s.contains("Hosted by studio (lan)"),
        "the trust entry names it: {s}"
    );
    // a pairing made while the advert is listed renames it from the store too
    app.set_trusted_hosts(vec![([7; 8], "studio".into()), ([1; 8], "mini".into())]);
    app.set_trusted_hosts(vec![([7; 8], String::new())]);
    let s = screen(&mut app, t0);
    assert!(
        s.contains("Hosted by 07070707 (lan)") && !s.contains("payroll-server"),
        "a nameless entry shows the short fingerprint: {s}"
    );
}

#[test]
fn switching_tabs_and_resizing_keep_each_views_own_state() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            root: Some(tmp("state")),
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    drain(&mut app);
    assert_eq!(app.page(), Page::Overview);
    let mut t = term(100, 30);
    paint(&mut app, &mut t, t0);
    app.key(code(KeyCode::Tab), t0);
    for r in [Route::Builds, Route::Help, Route::Sync] {
        app.go(r, None, t0);
    }
    t.backend_mut().resize(80, 24);
    app.resize();
    paint(&mut app, &mut t, t0);
    app.go(Route::Overview, None, t0);
    paint(&mut app, &mut t, t0);
    app.key(code(KeyCode::Enter), t0);
    assert_eq!(
        app.route(),
        Route::Git,
        "the section focused before leaving is still the focused one"
    );
}

#[test]
fn the_overview_tab_and_crumbs_read_home_outside_a_project_and_overview_inside_one() {
    let t0 = Instant::now();
    let mut app = make(Opts::default(), t0);
    app.begin(t0);
    let mut t = term(100, 30);
    paint(&mut app, &mut t, t0);
    assert!(rows(&t)[1].contains("1 Home"), "{:?}", rows(&t)[1]);
    assert_eq!(app.crumbs(), ["Home"]);
    open_site(&mut app, t0);
    paint(&mut app, &mut t, t0);
    assert!(rows(&t)[1].contains("1 Overview"), "{:?}", rows(&t)[1]);
    assert_eq!(app.crumbs(), ["Home", "site"]);
    app.go(Route::Account, None, t0);
    assert_eq!(app.crumbs(), ["Home", "site", "Account"]);
    assert_eq!(app.page().label(), "Account");
}

#[test]
fn the_compact_bar_keeps_the_current_tab_and_the_project_and_the_project_climbs_on_a_click() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            start: Route::Account,
            ..Opts::default()
        },
        t0,
    );
    app.begin(t0);
    open_site(&mut app, t0);
    app.go(Route::Builds, None, t0);
    let mut t = term(44, 12);
    paint(&mut app, &mut t, t0);
    let top = rows(&t)[0].clone();
    assert!(top.contains("4 Builds"), "{top:?}");
    assert!(top.trim_end().ends_with("site"), "{top:?}");
    let (r, depth) = app
        .crumb_hits
        .first()
        .copied()
        .expect("the project is clickable");
    assert_eq!(depth, 1);
    let click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: r.x,
        row: r.y,
        modifiers: KeyModifiers::NONE,
    };
    app.mouse(click, t0);
    assert_eq!(
        (app.route(), app.scope().name()),
        (Route::Overview, Some("site")),
        "the project segment climbs to the project's overview"
    );
}

// a session whose peer node published two machines and a running job here
fn fleet_snap() -> UiSnapshot {
    use crate::remote::fleet::{Fleet, MachineRow};
    let m = |n: u8, name: &str, this: bool| MachineRow {
        key: [n; 32],
        machine_id: format!("m{n}"),
        name: name.to_owned(),
        fpr: format!("{n:016x}"),
        this,
        online: true,
        stale: false,
        role: "editor".into(),
        os: "linux".into(),
        arch: "x86_64".into(),
        cpus: Some(4),
        cpu_free_milli: Some(500),
        mem_total: Some(8 << 30),
        mem_avail: Some(2 << 30),
        jobs_running: Some(1),
        jobs_max: Some(4),
        exec_mode: Some("ask".into()),
        exec_you: !this,
        pty: true,
        ephemeral: false,
        sandbox: false,
        via: "lan".into(),
    };
    let mut s = host_snap(false);
    s.fleet = Fleet {
        live: true,
        machines: vec![m(1, "workstation", true), m(2, "vm-1", false)],
        here: vec![crate::output::remote::JobRow {
            machine: "m1".into(),
            name: "workstation".into(),
            job: "0a1b2c3d4e5f6071".into(),
            cmd: r#"["/usr/bin/cargo","test"]"#.into(),
            label: None,
            caller: format!("{:016x}", 2),
            state: "running".into(),
            code: None,
            signal: None,
            reason: None,
            elapsed_ms: None,
            created_ms: crate::tui::now_ms(),
            pty: false,
            first: 0,
            end: 0,
        }],
        ..Fleet::default()
    };
    s
}

#[test]
fn machines_and_jobs_are_pages_five_and_six_and_show_the_sessions_fleet() {
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            session: true,
            start: Route::Sync,
            root: Some(tmp("fleet")),
            ..Opts::default()
        },
        t0,
    );
    // a page that asks a session must not find the real ones of whoever runs the tests
    struct Idle;
    impl crate::remote::console::Wire for Idle {
        fn ask(
            &self,
            _: &serde_json::Value,
            _: &[serde_json::Value],
        ) -> std::io::Result<Vec<serde_json::Value>> {
            Ok(Vec::new())
        }
    }
    app.views.jobs = crate::tui::views::jobs::JobsView::with_wire(std::sync::Arc::new(Idle), t0);
    seed(&mut app, fleet_snap(), t0);
    app.begin(t0);
    drain(&mut app);
    let mut t = term(130, 36);
    app.key(key('5'), t0);
    assert_eq!(app.route(), Route::Machines);
    paint(&mut app, &mut t, t0);
    let s = rows(&t).join("\n");
    assert!(
        s.contains("5 Machines") && s.contains("workstation (this)") && s.contains("vm-1"),
        "{s}"
    );
    assert!(
        s.contains("cargo test") && s.contains("by vm-1"),
        "who runs what: {s}"
    );
    app.key(code_of(KeyCode::Enter), t0);
    assert_eq!(
        app.route(),
        Route::Jobs,
        "enter on a machine opens the jobs page"
    );
    paint(&mut app, &mut t, t0);
    let s = rows(&t).join("\n");
    assert!(
        s.contains("6 Jobs") && s.contains("cargo test") && s.contains("running"),
        "{s}"
    );
    app.key(key('8'), t0);
    assert_eq!(app.route(), Route::Help);
    app.go(Route::Machines, None, t0);
    app.key(key(']'), t0);
    assert_eq!(
        app.route(),
        Route::Jobs,
        "the next tab after machines is jobs"
    );
}

fn code_of(c: KeyCode) -> KeyEvent {
    KeyEvent::new(c, KeyModifiers::NONE)
}

#[test]
fn an_exec_request_from_another_machine_is_answered_from_the_machines_page() {
    use crate::exec::policy::Reply;
    let t0 = Instant::now();
    let mut app = make(
        Opts {
            session: true,
            start: Route::Sync,
            root: Some(tmp("exec-ask")),
            ..Opts::default()
        },
        t0,
    );
    seed(&mut app, fleet_snap(), t0);
    app.begin(t0);
    app.go(Route::Machines, None, t0);
    drain(&mut app);
    let mut s = fleet_snap();
    s.exec_asks.push(crate::tui::ExecPrompt {
        id: 3,
        caller: Name::new("vm-1").unwrap(),
        fpr: [2; 8],
        role: crate::proto::hs::Ceiling::Editor,
        cmd: crate::tui::ExecCmd::Argv(vec!["cargo".into(), "build".into()]),
        cwd: "the project root".into(),
        env: Vec::new(),
        pty: false,
        stdin: false,
        limits: String::new(),
        expires_ms: crate::tui::now_ms() + 100_000,
        truncated: false,
    });
    app.snapshot(s, t0);
    let mut t = term(130, 36);
    paint(&mut app, &mut t, t0);
    let shown = rows(&t).join("\n");
    assert!(
        shown.contains("vm-1") && shown.contains("cargo build"),
        "the request shows over the page: {shown}"
    );
    // a card takes no answer until it has been up for a moment
    std::thread::sleep(Duration::from_millis(1100));
    app.key(key('6'), t0);
    assert_eq!(
        app.route(),
        Route::Machines,
        "digits do not leave a pending request"
    );
    let answer = |app: &mut App, c: char| {
        app.key(key(c), t0);
        drain(app).into_iter().find_map(|c| match c {
            Cmd::Ui(UiCmd::Exec(id, r)) => Some((id, r)),
            _ => None,
        })
    };
    assert_eq!(answer(&mut app, 'a'), Some((3, Reply::Allow)));
    assert_eq!(answer(&mut app, 'A'), Some((3, Reply::AllowRemember)));
    assert_eq!(answer(&mut app, 'r'), Some((3, Reply::Reject)));
    assert_eq!(answer(&mut app, 'd'), Some((3, Reply::RejectForever)));
    app.key(
        KeyEvent {
            kind: KeyEventKind::Repeat,
            ..key('a')
        },
        t0,
    );
    assert!(drain(&mut app).is_empty(), "a held key answers nothing");
}
