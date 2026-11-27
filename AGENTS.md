# Notes for AI coding agents (and the people driving them)

CorrectSound measures speakers with a measurement mic and designs room-correction EQ. It
is meant to be extended by others. Read this file before
changing anything, then README.md, CONTRIBUTING.md and IDEAS.md.

## The one rule for ports: extend, don't rewrite

There is **one** CorrectSound for every operating system and distribution. A port adds a
platform; it never turns the app into a version that only works on yours.

- Do not delete, stub out or "simplify away" another platform's code, and do not change
  how Linux behaves to make your platform easier.
- Do not copy the app into an OS-specific fork inside the repository, and do not replace
  shared code with OS-specific code. If shared code needs something new from the OS, add
  a neutral method to the platform interface (below) and implement it everywhere.
- CI builds, lints and tests every change on Linux, macOS and Windows. A pull request that
  breaks any of them, or the simulator, cannot be merged.

## How the code is laid out

```text
src/platform/          the only place that knows about the operating system
  mod.rs               System trait, neutral types (Device, Devices, InputGain, EqHost,
                       Routing, Applied), native() which picks the platform, Unsupported
  linux/               PipeWire (pw-cat, pw-dump, wpctl), ALSA (amixer), EasyEffects
  sim.rs               the simulated platform: tests and --simulate, on every OS
src/audio/             AudioBackend trait (play a Source, record the mic), the room simulator
                       (sim.rs), and a real room for it (scene.rs: the room model's standing
                       waves and the walls' reflections, from where the speakers and mic are)
src/dsp, src/eq        signal processing and EQ design: pure Rust, no I/O
src/analysis.rs, src/insights.rs, src/cal.rs, src/session.rs
src/app/               the wizard's state machine: mod.rs holds the App, the steps and the
                       key dispatch; each step has a file of its own (setup, level, measure,
                       result, save; placement and room for those
                       screens) with its state, its keys and its background work
src/ui/                drawing (ratatui; charts as images or braille): mod.rs the frame,
                       header, footer and key hints; a file per screen, named as in src/app/
                       ui/cells.rs turns ratatui's cells into rectangles and runs of text
                       for the window and the web page
src/ui/window/         the window (the default; cargo feature `window`): the same screens drawn on
                       the GPU with vello; ratatui's cells become a scene (grid.rs), keys
                       become the app's keys (keys.rs)
src/app/keys.rs        the app's own keys: the terminal, the window and the web page convert theirs
src/background.rs      work beside the screen: threads, or between frames in a web page
src/files.rs           the app's files: on disk, or in memory in a web page
src/restore.rs         undo steps run on exit, errors, panics and signals
src/paths.rs           where files go (XDG layout under the home directory, every OS)
web/                   the web page (docs/try/): the library in WebAssembly against the
                       simulator, drawn on a canvas; see web/README.md
```

Everything outside `src/platform/` must stay OS-neutral: no `#[cfg(target_os)]`, no names
of OS tools or settings, no fields that only mean something on one OS. The only
exceptions are small, documented ones in `src/main.rs` (signals, detecting a closed
terminal), `src/ui/raster.rs` (font locations) and the window's app id for window managers
(`src/ui/window/mod.rs`); keep them that small. A web page is the other exception: it has no
threads, files, terminal or downloads, and `#[cfg(target_family = "wasm")]` picks the
browser's way in `src/background.rs`, `src/files.rs`, `src/cal.rs` (downloads) and
`src/ui/graphics.rs` (no terminal images). Use `background::spawn` and `background::map`
instead of `std::thread`, and `crate::files` instead of `std::fs` for the app's own files, or
the web page breaks: CI builds it.

The two interfaces a platform implements:

- `platform::System`: list the mic and outputs, read and set the mic's input gain and the
  output volume, find and control the EQ host (the program that applies the EQ to all
  playback: EasyEffects on Linux), check where playback is going, install the EQ, and roll
  the EQ host back to how it was before (`undo_eq`).
- `audio::AudioBackend`: play a `Source` on one channel of the chosen output at 48 kHz
  while recording the mic, directly (`Route::Hardware`) or through the EQ host
  (`Route::ThroughEq`, for verification).

Words the user sees about the OS come from the platform too: `GainSetting` labels,
`EqHost::name`, `System::input_gain_help`, `Routing::Wrong` messages.

## Implementation notes worth knowing

- On Linux, audio runs through `pw-cat` subprocesses instead of the `pipewire` crate. Both
  streams set `node.dont-move`; without it, EasyEffects re-routes any new output stream into
  its own sink, and the measurement would include the existing EQ. The playback stream's links
  are checked during every sweep, and the sweep is abandoned if it reaches anything except the
  chosen output (and for `Route::ThroughEq`, EasyEffects' own downstream link to the chosen
  hardware sink is checked too, catching cases where EasyEffects forwards to laptop speakers).
- The UMIK-1's 0° calibration URL is `…/umikcal/umik.php/<serial>.txt` (not `umik00.php`); an
  unknown serial returns HTTP 200 with an HTML error, which is detected.
- SPL = dBFS + 124 − sensitivity factor (matches REW on a current UMIK-1). Older 18 dB-gain
  mics are marked approximate. The EQ only depends on the response's shape, not this constant.
- Filters use EasyEffects' `APO (DR)` bell mode, the RBJ cookbook filter the fitter models, so
  the prediction matches what EasyEffects does.

