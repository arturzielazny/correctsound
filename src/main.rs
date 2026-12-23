//! `correctsound`: measure speakers with a measurement mic and generate room-correction EQ.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use crossterm::event::{self, Event, KeyEventKind};

use correctsound::app::{App, Options, keys};
use correctsound::audio::Channel;
use correctsound::dsp::level::SplScale;
use correctsound::dsp::sweep::{IrWindow, Sweep, SweepAnalysis, SweepParams};
use correctsound::eq::export;
use correctsound::eq::target::DesignOptions;
use correctsound::insights;
use correctsound::session::{Session, read_wav};
use correctsound::ui::graphics::Graphics;
use correctsound::{analysis, cal, platform, restore};

/// Package version with the compilation timestamp injected by `build.rs`.
const VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (built ",
    env!("BUILD_TIMESTAMP"),
    ")"
);

/// Room correction with a miniDSP UMIK-1: PipeWire + EasyEffects on Linux.
///
/// Run without arguments for the step-by-step wizard.
#[derive(Debug, Parser)]
#[command(version = VERSION, about, long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    /// Run against a simulated room instead of real hardware.
    #[arg(long)]
    simulate: bool,
    /// Use this calibration file instead of downloading one.
    #[arg(long, value_name = "FILE")]
    cal_file: Option<PathBuf>,
    /// Use this input (its name, e.g. a PipeWire node name) instead of detecting a UMIK-1.
    #[arg(long, value_name = "NODE")]
    source: Option<String>,
    /// Preselect this output sink (node name).
    #[arg(long, value_name = "NODE")]
    sink: Option<String>,
    /// dB added to mic dBFS readings to get dB SPL (default: 124 − sensitivity factor).
    #[arg(long, value_name = "DB", allow_hyphen_values = true)]
    spl_offset: Option<f64>,
    /// Show it in this terminal instead of a window of its own (chosen by itself where no
    /// window can be opened: no display, no GPU, or a login over SSH).
    #[arg(long, global = true, conflicts_with = "window")]
    tty: bool,
    /// Show it in a window of its own, drawn on the GPU (the default), and fail instead of
    /// falling back to the terminal when it cannot be opened.
    #[arg(long, global = true)]
    window: bool,
}

/// Where the wizard is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Screen {
    Terminal,
    /// The window, or nothing: asked for with `--window`.
    Window,
    /// The window where one can be opened, else the terminal: the default.
    WindowOrTerminal,
}

impl Screen {
    fn chosen(cli: &Cli) -> Self {
        if cli.tty {
            Self::Terminal
        } else if cli.window {
            Self::Window
        } else if !cfg!(feature = "window") || over_ssh() {
            // A window would open on the computer in front of the user only by chance (X
            // forwarding), and slowly: the terminal they typed in is where they look.
            Self::Terminal
        } else {
            Self::WindowOrTerminal
        }
    }
}

