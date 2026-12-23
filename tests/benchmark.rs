//! End-to-end tests of the unified Step 4 (`Compare`) screen: immediate predicted 3-method
//! comparison, single-method (`v`) and full (`b`) mic verification, incremental cancel (`s`),
//! option-keyed verification cache (`p`/`P`), live A/B audition (`l`), multi-preset install
//! (`Space` + `a`) under names in the screen's order, multi-method file & preset export (`e`),
//! deleting the presets nothing uses from the EQ host (`D`, then `y`), responsive layouts
//! (`80×24` to `360×68`), and `correctsound review` reload.

use std::time::{Duration, Instant};

use correctsound::app::keys::{KeyCode, KeyEvent, KeyModifiers};
use correctsound::app::{App, LevelPhase, Options, Step};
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
            app.compare.error
        );
        app.tick();
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn render_size(app: &App, cols: u16, rows: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(cols, rows)).expect("test backend");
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

fn render(app: &App) -> String {
    render_size(app, 150, 44)
}

fn init_test_root() {
    // All tests in this binary share one process-wide test root (set_root uses OnceLock),
    // so never delete it while sibling tests may still be running.
    let root = std::env::temp_dir().join(format!("correctsound-bench-{}", std::process::id()));
    correctsound::paths::set_root(root);
}

