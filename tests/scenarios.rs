//! Situations from real use, played out on the simulator: a mic plugged in late, the wrong
//! output chosen, and a room of known size and layout that the room screen has to find.

use std::time::{Duration, Instant};

use correctsound::app::keys::{KeyCode, KeyEvent, KeyModifiers};
use correctsound::app::{App, LevelPhase, Options, Overlay, Step};
use correctsound::audio::sim::{SimConfig, SimState};
use correctsound::platform::sim::SINK;
use correctsound::ui::graphics::Graphics;
use ratatui::Terminal;
use ratatui::backend::TestBackend;

fn press(app: &mut App, code: KeyCode) {
    app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
}

fn tick_until(app: &mut App, what: &str, timeout: Duration, done: impl Fn(&App) -> bool) {
    let start = Instant::now();
    while !done(app) {
        assert!(
            start.elapsed() < timeout,
            "timed out waiting for {what}: {app:?} {:?}",
            app.message
        );
        app.tick();
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Lets the app run for `time`, ticking as the event loop does.
fn run_for(app: &mut App, time: Duration) {
    let start = Instant::now();
    while start.elapsed() < time {
        app.tick();
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The screen drawn on a terminal `cols` × `rows` cells, as text.
fn render(app: &App, cols: u16, rows: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(cols, rows)).expect("test backend");
    terminal
        .draw(|f| correctsound::ui::draw(f, app, &mut Graphics::text_only()))
        .expect("draw");
    let buf = terminal.backend().buffer();
    let mut out = String::new();
    for (i, c) in buf.content().iter().enumerate() {
        out.push_str(c.symbol());
        if (i + 1) % usize::from(cols) == 0 {
            out.push('\n');
        }
    }
    out
}

fn app_with(config: SimConfig, state: SimState) -> App {
    // All tests in this binary share one process-wide test root (set_root uses OnceLock).
    let root = std::env::temp_dir().join(format!("correctsound-scenarios-{}", std::process::id()));
    correctsound::paths::set_root(root);
    App::new(Options {
        simulate: true,
        sim_config: Some(config),
        sim_state: Some(state),
        ..Options::default()
    })
}

/// From the devices step to the level step's noise playing from the left speaker, on
/// whatever output is selected.
fn to_level_noise(app: &mut App) {
    press(app, KeyCode::Enter);
    assert_eq!(app.step, Step::Level, "{:?}", app.message);
    tick_until(app, "a suggested level", Duration::from_secs(10), |a| {
        a.level.suggestion.is_some()
    });
    press(app, KeyCode::Enter);
    tick_until(
        app,
        "the left speaker heard",
        Duration::from_secs(10),
        |a| a.level.phase == LevelPhase::Playing && a.level.heard[0].is_some(),
    );
}

/// From the devices step through the level step to the measure step.
fn to_measure_step(app: &mut App) {
    to_level_noise(app);
    finish_level_step(app);
}

/// The right speaker's noise, then on to the measure step.
fn finish_level_step(app: &mut App) {
    press(app, KeyCode::Tab);
    tick_until(
        app,
        "the right speaker heard",
        Duration::from_secs(10),
        |a| a.level.heard[1].is_some(),
    );
    press(app, KeyCode::Enter);
    assert_eq!(app.step, Step::Measure);
}

/// Measures `positions` mic positions; the simulated mic moves 25 cm for each added one.
fn measure_positions(app: &mut App, positions: usize) {
    press(app, KeyCode::Enter);
    for n in 1..=positions {
        if n > 1 {
            press(app, KeyCode::Char('a'));
        }
        tick_until(app, "a mic position", Duration::from_secs(30), |a| {
            a.measure.positions.iter().all(|p| p.len() == n) && !a.measure.running()
        });
        assert!(app.measure.issue.is_none(), "{:?}", app.measure.issue);
    }
}

#[test]
fn the_chosen_output_stays_when_the_mic_is_plugged_in_late() {
    // As it happened: the laptop's own speakers are the system's default, the mic is not
    // plugged in yet, and the person picks the speakers while the app waits for it.
    let laptop = "alsa_output.laptop.speaker".to_owned();
    let state = SimState {
        mic_plugged: false,
        other_outputs: vec![(laptop.clone(), "Laptop speakers".to_owned())],
        default_output: Some(laptop.clone()),
        ..SimState::default()
    };
    let mut app = app_with(SimConfig::default(), state);
    assert_eq!(app.sink().map(|s| s.name.clone()), Some(laptop));
    assert!(render(&app, 150, 44).contains("Plug in the UMIK-1"));
    press(&mut app, KeyCode::Down);
    assert_eq!(app.sink().map(|s| s.name.as_str()), Some(SINK));
    // The app lists the devices every second while it waits: the choice must hold.
    run_for(&mut app, Duration::from_millis(2500));
    assert_eq!(app.sink().map(|s| s.name.as_str()), Some(SINK));
    app.sim_state()
        .expect("simulating")
        .lock()
        .expect("sim state")
        .mic_plugged = true;
    tick_until(&mut app, "the mic", Duration::from_secs(5), |a| {
        a.mic().is_some()
    });
    assert_eq!(
        app.sink().map(|s| s.name.as_str()),
        Some(SINK),
        "plugging the mic in moved the output"
    );
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.step, Step::Level, "{:?}", app.message);
}

#[test]
fn measuring_the_wrong_output_is_caught() {
    // The laptop's speakers chosen by mistake: the mic hardly hears them, and the sweep
    // says so instead of making an EQ from the room's noise.
    let laptop = "alsa_output.laptop.speaker".to_owned();
    let state = SimState {
        other_outputs: vec![(laptop.clone(), "Laptop speakers".to_owned())],
        default_output: Some(laptop.clone()),
        ..SimState::default()
    };
    let mut app = app_with(SimConfig::default(), state);
    assert_eq!(app.sink().map(|s| s.name.clone()), Some(laptop));
    to_level_noise(&mut app);
    // The meter barely moved: far under the level the room calls for, and the level step
    // says why.
    let heard = app.level.heard[0].expect("a reading");
    assert!(heard < app.level.target_spl - 30.0, "heard {heard} dB");
    assert!(app.level.noise_unheard());
    let screen = render(&app, 150, 44);
    assert!(
        screen.contains("hardly hears the noise") && screen.contains("Laptop speakers"),
        "{screen}"
    );
    finish_level_step(&mut app);
    press(&mut app, KeyCode::Enter);
    tick_until(
        &mut app,
        "the sweep's verdict",
        Duration::from_secs(30),
        |a| a.measure.issue.is_some() || a.measure.positions.iter().all(|p| !p.is_empty()),
    );
    let issue = app.measure.issue.clone().expect("the sweep is rejected");
    eprintln!("wrong output: {issue}");
    assert!(app.measure.positions.iter().all(Vec::is_empty));
}

#[test]
fn the_true_room_explains_the_simulated_measurement() {
    // A room of known size and layout: 5.64 × 5.24 m, the speakers in its right-hand corner.
    let config = SimConfig::living_room();
    let truth = config.scene.clone().expect("a room").setup;
    let mut app = app_with(config, SimState::default());
    to_measure_step(&mut app);
    measure_positions(&mut app, 3);
    // Each position heard the room differently: the mic really moved.
    let positions = &app.measure.responses[1]
        .as_ref()
        .expect("measured")
        .positions;
    assert_eq!(positions.len(), 3);

    // The longest-ringing standing wave, side to side at 32.7 Hz, rings 1.6 s in the
    // simulated room: the decay measurement finds it.
    let modes = app.modes(1);
    let side = modes
        .iter()
        .find(|m| (m.hz - 32.7).abs() < 1.5)
        .unwrap_or_else(|| panic!("the 33 Hz wave among {modes:?}"));
    eprintln!("33 Hz rings {:.2} s (simulated 1.6 s)", side.t60_s);
    assert!((1.1..=2.2).contains(&side.t60_s), "{side:?}");

    // The room screen opens on an unsaved starter room; entering the living room's real
    // dimensions reproduces the measured bass and identifies the 32.7 Hz side-to-side mode.
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.step, Step::Compare);
    press(&mut app, KeyCode::Char('r'));
    assert_eq!(app.overlay, Some(Overlay::Room));
    assert!(app.room.showing_draft());
    assert!(
        app.room.current().is_none(),
        "draft starter room must not run the modal model"
    );
    app.room.load(vec![truth], None);
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
    assert_eq!(app.overlay, Some(Overlay::Room));
    let derived = app.room.current().expect("derived model for entered room");
    let worst = derived
        .agreement_db
        .iter()
        .flatten()
        .copied()
        .fold(0.0, f64::max);
    assert!(
        worst <= correctsound::app::room::GOOD_AGREEMENT_DB,
        "true room should match the measurement well; got worst ±{worst:.2} dB"
    );
    assert!(
        derived.named.iter().any(|n| n
            .mode
            .is_some_and(|m| m.order == [0, 1, 0] && (n.measured.hz - 32.7).abs() < 1.5)),
        "expected 32.7 Hz side-to-side mode named: {:?}",
        derived.named
    );

    // Every screen draws at a small, a usual and an ultrawide terminal size.
    for (cols, rows) in [(80, 24), (150, 44), (320, 62)] {
        let screen = render(&app, cols, rows);
        assert!(screen.contains("Rooms"), "{cols}×{rows}:\n{screen}");
    }
    press(&mut app, KeyCode::Esc);
    for (cols, rows) in [(80, 24), (150, 44), (320, 62)] {
        let screen = render(&app, cols, rows);
        assert!(screen.contains("Compare"), "{cols}×{rows}:\n{screen}");
        if cols >= 115 && rows >= 28 {
            assert!(screen.contains("Tilt"), "{cols}×{rows}:\n{screen}");
        }
    }
}

#[test]
fn preset_manager_works_without_a_mic_or_calibration_and_tracks_installed_eq() {
    let hdmi = "alsa_output.dell.hdmi4".to_owned();
    let headphones = "alsa_output.laptop.headphones".to_owned();
    let state = SimState {
        mic_plugged: false,
        other_outputs: vec![
            (hdmi.clone(), "Dell HDMI".to_owned()),
            (headphones.clone(), "Laptop Headphones".to_owned()),
        ],
        default_output: Some("easyeffects_sink".to_owned()),
        presets: vec![
            "CoSo-010-02122026-MixedPhaseFIR-Natural".to_owned(),
            "Music".to_owned(),
        ],
        ..SimState::default()
    };
    let mut app = app_with(SimConfig::default(), state);
    assert!(app.mic().is_none());

    // Open the preset manager immediately from Setup (`p`) with no mic plugged in.
    press(&mut app, KeyCode::Char('p'));
    assert_eq!(app.overlay, Some(Overlay::Presets));
    assert!(!app.presets.catalog.status.ready);
    assert!(
        render(&app, 150, 44).contains("EasyEffects virtual sink"),
        "must flag virtual sink as OS default"
    );

    // `f` configures multi-output tracking, creates/enables the Flat fallback, and fixes the
    // OS default output away from `easyeffects_sink`.
    press(&mut app, KeyCode::Char('f'));
    assert!(
        app.presets.catalog.status.ready,
        "{:?}",
        app.presets.catalog.status
    );
    assert_eq!(app.presets.catalog.presets[0].name, "Flat");
    assert!(app.presets.catalog.presets[0].is_fallback);

    // Flat cannot be deleted while it is the active fallback.
    press(&mut app, KeyCode::Home);
    press(&mut app, KeyCode::Char('x'));
    assert!(app.presets.confirm_delete.is_none());
    assert!(
        app.message
            .as_deref()
            .is_some_and(|m| m.contains("Flat") && m.contains("cannot be deleted"))
    );

    // Move to CoSo-010, inspect its decoded origin, assign it to Dell HDMI (`a`), load it
    // (`Enter`), then unassign (`u`).
    press(&mut app, KeyCode::Down);
    assert_eq!(
        app.presets.selected().map(|p| p.name.as_str()),
        Some("CoSo-010-02122026-MixedPhaseFIR-Natural")
    );
    let detail_screen = render(&app, 150, 44);
    assert!(
        detail_screen.contains("Mixed-phase FIR · Natural")
            && detail_screen.contains("install #10"),
        "{detail_screen}"
    );
    press(&mut app, KeyCode::Char('a'));
    assert_eq!(app.presets.selected().expect("selected").autoloads.len(), 1);
    press(&mut app, KeyCode::Enter);
    assert!(app.presets.selected().expect("selected").active);
    press(&mut app, KeyCode::Char('u'));
    assert!(
        app.presets
            .selected()
            .expect("selected")
            .autoloads
            .is_empty()
    );

    // Delete `Music` individually (`x`, cancel with `Esc`, then `x` + `y`).
    press(&mut app, KeyCode::End);
    assert_eq!(
        app.presets.selected().map(|p| p.name.as_str()),
        Some("Music")
    );
    press(&mut app, KeyCode::Char('x'));
    assert_eq!(app.presets.confirm_delete.as_deref(), Some("Music"));
    press(&mut app, KeyCode::Esc);
    assert!(app.presets.confirm_delete.is_none());
    assert!(
        app.presets
            .catalog
            .presets
            .iter()
            .any(|p| p.name == "Music")
    );
    press(&mut app, KeyCode::Char('x'));
    press(&mut app, KeyCode::Char('y'));
    assert!(
        !app.presets
            .catalog
            .presets
            .iter()
            .any(|p| p.name == "Music")
    );

    // Renders cleanly at small, normal, and ultrawide terminal sizes.
    for (cols, rows) in [(80, 24), (150, 44), (320, 62)] {
        let screen = render(&app, cols, rows);
        assert!(
            screen.contains("Presets in EasyEffects"),
            "{cols}×{rows}:\n{screen}"
        );
    }

    press(&mut app, KeyCode::Esc);
    assert!(app.overlay.is_none());

    // Standalone `presets_only` mode (`correctsound presets`) opens directly on Presets and
    // quits on `Esc`.
    let mut standalone = App::new(Options {
        simulate: true,
        presets_only: true,
        ..Options::default()
    });
    assert_eq!(standalone.overlay, Some(Overlay::Presets));
    assert!(render(&standalone, 120, 36).contains("PRESETS"));
    press(&mut standalone, KeyCode::Esc);
    assert!(standalone.quit);

    // Full measurement + install (`a`) automatically configures Flat fallback and records
    // which speaker the preset was measured for.
    let mut measured = app_with(SimConfig::default(), SimState::default());
    to_measure_step(&mut measured);
    measure_positions(&mut measured, 1);
    press(&mut measured, KeyCode::Enter);
    assert_eq!(measured.step, Step::Compare);
    press(&mut measured, KeyCode::Char('1'));
    press(&mut measured, KeyCode::Char('a'));
    let installed_name = measured
        .compare
        .applied()
        .expect("installed")
        .preset_name
        .clone();
    press(&mut measured, KeyCode::Char('o'));
    assert_eq!(measured.overlay, Some(Overlay::Presets));
    assert!(measured.presets.catalog.status.ready);
    assert_eq!(
        measured.presets.selected().map(|p| p.name.as_str()),
        Some(installed_name.as_str())
    );
    // Even after unassigning autoload, the preset remembers it was measured for Simulated speakers.
    press(&mut measured, KeyCode::Char('u'));
    let screen = render(&measured, 150, 44);
    assert!(
        screen.contains("Measured for: Simulated speakers"),
        "{screen}"
    );
}