/// True when run from a login over SSH (OpenSSH sets these on every system).
fn over_ssh() -> bool {
    ["SSH_CONNECTION", "SSH_TTY"]
        .iter()
        .any(|v| std::env::var_os(v).is_some())
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Show the mic, outputs and EasyEffects state that preflight sees.
    Devices,
    /// Manage EQ host presets, output assignments, and the Flat fallback preset.
    Presets,
    /// Print the room's sound level from the mic for a few seconds (plays nothing).
    Meter {
        /// How long to measure.
        #[arg(long, default_value_t = 5)]
        seconds: u64,
    },
    /// List saved sessions, newest first, numbered for `review`.
    Sessions,
    /// Open a saved session in the app: result, curiosities, apply. Nothing is measured.
    Review {
        /// Session directory or its number in `sessions` (default: the newest).
        session: Option<String>,
    },
    /// Redo the EQ design from a saved session with different options.
    Fit {
        /// Session directory (printed when the wizard exits).
        session: PathBuf,
        /// Target-curve preset: studio, natural (default), or warm.
        #[arg(long, default_value = "natural")]
        target: correctsound::eq::target::TargetPreset,
        /// Target slope in dB/octave (default: the target preset's slope).
        #[arg(long, allow_hyphen_values = true)]
        tilt: Option<f64>,
        /// Highest corrected frequency in Hz (default: each speaker's treble limit).
        #[arg(long)]
        high_limit: Option<f64>,
        /// Filters per channel, 1–20 (default: chosen per channel).
        #[arg(long)]
        filters: Option<usize>,
        /// Correction algorithm (default: balanced-peq).
        #[arg(long, default_value = "balanced-peq")]
        method: correctsound::eq::CorrectionMethod,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    if let Some(o) = cli.spl_offset
        && !o.is_finite()
    {
        bail!("--spl-offset must be a finite number");
    }
    let screen = Screen::chosen(&cli);
    match cli.command {
        Some(Command::Devices) => devices(),
        Some(Command::Presets) => wizard(
            Options {
                simulate: cli.simulate,
                sink: cli.sink,
                presets_only: true,
                ..Options::default()
            },
            screen,
        ),
        Some(Command::Sessions) => {
            sessions();
            Ok(())
        }
        Some(Command::Review { session }) => {
            let dir = pick_session(session.as_deref())?;
            wizard(
                Options {
                    cal_file: cli.cal_file,
                    review: Some(dir),
                    ..Options::default()
                },
                screen,
            )
        }
        Some(Command::Meter { seconds }) => meter(seconds, cli.cal_file.as_deref(), cli.spl_offset),
        Some(Command::Fit {
            session,
            target,
            tilt,
            high_limit,
            filters,
            method,
        }) => fit(
            &session,
            target,
            tilt.unwrap_or_else(|| target.default_tilt()),
            high_limit,
            filters,
            method,
            cli.cal_file.as_deref(),
        ),
        None => wizard(
            Options {
                simulate: cli.simulate,
                cal_file: cli.cal_file,
                source: cli.source,
                spl_offset: cli.spl_offset,
                sink: cli.sink,
                review: None,
                ..Options::default()
            },
            screen,
        ),
    }
}

/// Prints the saved sessions with a number for `review`.
fn sessions() {
    let list = Session::list();
    if list.is_empty() {
        println!("No saved sessions yet.");
        return;
    }
    for (i, (dir, info)) in list.iter().enumerate() {
        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        println!(
            "{:>3}  {name}  {} position{} per channel{}{}",
            i + 1,
            info.positions[0].max(info.positions[1]),
            if info.positions[0].max(info.positions[1]) == 1 {
                ""
            } else {
                "s"
            },
            if dir.join("CorrectSound.json").exists() {
                ", EQ saved"
            } else {
                ""
            },
            if info.simulated { ", simulated" } else { "" },
        );
    }
    println!("\ncorrectsound review N   opens one (no number: the newest)");
}

/// A session directory from a path, a number from `sessions`, or the newest.
fn pick_session(arg: Option<&str>) -> Result<PathBuf> {
    pick_session_from(arg, Session::list().into_iter().map(|(d, _)| d).collect())
}

fn pick_session_from(arg: Option<&str>, list: Vec<PathBuf>) -> Result<PathBuf> {
    if let Some(a) = arg {
        let path = PathBuf::from(a);
        if path.is_dir() {
            return Ok(path);
        }
        if let Ok(n) = a.parse::<usize>() {
            let index = n
                .checked_sub(1)
                .with_context(|| format!("no session number {n}; see correctsound sessions"))?;
            return list
                .into_iter()
                .nth(index)
                .with_context(|| format!("no session number {n}; see correctsound sessions"));
        }
        bail!("{a} is neither a session directory nor a number from correctsound sessions");
    }
    list.into_iter().next().context("no saved sessions yet")
}

fn wizard(options: Options, screen: Screen) -> Result<()> {
    #[cfg(not(feature = "window"))]
    if screen == Screen::Window {
        bail!(
            "this build has no window; build it with: cargo install --locked --path . --features window"
        );
    }
    // Restore the system on SIGTERM / SIGHUP / SIGINT (raw mode turns Ctrl-C into a key).
    let signalled = Arc::new(AtomicBool::new(false));
    #[cfg(unix)]
    let signals = [
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGHUP,
        signal_hook::consts::SIGINT,
    ];
    #[cfg(not(unix))]
    let signals = [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT];
    for sig in signals {
        signal_hook::flag::register(sig, Arc::clone(&signalled))
            .context("installing signal handler")?;
    }
    // Set once the terminal shows the wizard: the watchdog then also watches the terminal.
    let in_terminal = Arc::new(AtomicBool::new(false));
    spawn_watchdog(Arc::clone(&signalled), Arc::clone(&in_terminal));
    // Ours restores the system; ratatui's, added when the terminal starts, restores the
    // terminal first.
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore::run_all();
        previous(info);
    }));

    let mut app = App::new(options);
    // The window first, unless the terminal was chosen; why it could not be opened, when the
    // terminal is to stand in for it.
    #[cfg(feature = "window")]
    let (in_window, fell_back) = if screen == Screen::Terminal {
        (Ok(()), None)
    } else {
        match correctsound::ui::window::run(&mut app, Arc::clone(&signalled)) {
            Err(e)
                if screen == Screen::WindowOrTerminal
                    && e.is::<correctsound::ui::window::Unavailable>() =>
            {
                (Ok(()), Some(format!("{e:#}")))
            }
            ran => (ran, None),
        }
    };
    #[cfg(not(feature = "window"))]
    let (in_window, fell_back): (Result<()>, Option<String>) = (Ok(()), None);
    let terminal = screen == Screen::Terminal || fell_back.is_some();
    let result = if terminal {
        in_terminal.store(true, Ordering::Relaxed);
        in_the_terminal(&mut app, &signalled)
    } else {
        in_window
    };
    let summary = app.exit_summary();
    // Dropping the app stops any audio and lets a change under way finish registering its
    // undo, so the list is read after it.
    drop(app);
    let undo = restore::pending();
    restore::run_all();
    if terminal {
        ratatui::restore();
    }
    if let Some(why) = fell_back {
        println!("No window could be opened, so the terminal showed it (--tty does so at once).");
        println!("The window's error: {why}");
    }
    if !undo.is_empty() {
        println!("CorrectSound put back what it changed on your system:");
        for what in &undo {
            println!("  • {what}");
        }
    }
    for line in summary {
        println!("{line}");
    }
    result
}

