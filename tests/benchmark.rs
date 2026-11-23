//! End-to-end test of method cycling, loudness-matched preset export, and multi-method
//! verification benchmarking on the Save screen against the simulator.

use std::time::{Duration, Instant};

use correctsound::app::keys::{KeyCode, KeyEvent, KeyModifiers};
use correctsound::app::{App, BenchmarkState, LevelPhase, Options, Step};
use correctsound::audio::sim::SimConfig;
use correctsound::eq::CorrectionMethod;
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
            "timed out waiting for {what}: {app:?} {:?} {:?}",
            app.message,
            app.save.error
        );
        app.tick();
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn render(app: &App) -> String {
    let mut terminal = Terminal::new(TestBackend::new(140, 45)).expect("test backend");
    terminal
        .draw(|f| correctsound::ui::draw(f, app, &mut Graphics::text_only()))
        .expect("draw");
    let buf = terminal.backend().buffer();
    let width = buf.area.width as usize;
    let mut out = String::new();
    for (i, c) in buf.content().iter().enumerate() {
        out.push_str(c.symbol());
        if (i + 1) % width == 0 {
            out.push('\n');
        }
    }
    out
}

#[test]
fn save_screen_exports_presets_and_benchmarks_all_methods() {
    let root = std::env::temp_dir().join(format!("correctsound-bench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    correctsound::paths::set_root(root.clone());

    let sim_config = SimConfig {
        speed: 40.0,
        ..SimConfig::default()
    };
    let mut app = App::new(Options {
        simulate: true,
        sim_config: Some(sim_config),
        ..Options::default()
    });

    // Setup -> Level -> Measure -> Result -> Save.
    press(&mut app, KeyCode::Enter);
    tick_until(&mut app, "level suggestion", Duration::from_secs(10), |a| {
        a.step == Step::Level
            && a.level.phase == LevelPhase::Listening
            && a.level.suggestion.is_some()
    });
    press(&mut app, KeyCode::Enter);
    tick_until(&mut app, "left heard", Duration::from_secs(10), |a| {
        a.level.phase == LevelPhase::Playing && a.level.heard[0].is_some()
    });
    press(&mut app, KeyCode::Tab);
    tick_until(&mut app, "right heard", Duration::from_secs(10), |a| {
        a.level.heard[1].is_some()
    });
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.step, Step::Measure);
    press(&mut app, KeyCode::Enter);
    tick_until(&mut app, "measure both", Duration::from_secs(20), |a| {
        a.measure.have_both()
    });
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.step, Step::Result);

    // Cycle method on Result screen and go to Save.
    press(&mut app, KeyCode::Char('m'));
    tick_until(&mut app, "method redesign", Duration::from_secs(10), |a| {
        !a.designing()
    });
    assert_eq!(app.design_options.method, CorrectionMethod::TightPeq);
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.step, Step::Save);

    // Export loudness-matched presets for all methods without touching autoload; key must
    // return immediately while designs run in the background.
    let t_p = Instant::now();
    press(&mut app, KeyCode::Char('p'));
    assert!(
        t_p.elapsed() < Duration::from_millis(50),
        "p key blocked the UI thread for {:?}",
        t_p.elapsed()
    );
    tick_until(&mut app, "preset export", Duration::from_secs(15), |a| {
        !a.batch_designing() && !a.save.exported_presets.is_empty()
    });
    assert_eq!(
        app.save.exported_presets.len(),
        CorrectionMethod::ALL.len(),
        "{:?}",
        app.save.error
    );
    assert!(app.save.applied().is_none());
    let sim = app.sim_state().expect("sim state");
    {
        let st = sim.lock().expect("lock");
        assert_eq!(st.saved_presets.len(), CorrectionMethod::ALL.len());
        assert!(st.eq.is_none());
    }

    // Run full multi-method verification benchmark through the simulator; key must return
    // immediately while designs run in the background.
    let t_b = Instant::now();
    press(&mut app, KeyCode::Char('b'));
    assert!(
        t_b.elapsed() < Duration::from_millis(50),
        "b key blocked the UI thread for {:?}",
        t_b.elapsed()
    );
    tick_until(&mut app, "benchmark start", Duration::from_secs(15), |a| {
        a.save.benchmark.is_running()
    });
    tick_until(&mut app, "benchmark all", Duration::from_secs(60), |a| {
        matches!(a.save.benchmark, BenchmarkState::Done { .. })
    });
    assert!(app.save.error.is_none(), "{:?}", app.save.error);
    assert!(
        sim.lock().expect("lock").eq.is_none(),
        "benchmark without an installed preset must restore the EQ host to empty"
    );

    let BenchmarkState::Done {
        raw,
        entries,
        summary_path,
        ..
    } = &app.save.benchmark
    else {
        panic!("expected finished benchmark");
    };
    assert_eq!(entries.len(), CorrectionMethod::ALL.len());
    assert!(
        raw.mono_lr_db.is_some(),
        "Position 1 simultaneous L+R sweep should score raw Mono L+R"
    );
    for e in entries {
        assert!(
            e.score.rms_target_db[0] < raw.rms_target_db[0],
            "{}: L RMS {:.2} did not improve over raw {:.2}",
            e.score.label,
            e.score.rms_target_db[0],
            raw.rms_target_db[0]
        );
        assert!(
            e.score.mono_lr_db.is_some() && e.verify_both.is_some(),
            "{}: expected simultaneous L+R verification score & capture",
            e.score.label
        );
    }
    let summary_path = summary_path.as_ref().expect("summary file saved");
    let text = std::fs::read_to_string(summary_path).expect("read summary");
    assert!(
        text.contains("Mono L+R"),
        "missing Mono L+R column:\n{text}"
    );
    for &m in CorrectionMethod::ALL {
        assert!(
            text.contains(m.label()),
            "missing {} in:\n{text}",
            m.label()
        );
    }
    let screen = render(&app);
    assert!(screen.contains("Benchmark complete"), "{screen}");
    assert!(
        screen.contains("Mono L+R"),
        "expected Mono L+R column:\n{screen}"
    );
    assert!(
        screen.contains('█'),
        "expected visual score bars:\n{screen}"
    );

    // Cycle Tab through Both -> Left -> Right -> L+R (summed mono) -> Both.
    press(&mut app, KeyCode::Tab);
    press(&mut app, KeyCode::Tab);
    press(&mut app, KeyCode::Tab);
    let mono_screen = render(&app);
    assert!(
        mono_screen.contains("L+R (summed mono)"),
        "expected Tab to reach summed L+R view:\n{mono_screen}"
    );
    press(&mut app, KeyCode::Tab);

    // Interactive Compare navigation: move to Raw, toggle Decay view, toggle back, live audition,
    // stop audition cleanly, then pick 2 methods with Space and install both with `a`.
    for _ in 0..=CorrectionMethod::ALL.len() {
        press(&mut app, KeyCode::Up);
    }
    let raw_screen = render(&app);
    assert!(raw_screen.contains("Raw (no EQ)"), "{raw_screen}");
    press(&mut app, KeyCode::Char('d'));
    let decay_screen = render(&app);
    assert!(decay_screen.contains("bass decay"), "{decay_screen}");
    press(&mut app, KeyCode::Char('d'));

    // Move to first method, audition live (`l`), verify EQ host loaded it, then stop (`u`).
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Char('l'));
    assert!(
        sim.lock().expect("lock").eq.is_some(),
        "live audition `l` must load preset into EQ host"
    );
    let live_screen = render(&app);
    assert!(live_screen.contains("live"), "{live_screen}");
    press(&mut app, KeyCode::Char('u'));
    assert!(
        sim.lock().expect("lock").eq.is_none(),
        "stopping audition with `u` must restore EQ host"
    );

    // Ensure two methods are picked with Space, then install both with `a`.
    let need_toggle_first = match &app.save.benchmark {
        BenchmarkState::Done { selected, .. } => !selected[0],
        _ => false,
    };
    if need_toggle_first {
        press(&mut app, KeyCode::Char(' '));
    }
    press(&mut app, KeyCode::Down);
    let need_toggle_second = match &app.save.benchmark {
        BenchmarkState::Done { selected, .. } => !selected[1],
        _ => false,
    };
    if need_toggle_second {
        press(&mut app, KeyCode::Char(' '));
    }
    press(&mut app, KeyCode::Char('a'));
    assert!(app.save.error.is_none(), "{:?}", app.save.error);
    assert!(app.save.applied().is_some(), "primary pick installed");
    assert!(
        !app.save.extra_installed.is_empty(),
        "secondary pick must also be saved in EQ host"
    );

    // Reviewing that saved session must automatically reload all saved benchmark captures so
    // the user can inspect and compare them without re-measuring.
    let session_dir = app.session_dir().expect("session dir");
    let mut reviewed = App::new(Options {
        simulate: true,
        review: Some(session_dir),
        ..Options::default()
    });
    tick_until(
        &mut reviewed,
        "saved benchmark reload on review",
        Duration::from_secs(20),
        |a| a.save.benchmark.is_done(),
    );
    press(&mut reviewed, KeyCode::Enter);
    assert_eq!(reviewed.step, Step::Save);
    let BenchmarkState::Done {
        raw: reloaded_raw,
        entries: reloaded,
        ..
    } = &reviewed.save.benchmark
    else {
        panic!("expected reloaded benchmark preserved on entering Save");
    };
    assert_eq!(reloaded.len(), CorrectionMethod::ALL.len());
    assert!(
        reloaded_raw.mono_lr_db.is_some(),
        "review must reload both-1-capture.wav for raw Mono L+R"
    );
    assert!(
        reloaded
            .iter()
            .all(|e| e.score.mono_lr_db.is_some() && e.verify_both.is_some()),
        "review must reload verify-<slug>-both-capture.wav"
    );
    let reviewed_screen = render(&reviewed);
    assert!(
        reviewed_screen.contains("Benchmark complete"),
        "{reviewed_screen}"
    );

    // Starting a benchmark while a preset is installed and aborting mid-run with `s` must restore
    // the installed preset rather than leaving a temporary benchmark preset loaded.
    let installed_name = app.save.applied().expect("applied").preset_name.clone();
    let installed_eq = sim
        .lock()
        .expect("lock")
        .eq
        .clone()
        .expect("installed eq active");
    press(&mut app, KeyCode::Char('b'));
    tick_until(
        &mut app,
        "second benchmark start",
        Duration::from_secs(15),
        |a| a.save.benchmark.is_running(),
    );
    press(&mut app, KeyCode::Char('s'));
    assert!(!app.save.benchmark.is_running());
    assert!(app.save.error.is_none(), "{:?}", app.save.error);
    assert_eq!(
        app.save.applied().expect("still applied").preset_name,
        installed_name
    );
    let restored_eq = sim.lock().expect("lock").eq.clone().expect("restored eq");
    assert_eq!(restored_eq.is_fir(), installed_eq.is_fir());
    assert_eq!(
        restored_eq.channels[0].len(),
        installed_eq.channels[0].len()
    );
    let _ = std::fs::remove_dir_all(root);
}