#[test]
fn unified_compare_flow_predicts_verifies_auditions_exports_and_installs() {
    init_test_root();

    let sim_config = SimConfig {
        speed: 40.0,
        ..SimConfig::default()
    };
    let mut app = App::new(Options {
        simulate: true,
        sim_config: Some(sim_config),
        ..Options::default()
    });
    // Presets earlier sessions left in the EQ host (from earlier versions, an earlier install
    // and an export this session writes again), and the user's own, which look alike.
    let earlier = [
        "CoSo-003-01112026",
        "CoSo-Bench-classic",
        "CS-03-261201-01-GentlePEQ-Natural",
        "CS-Compare-01-BalancedPEQ-Natural",
    ];
    let users = ["Music", "CS-Rock"];
    app.sim_state()
        .expect("sim state")
        .lock()
        .expect("lock")
        .presets
        .extend(earlier.iter().chain(&users).map(|n| (*n).to_owned()));

    // Setup -> Level -> Measure -> Compare (4-step wizard).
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
    assert_eq!(app.step, Step::Compare);

    // All 3 methods are immediately designed & loudness-matched on entry, showing predicted
    // metrics and rich Step-4 details (EQ curves + filter table + Tune controls).
    assert_eq!(app.compare.designs.len(), CorrectionMethod::ALL.len());
    let start_method = app
        .compare
        .highlighted_method()
        .expect("cursor starts on recommended 0 ms method");
    assert!(
        app.compare
            .design_for(start_method)
            .expect("design")
            .eq
            .latency_ms()
            < 1.0,
        "initial recommended row must be 0 ms latency, got {start_method}"
    );
    let pred_screen = render(&app);
    assert!(
        pred_screen.contains("Recommended:")
            && pred_screen.contains("Details & Tune")
            && pred_screen.contains("equalizer, dB")
            && pred_screen.contains('▒'),
        "expected predicted bars + Details & Tune + EQ curve immediately:\n{pred_screen}"
    );

    // Compact 80×24 terminal renders cleanly and cycles d through Response -> EQ -> Decay -> Details.
    let small_resp = render_size(&app, 80, 24);
    assert!(
        small_resp.contains("Compare") && small_resp.contains("Raw (no EQ)"),
        "{small_resp}"
    );
    press(&mut app, KeyCode::Char('d')); // EqOnly
    let small_eq = render_size(&app, 80, 24);
    assert!(small_eq.contains("equalizer"), "{small_eq}");
    press(&mut app, KeyCode::Char('d')); // Decay (honest unverified note)
    let small_decay = render_size(&app, 80, 24);
    assert!(
        small_decay.contains("No post-EQ decay measurement"),
        "{small_decay}"
    );
    press(&mut app, KeyCode::Char('d')); // Details
    let small_det = render_size(&app, 80, 24);
    assert!(
        small_det.contains("Details & Tune") && small_det.contains("Target"),
        "{small_det}"
    );
    press(&mut app, KeyCode::Char('d')); // back to ResponseEq
    let _ = render(&app); // restore wide layout flag

    // Export all 3 loudness-matched methods to disk + EQ host presets with `e` (keeps autoload untouched).
    press(&mut app, KeyCode::Char('e'));
    assert!(app.compare.error.is_none(), "{:?}", app.compare.error);
    assert_eq!(
        app.compare.exported_presets.len(),
        CorrectionMethod::ALL.len()
    );
    let methods_dir = app.compare.exported_dir.clone().expect("methods dir");
    for &m in CorrectionMethod::ALL {
        assert!(
            methods_dir.join(m.slug()).join("report.txt").exists(),
            "missing exported report for {}",
            m.slug()
        );
    }
    assert!(app.compare.applied().is_none());
    let sim = app.sim_state().expect("sim state");
    {
        let st = sim.lock().expect("lock");
        assert_eq!(st.saved_presets.len(), CorrectionMethod::ALL.len());
        assert!(
            st.saved_presets
                .iter()
                .any(|(name, _)| name == "CS-Compare-01-BalancedPEQ-Natural"),
            "expected descriptive exported preset name, got {:?}",
            st.saved_presets
                .iter()
                .map(|(n, _)| n.as_str())
                .collect::<Vec<_>>()
        );
        assert!(st.eq.is_none());
    }

    // Verify just ONE highlighted method (`v`) first: upgrades only that row!
    press(&mut app, KeyCode::Char('1')); // Balanced PEQ
    assert_eq!(
        app.compare.highlighted_method(),
        Some(CorrectionMethod::Classic)
    );
    press(&mut app, KeyCode::Char('v'));
    tick_until(&mut app, "single verify", Duration::from_secs(20), |a| {
        !a.compare.verifying()
    });
    let key = app.design_options.tuning_key();
    assert_eq!(app.compare.verified_count(key), 1);
    assert!(
        app.compare
            .verified_for(CorrectionMethod::Classic, key)
            .is_some()
    );
    assert!(
        sim.lock().expect("lock").eq.is_none(),
        "single verify without an installed preset must restore EQ host"
    );

    // Changing target preset `p` keeps the cached check for Natural without wiping it; pressing
    // `P` back to Natural restores it immediately with zero re-sweeping!
    press(&mut app, KeyCode::Char('p'));
    tick_until(&mut app, "warm redesign", Duration::from_secs(10), |a| {
        !a.designing()
    });
    let warm_key = app.design_options.tuning_key();
    assert_eq!(app.compare.verified_count(warm_key), 0);
    assert!(
        app.compare
            .has_earlier_verify(CorrectionMethod::Classic, warm_key)
    );
    assert!(render(&app).contains("pred (old ✔)"));
    press(&mut app, KeyCode::Char('P'));
    tick_until(&mut app, "natural redesign", Duration::from_secs(10), |a| {
        !a.designing()
    });
    assert_eq!(
        app.compare.verified_count(app.design_options.tuning_key()),
        1
    );

    // Now run `b` to verify the remaining 2 unverified methods (skipping already-verified Classic!).
    let t_b = Instant::now();
    press(&mut app, KeyCode::Char('b'));
    assert!(
        t_b.elapsed() < Duration::from_millis(50),
        "b key blocked UI thread for {:?}",
        t_b.elapsed()
    );
    assert_eq!(
        app.compare
            .verify_queue
            .as_ref()
            .expect("queue")
            .methods
            .len(),
        CorrectionMethod::ALL.len() - 1
    );
    tick_until(
        &mut app,
        "verify remaining 2",
        Duration::from_secs(60),
        |a| !a.compare.verifying(),
    );
    assert!(app.compare.error.is_none(), "{:?}", app.compare.error);
    assert_eq!(
        app.compare.verified_count(app.design_options.tuning_key()),
        CorrectionMethod::ALL.len()
    );
    assert!(
        sim.lock().expect("lock").eq.is_none(),
        "benchmark without an installed preset must restore the EQ host to empty"
    );

    let raw = app.compare.raw.as_ref().expect("raw score");
    assert!(raw.mono_lr_db.is_some());
    for &m in CorrectionMethod::ALL {
        let v = app
            .compare
            .verified_for(m, app.design_options.tuning_key())
            .expect("verified entry");
        assert!(
            v.score.rms_target_db[0] < raw.rms_target_db[0],
            "{}: L RMS {:.2} did not improve over raw {:.2}",
            v.score.label,
            v.score.rms_target_db[0],
            raw.rms_target_db[0]
        );
        assert!(v.score.mono_lr_db.is_some() && v.verify_both.is_some());
    }
    let summary_path = app
        .compare
        .summary_path
        .as_ref()
        .expect("summary file saved");
    let text = std::fs::read_to_string(summary_path).expect("read summary");
    assert!(text.contains("Mono L+R"), "missing Mono L+R:\n{text}");
    for &m in CorrectionMethod::ALL {
        assert!(text.contains(m.label()), "missing {}:\n{text}", m.label());
    }
    let screen = render(&app);
    assert!(
        screen.contains("Mono L+R") && screen.contains('█'),
        "expected solid verified bars and Mono L+R:\n{screen}"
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

    // Move to Raw, toggle Decay view, check aligned scale on a verified method, toggle back.
    press(&mut app, KeyCode::Char('0'));
    let raw_screen = render(&app);
    assert!(raw_screen.contains("Raw (no EQ)"), "{raw_screen}");
    press(&mut app, KeyCode::Char('d'));
    let decay_screen = render(&app);
    assert!(decay_screen.contains("bass decay"), "{decay_screen}");
    press(&mut app, KeyCode::Down);
    let eq_decay_screen = render(&app);
    assert!(
        eq_decay_screen.contains("same scale as raw"),
        "expected verified decay waterfall to match raw level:\n{eq_decay_screen}"
    );
    press(&mut app, KeyCode::Char('d'));

    // Audition the highlighted first method live (`l`), verify EQ host loaded it, toggle off with `l`.
    press(&mut app, KeyCode::Char('l'));
    assert!(sim.lock().expect("lock").eq.is_some());
    assert!(render(&app).contains("live"));
    press(&mut app, KeyCode::Char('l'));
    assert!(
        sim.lock().expect("lock").eq.is_none(),
        "second l press on same row must stop live listening"
    );

    // Pick 2 methods with Space; the screen names the presets `a` installs: the number after
    // the earlier install's, today's date, and each method's row, the highlighted one first.
    press(&mut app, KeyCode::Char(' '));
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Char(' '));
    let (number, date) = app.compare.next_preset.expect("next preset number");
    assert_eq!(number, 4);
    let date = date.format("%y%m%d");
    let two_regime = format!("CS-04-{date}-02-DeepModePEQ-Natural");
    let gentle = format!("CS-04-{date}-01-BalancedPEQ-Natural");
    let picked = format!("a installs {two_regime} (autoload) + {gentle}");
    let screen = render_size(&app, 200, 44);
    assert!(screen.contains(&picked), "{screen}");
    press(&mut app, KeyCode::Char('a'));
    assert!(app.compare.error.is_none(), "{:?}", app.compare.error);
    let applied_name = app
        .compare
        .applied()
        .expect("primary pick installed")
        .preset_name
        .clone();
    assert_eq!(applied_name, two_regime);
    assert_eq!(
        app.compare.extra_installed(),
        [(CorrectionMethod::Classic, gentle.clone())]
    );
    // The same picks again are already installed, and `a` says so without a second copy.
    let screen = render_size(&app, 200, 44);
    assert!(
        screen.contains(&format!("Already installed: \"{two_regime}\" (+ {gentle})")),
        "{screen}"
    );
    let presets = sim.lock().expect("lock").presets.clone();
    press(&mut app, KeyCode::Char('a'));
    assert_eq!(
        app.message.as_deref(),
        Some(
            format!("{two_regime} is already installed in EasyEffects. Nothing changed.").as_str()
        )
    );
    assert_eq!(sim.lock().expect("lock").presets, presets);
    // Other picks name the next install.
    press(&mut app, KeyCode::Char(' '));
    let screen = render_size(&app, 200, 44);
    assert!(
        screen.contains(&format!(
            "a installs CS-05-{date}-01-BalancedPEQ-Natural instead"
        )),
        "{screen}"
    );
    press(&mut app, KeyCode::Char(' '));

    // Reviewing that saved session opens directly on Compare and reloads all verified captures.
    let session_dir = app.session_dir().expect("session dir");
    let mut reviewed = App::new(Options {
        simulate: true,
        review: Some(session_dir),
        ..Options::default()
    });
    assert_eq!(reviewed.step, Step::Compare);
    tick_until(
        &mut reviewed,
        "saved verification reload on review",
        Duration::from_secs(20),
        |a| {
            !a.compare.loading_saved
                && a.compare.verified_count(a.design_options.tuning_key())
                    == CorrectionMethod::ALL.len()
        },
    );
    assert!(
        reviewed
            .compare
            .raw
            .as_ref()
            .and_then(|r| r.mono_lr_db)
            .is_some()
    );
    let reviewed_screen = render(&reviewed);
    assert!(reviewed_screen.contains("REVIEW") && reviewed_screen.contains('█'));

    // Re-verifying with `B` while a preset is installed and aborting mid-run with `s` restores
    // the installed preset AND preserves completed verified rows.
    let installed_name = app.compare.applied().expect("applied").preset_name.clone();
    let installed_eq = sim.lock().expect("lock").eq.clone().expect("installed eq");
    press(&mut app, KeyCode::Char('B'));
    assert!(app.compare.verifying());
    press(&mut app, KeyCode::Char('s'));
    assert!(!app.compare.verifying());
    assert!(app.compare.error.is_none(), "{:?}", app.compare.error);
    assert_eq!(
        app.compare.applied().expect("still applied").preset_name,
        installed_name
    );
    let restored_eq = sim.lock().expect("lock").eq.clone().expect("restored eq");
    assert_eq!(restored_eq.is_fir(), installed_eq.is_fir());
    assert_eq!(
        restored_eq.channels[0].len(),
        installed_eq.channels[0].len()
    );
    assert_eq!(
        app.compare.verified_count(app.design_options.tuning_key()),
        CorrectionMethod::ALL.len(),
        "stopping re-verification must not discard completed verified entries"
    );

    // `D` lists every preset CorrectSound added (this session's too) except the installed one,
    // which is loaded and loaded automatically, and asks; any key but `y` keeps them (and does
    // nothing else), `y` deletes them. The user's own presets and the installed EQ stay.
    let held = sim.lock().expect("lock").presets.clone();
    assert!(
        ["CS-Listen-", "CS-Verify-", "CS-Compare-"]
            .iter()
            .all(|kind| held.iter().any(|n| n.starts_with(kind))),
        "{held:?}"
    );
    let mut unused: Vec<String> = held
        .iter()
        .filter(|n| **n != two_regime && !users.contains(&n.as_str()))
        .cloned()
        .collect();
    unused.sort();
    assert!(unused.contains(&gentle) && earlier.iter().all(|n| unused.iter().any(|u| u == n)));
    press(&mut app, KeyCode::Char('D'));
    let asked = app.compare.delete_confirm.clone().expect("D asks first");
    assert_eq!(asked.deleted, unused);
    assert_eq!(asked.kept, std::slice::from_ref(&two_regime));
    for (cols, rows) in [(80, 24), (360, 68)] {
        let screen = render_size(&app, cols, rows);
        assert!(
            screen.contains("Delete CorrectSound's presets?")
                && screen.contains("y delete them")
                && screen.contains(&format!("{two_regime} stays")),
            "{screen}"
        );
    }
    assert!(render_size(&app, 360, 68).contains(&gentle));
    assert_eq!(
        sim.lock().expect("lock").presets,
        held,
        "asking deletes nothing"
    );
    let cursor = app.compare.cursor;
    press(&mut app, KeyCode::Down);
    assert!(app.compare.delete_confirm.is_none());
    assert_eq!(app.compare.cursor, cursor, "the answer does nothing else");
    assert_eq!(app.message.as_deref(), Some("Nothing was deleted."));
    assert_eq!(sim.lock().expect("lock").presets, held);
    press(&mut app, KeyCode::Char('D'));
    press(&mut app, KeyCode::Char('q'));
    assert!(!app.quit, "q answers the question instead of quitting");
    assert_eq!(sim.lock().expect("lock").presets, held);
    press(&mut app, KeyCode::Char('D'));
    press(&mut app, KeyCode::Char('y'));
    assert!(app.compare.delete_confirm.is_none());
    assert!(app.compare.error.is_none(), "{:?}", app.compare.error);
    let st = sim.lock().expect("lock");
    let mut left = st.presets.clone();
    left.sort();
    assert_eq!(left, [two_regime.as_str(), "CS-Rock", "Music"]);
    assert!(st.saved_presets.is_empty());
    assert!(st.eq.is_some(), "the installed EQ still plays");
    drop(st);
    assert!(app.compare.extra_installed().is_empty());
    assert!(app.compare.exported_presets.is_empty());
    assert_eq!(
        app.message,
        Some(format!(
            "Deleted {} presets from EasyEffects. {two_regime} stays: it is still in use.",
            unused.len()
        ))
    );
    // The next install follows the one that is left.
    assert_eq!(app.compare.next_preset.map(|(n, _)| n), Some(5));
}