/// Runs the app in this terminal until it quits or `signalled` is set.
fn in_the_terminal(app: &mut App, signalled: &AtomicBool) -> Result<()> {
    let mut terminal = ratatui::init();
    // Charts as images where the terminal can show them (asks the terminal, in raw mode,
    // before the loop below starts reading keys).
    let mut gfx = Graphics::detect();
    while !app.quit && !signalled.load(Ordering::Relaxed) {
        gfx.refresh_cell_size();
        gfx.begin_frame();
        terminal.draw(|f| correctsound::ui::draw(f, app, &mut gfx))?;
        // Every key already waiting is handled before the next frame: a quick run of
        // presses is drawn once, at the end, instead of one frame behind the other.
        let mut wait = Duration::from_millis(50);
        while !app.quit && event::poll(wait)? {
            if let Event::Key(key) = event::read()?
                && key.kind == KeyEventKind::Press
                && let Some(key) = app_key(key)
            {
                app.handle_key(key);
            }
            wait = Duration::ZERO;
        }
        app.tick();
    }
    Ok(())
}

/// The terminal's key as the app's; `None` for keys the app has no use for.
fn app_key(key: event::KeyEvent) -> Option<keys::KeyEvent> {
    use event::KeyCode as Term;
    use keys::{KeyCode, KeyModifiers};
    let code = match key.code {
        Term::Char(c) => KeyCode::Char(c),
        Term::Enter => KeyCode::Enter,
        Term::Esc => KeyCode::Esc,
        Term::Tab => KeyCode::Tab,
        Term::BackTab => KeyCode::BackTab,
        Term::Backspace => KeyCode::Backspace,
        Term::Delete => KeyCode::Delete,
        Term::Up => KeyCode::Up,
        Term::Down => KeyCode::Down,
        Term::Left => KeyCode::Left,
        Term::Right => KeyCode::Right,
        Term::PageUp => KeyCode::PageUp,
        Term::PageDown => KeyCode::PageDown,
        Term::Home => KeyCode::Home,
        Term::End => KeyCode::End,
        _ => return None,
    };
    let mut modifiers = KeyModifiers::NONE;
    for (term, app) in [
        (event::KeyModifiers::SHIFT, KeyModifiers::SHIFT),
        (event::KeyModifiers::CONTROL, KeyModifiers::CONTROL),
        (event::KeyModifiers::ALT, KeyModifiers::ALT),
    ] {
        if key.modifiers.contains(term) {
            modifiers |= app;
        }
    }
    Some(keys::KeyEvent::new(code, modifiers))
}