## Adding a platform

1. Read `src/platform/mod.rs`, `src/platform/linux/` and `src/platform/sim.rs`.
2. Add `src/platform/<os>/mod.rs` with a type implementing `System`, and an
   `AudioBackend`. Select it in `platform::native()` with `#[cfg(target_os = "<os>")]`,
   and gate the module the same way. Put OS-only dependencies under
   `[target.'cfg(target_os = "<os>")'.dependencies]` in Cargo.toml.
3. Register an undo step with `restore::register` (a closure) or
   `restore::register_command` before every change you make to the system.
4. Where your OS lacks something, degrade instead of failing: no EQ host means
   `eq_host: None` (the user still gets the EQ files); no way to reroute playback means
   `check_routing` answers `Routing::Ok`.
5. Test what can be tested without hardware: parse captured output of your OS's tools
   from files in `tests/data/` (scrubbed of host names, user names and serials), like
   `platform/linux/pipewire.rs` does with `pw-dump.json`.
6. Document it: a section in README.md (requirements, what works, what doesn't), and the
   install notes on the website (`docs/index.html`).
7. One platform per pull request. Say which hardware you tested on, or that you only ran
   the simulator.

## Write for many systems, not just yours

- Use the OS's standard interfaces (PipeWire, CoreAudio, WASAPI) rather than one
  desktop's or one distribution's tools. Detect what is installed (`System::missing`)
  instead of assuming it, and name the missing package in plain words.
- Linux is many distributions. Do not hard-code Arch package names, Omarchy paths or a
  particular desktop; anything like that must be optional with a fallback, as the
  Omarchy theme colours are (`src/ui/theme.rs`).
- Terminals differ: charts are images where the terminal supports the kitty or sixel
  protocol and braille elsewhere. Do not make the app depend on one terminal.
- Keep files where `src/paths.rs` puts them, so sessions look the same everywhere.

## Safety rules (for agents with a terminal)

- Never play sound on real speakers without asking the person first and waiting for the
  answer. Develop and test against the simulator (`--simulate`, `src/audio/sim.rs`).
- Back up another program's settings before overwriting them, and restore whatever you
  change when the app exits.
- Never commit personal data: real calibration files (they carry the mic's serial),
  unscrubbed device dumps (host and user names), recordings of a room, anything in
  `private/`.
- Avoid invoking the `easyeffects` binary directly from agent shell commands when reading
  `~/.config/easyeffects/db/easyeffectsrc` or `pw-dump` will answer the question. EasyEffects 8
  initialises Qt's `QApplication` before parsing flags (even `--help`, `-a`, `-b`), so running
  it without a display socket (including inside a display-less sandbox, or if an approval/safety
  probe runs `easyeffects --help` in the sandbox) aborts with `SIGABRT` and triggers a core
  dump / crash notification. If you must run `easyeffects` headless, pass
  `QT_QPA_PLATFORM=offscreen`.

## Before you finish

```sh
cargo fmt --all
cargo clippy --all-targets -- -D warnings
cargo test
```

Add tests for new behaviour, preferably end to end against the simulator like
`tests/pipeline.rs`, `tests/wizard.rs` and `tests/scenarios.rs`. A bug found in real use
gets a scenario that fails without the fix: the simulator can unplug the mic, add outputs,
move the mic between positions and put the speakers in a room of known size
(`SimConfig::living_room`, `SimState`). If a screen changed, regenerate the website's
screenshots: `cargo run --release --example screenshots -- docs/img` (needs fontconfig).

The app must answer at once. `tests/performance.rs` reviews a simulated measurement on a
5K-monitor-sized terminal and fails when a key waits for heavy work, a frame sends
uncompressed images, a run of keys is worked out once per key, or drawing slows down (its
drawing budgets are measured against a yardstick on the machine running it). Heavy work
(designing the EQ, guessing the room) runs in the background or once per frame, never on
the key; work that repeats per pixel or per cell stays out of loops. Run it with
`-- --nocapture` to see the times. The window has its own, `tests/window.rs`
(`cargo test --test window`); charts draw through `Canvas`, so they work
in the terminal, the window and the web page alike. After changing what the app shows,
rebuild the web page (`./web/build.sh`, web/README.md) so the one on the website is current.

## Releasing

Users install ready-made binaries (`docs/install.sh`, the website's one-line install), so a
release is what reaches them. **A release is made only when the maintainer asks for one, or
agrees to one an agent suggested** — never on an agent's own initiative. Suggest one when
something users would want is ready, and say what it would contain. Keep in mind that a push
changing `docs/` goes live on the website at once (GitHub Pages, the web version in
`docs/try/` included), so the site can run ahead of the downloads until the next release.
The minor version is for new features, the patch version for fixes only. The version
changes only for a release, in its last commit before the push, never while the work is
under way. To release: raise `version` in Cargo.toml (and web/Cargo.toml), rebuild the web
page, add the changes to "Recent changes" in `docs/index.html` with "Version X.Y.Z", commit,
push, wait for CI to pass on that commit, then tag and push the tag (`git tag v0.4.1 && git
push origin v0.4.1`). `.github/workflows/release.yml` builds Linux (x86_64, ARM), macOS
(Apple silicon, Intel) and Windows binaries, with the window, and publishes them as the
latest release.

Code style: each file starts with a comment saying what it is for; messages to the user
are plain sentences; errors in user input are reported, never `panic!`ed.