#[test]
fn enter_guard_warns_before_quitting_uninstalled_and_no_host_degrades_to_export() {
    init_test_root();

    let mut app = App::new(Options {
        simulate: true,
        sim_config: Some(SimConfig {
            speed: 40.0,
            ..SimConfig::default()
        }),
        ..Options::default()
    });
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
    press(&mut app, KeyCode::Enter);
    tick_until(&mut app, "measure both", Duration::from_secs(20), |a| {
        a.measure.have_both()
    });
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.step, Step::Compare);

    // With an EQ host running and nothing installed yet, the first Enter warns rather than
    // quitting silently; a second Enter confirms quitting.
    press(&mut app, KeyCode::Enter);
    assert!(!app.quit);
    assert!(
        app.message
            .as_deref()
            .is_some_and(|m| m.contains("No EQ installed yet"))
    );

    // Simulate a platform with no EQ host (macOS / Windows / Linux without EasyEffects).
    app.devices.as_mut().expect("devices").eq_host = None;
    assert!(!app.can_apply());
    let screen = render(&app);
    assert!(
        screen.contains("no EQ host running") && screen.contains("e export all"),
        "{screen}"
    );
    // `a`, `l`, `v`, `b` fail gracefully with plain-English messages instead of panicking.
    for key in ['a', 'l', 'v', 'b'] {
        press(&mut app, KeyCode::Char(key));
        assert!(app.message.is_some(), "expected helpful message for {key}");
    }
    // `e` exports all 3 methods cleanly to disk even without an EQ host.
    press(&mut app, KeyCode::Char('e'));
    assert!(app.compare.error.is_none(), "{:?}", app.compare.error);
    assert!(app.compare.exported_presets.is_empty());
    let dir = app.compare.exported_dir.as_ref().expect("exported dir");
    for &m in CorrectionMethod::ALL {
        assert!(dir.join(m.slug()).join("report.txt").exists());
    }
    // Enter quits cleanly on the first press with no EQ host.
    press(&mut app, KeyCode::Enter);
    assert!(app.quit);
}