/// How often the watchdog looks at the terminal and the signal flag.
const WATCHDOG_PERIOD: Duration = Duration::from_millis(200);
/// After a signal, how long the main loop gets to exit on its own (it prints the session).
const SIGNAL_GRACE: Duration = Duration::from_secs(1);
/// Maximum time the watchdog waits for an in-flight restoration before exiting anyway.
const WATCHDOG_RESTORE_WAIT: Duration = Duration::from_secs(6);

/// Ends the program, restoring the system first, when its terminal goes away or a signal
/// is not acted on. Without it a closed terminal left the wizard spinning at full CPU with
/// the system unrestored: crossterm's `event::read` retries the dead terminal's
/// end-of-input forever, so the main loop never got to check the signal flag. A window
/// needs no terminal (it may have been opened from an app launcher): only signals count.
fn spawn_watchdog(signalled: Arc<AtomicBool>, in_terminal: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let mut signal_seen: Option<std::time::Instant> = None;
        loop {
            std::thread::sleep(WATCHDOG_PERIOD);
            let terminal = in_terminal.load(Ordering::Relaxed);
            let terminal_gone = terminal && terminal_gone();
            if !terminal_gone {
                if !signalled.load(Ordering::Relaxed) {
                    continue;
                }
                let since = *signal_seen.get_or_insert_with(std::time::Instant::now);
                if since.elapsed() < SIGNAL_GRACE {
                    continue;
                }
            }
            let _ = restore::run_all_within(WATCHDOG_RESTORE_WAIT);
            if !terminal_gone && terminal {
                ratatui::restore();
            }
            // Children (pw-cat) end on their own: playback at the end of its input, capture
            // on its next write to the closed pipe.
            std::process::exit(1);
        }
    });
}

/// True once the controlling terminal has gone away (its window was closed).
#[cfg(unix)]
fn terminal_gone() -> bool {
    // Opening the controlling terminal fails once it has hung up.
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .is_err()
}

/// True once the controlling terminal has gone away. Without a cheap check on this
/// platform, a closed console ends the process through the signal handlers instead.
#[cfg(not(unix))]
fn terminal_gone() -> bool {
    false
}

fn devices() -> Result<()> {
    let mut sys = platform::native();
    println!("Platform: {}", sys.name());
    let missing = sys.missing();
    if !missing.is_empty() {
        println!("Missing: {}", missing.join(", "));
    }
    let d = sys.devices()?;
    match &d.mic {
        Some(m) => {
            let gain = sys.input_gain(m)?;
            println!("Mic:      {} ({})", m.description, m.name);
            for s in &gain.settings {
                println!(
                    "          {} {}{}",
                    s.label,
                    s.value,
                    if s.at_unity { "" } else { "  (not unity)" }
                );
            }
        }
        None => println!("Mic:      no UMIK-1 found"),
    }
    println!("Outputs:");
    for s in &d.sinks {
        let mark = if d.preferred_sink.as_deref() == Some(s.name.as_str()) {
            "*"
        } else {
            " "
        };
        let vol = sys
            .output_volume(s)
            .map_or("?".to_owned(), |v| format!("{v:.2}"));
        println!(
            "  {mark} {} [{}] volume {vol}\n      {}",
            s.description,
            if s.stereo { "stereo" } else { "mono" },
            s.name
        );
    }
    match (&d.eq_host, sys.eq_bypass()?) {
        (Some(h), Some(b)) => println!(
            "{}: running, global bypass {}",
            h.name,
            if b { "ON" } else { "off" }
        ),
        (Some(h), None) => println!("{}: not running", h.name),
        (None, _) => println!("EQ host: none supported on this platform"),
    }
    if !d.other_streams.is_empty() {
        println!("Other output streams: {}", d.other_streams.join(", "));
    }
    Ok(())
}

