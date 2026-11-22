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

    // Export loudness-matched presets for all methods without touching autoload.
    press(&mut app, KeyCode::Char('p'));
    assert_eq!(
        app.save.exported_presets.len(),
        CorrectionMethod::ALL.len(),
        "{:?}",
        app.save.error
    );
    assert!(app.save.applied().is_none());

    // Run full multi-method verification benchmark through the simulator.
    press(&mut app, KeyCode::Char('b'));
    assert!(
        app.save.benchmark.is_running(),
        "benchmark failed to start: {:?} {:?}",
        app.save.error,
        app.measure.issue
    );
    tick_until(&mut app, "benchmark all", Duration::from_secs(60), |a| {
        matches!(a.save.benchmark, BenchmarkState::Done { .. })
    });

    let BenchmarkState::Done {
        raw,
        results,
        summary_path,
    } = &app.save.benchmark
    else {
        panic!("expected finished benchmark");
    };
    assert_eq!(results.len(), CorrectionMethod::ALL.len());
    for r in results {
        assert!(
            r.rms_target_db[0] < raw.rms_target_db[0],
            "{}: L RMS {:.2} did not improve over raw {:.2}",
            r.label,
            r.rms_target_db[0],
            raw.rms_target_db[0]
        );
    }
    let summary_path = summary_path.as_ref().expect("summary file saved");
    let text = std::fs::read_to_string(summary_path).expect("read summary");
    for &m in CorrectionMethod::ALL {
        assert!(
            text.contains(m.label()),
            "missing {} in:\n{text}",
            m.label()
        );
    }
    let screen = render(&app);
    assert!(screen.contains("Benchmark complete"), "{screen}");
    let _ = std::fs::remove_dir_all(root);
}