fn meter(seconds: u64, cal_file: Option<&std::path::Path>, spl_offset: Option<f64>) -> Result<()> {
    use correctsound::audio::{Program, Route, Source};
    use correctsound::dsp::level::{LevelMeter, rms_dbfs};
    let mut sys = platform::native();
    let d = sys.devices()?;
    let mic = d.mic.context("no UMIK-1 found")?;
    let sens = match cal_file {
        Some(p) => cal::load(p)?.sens_factor,
        None => {
            println!("(no --cal-file: assuming sensitivity factor 0 dB)");
            0.0
        }
    };
    let scale = spl_offset.map_or_else(
        || SplScale::from_sens_factor(sens),
        |o| SplScale { offset_db: o },
    );
    let sink = d.sinks.first().cloned().context("no output device found")?;
    let mut audio = sys.audio(&mic, &sink);
    let stream = audio.start(
        Source::new(Program::Silence, Channel::Left),
        Route::Hardware,
    )?;
    let mut meter = LevelMeter::standard(correctsound::dsp::SAMPLE_RATE);
    let mut total = 0usize;
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_secs(seconds) {
        std::thread::sleep(Duration::from_millis(500));
        let block = stream.drain();
        total += block.len();
        meter.push(&block);
        if let Some(db) = meter.dbfs() {
            println!(
                "{:5.1} s  {:6.1} dB SPL  (last 0.5 s: {:6.1} dBFS)",
                start.elapsed().as_secs_f64(),
                scale.spl(db),
                rms_dbfs(&block)
            );
        }
    }
    let rate = total as f64 / start.elapsed().as_secs_f64();
    println!("Captured {total} samples ≈ {rate:.0} samples/s");
    Ok(())
}

fn fit(
    dir: &std::path::Path,
    target_preset: correctsound::eq::target::TargetPreset,
    tilt: f64,
    high_limit: Option<f64>,
    filters: Option<usize>,
    method: correctsound::eq::CorrectionMethod,
    cal_override: Option<&std::path::Path>,
) -> Result<()> {
    if filters.is_some_and(|n| !(1..=20).contains(&n)) {
        bail!("--filters must be between 1 and 20");
    }
    if !tilt.is_finite() {
        bail!("--tilt must be a finite number");
    }
    if let Some(h) = high_limit
        && (!h.is_finite() || !(correctsound::eq::target::CUT_FLOOR_HZ..=20_000.0).contains(&h))
    {
        bail!(
            "--high-limit must be between {:.0} and 20000 Hz",
            correctsound::eq::target::CUT_FLOOR_HZ
        );
    }
    let session = Session::open(dir);
    let info = session.load_info()?;
    let cal = match (cal_override, &info.calibration_file) {
        (Some(p), _) => cal::load(p)?,
        (None, Some(p)) => cal::load(p)?,
        (None, None) if info.simulated => {
            correctsound::audio::sim::SimConfig::default().calibration()
        }
        (None, None) => bail!("the session has no calibration file; pass --cal-file"),
    };
    let scale = SplScale {
        offset_db: info.spl_offset_db,
    };
    let sweep = Sweep::new(SweepParams::default());
    let measured = Channel::BOTH.map(|c| -> Result<(analysis::Responses, Vec<SweepAnalysis>)> {
        let mut positions = Vec::new();
        for p in 0..info.positions[c.index()] {
            let rec = read_wav(&session.capture_path(c, p))?;
            positions.push(
                SweepAnalysis::analyze(&sweep, &rec, IrWindow::default())
                    .with_context(|| format!("{} position {}", c.name(), p + 1))?,
            );
        }
        if positions.is_empty() {
            bail!("no {} measurements in the session", c.name());
        }
        let r = analysis::responses(&positions, &cal, scale, info.sweep_dbfs);
        Ok((r, positions))
    });
    let [l, r] = measured;
    let ((l, l_runs), (r, r_runs)) = (l?, r?);
    let options = DesignOptions {
        target_preset,
        tilt_db_per_oct: tilt,
        high_limit_hz: high_limit,
        max_filters: filters,
        method,
    };
    let d = correctsound::eq::design_with_context(&correctsound::eq::DesignContext {
        responses: [&l, &r],
        analyses: [&l_runs, &r_runs],
        options: &options,
    });
    let suffix = format!(
        "tilt{tilt:+.2}_hi{}_n{}",
        high_limit.map_or_else(|| "auto".to_owned(), |h| format!("{h:.0}")),
        filters.map_or_else(|| "auto".to_owned(), |n| n.to_string())
    );
    if let Some(stereo) = d.eq.exported_fir_samples() {
        let stem = format!("CorrectSound-{suffix}");
        correctsound::session::write_stereo_wav(&dir.join(format!("{stem}.irs")), &stereo)?;
        session.write(
            &format!("{stem}.json"),
            &serde_json::to_string_pretty(&export::easyeffects_convolver_preset(&stem))?,
        )?;
    } else {
        session.write(&format!("left-{suffix}.txt"), &export::apo_text(&d.eq, 0))?;
        session.write(&format!("right-{suffix}.txt"), &export::apo_text(&d.eq, 1))?;
        session.write(
            &format!("CorrectSound-{suffix}.json"),
            &serde_json::to_string_pretty(&export::easyeffects_preset(&d.eq))?,
        )?;
    }
    let curiosities = insights::insights(&insights::Inputs {
        responses: [&l, &r],
        analyses: [&l_runs, &r_runs],
        design: &d,
        ambient_spl: info.ambient_spl,
        level_spl: info.room_noise_spl.as_ref().and(info.level_spl),
        needed_spl: info
            .room_noise_spl
            .as_ref()
            .and(info.needed_spl.or(info.level_spl)),
        bass_noise_spl: info.room_noise_spl.as_ref().and_then(|n| n.get(1).copied()),
    });
    let report = format!(
        "{}\n{}",
        export::report(&d, &format!("CorrectSound refit of {}", dir.display())),
        insights::text(&curiosities)
    );
    session.write(&format!("report-{suffix}.txt"), &report)?;
    println!("{report}");
    if d.eq.is_fir() {
        println!(
            "Wrote CorrectSound-{suffix}.irs and CorrectSound-{suffix}.json in {} \
             (copy the .irs file into EasyEffects' irs/ folder before loading the preset).",
            dir.display()
        );
    } else {
        println!(
            "Wrote left-/right-{suffix}.txt and CorrectSound-{suffix}.json in {}",
            dir.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_session_rejects_zero_and_selects_one_based_index() {
        let list = vec![
            PathBuf::from("/sessions/new"),
            PathBuf::from("/sessions/old"),
        ];
        assert!(pick_session_from(Some("0"), list.clone()).is_err());
        assert_eq!(
            pick_session_from(Some("1"), list.clone()).expect("first"),
            PathBuf::from("/sessions/new")
        );
        assert_eq!(
            pick_session_from(Some("2"), list.clone()).expect("second"),
            PathBuf::from("/sessions/old")
        );
        assert!(pick_session_from(Some("3"), list.clone()).is_err());
        assert_eq!(
            pick_session_from(None, list).expect("newest"),
            PathBuf::from("/sessions/new")
        );
        assert!(pick_session_from(None, Vec::new()).is_err());
    }

    #[test]
    fn version_includes_pkg_version_and_build_timestamp() {
        assert!(VERSION.starts_with(env!("CARGO_PKG_VERSION")));
        assert!(
            VERSION.contains(" (built ") && VERSION.ends_with(" UTC)"),
            "unexpected VERSION format: {VERSION}"
        );
    }
}
