//! Step 5: writing the EQ files, applying them in the EQ host, and verifying through it.

use std::path::{Path, PathBuf};

use anyhow::Result;

use super::keys::KeyCode;
use super::{
    App, BatchKind, BenchmarkEntry, BenchmarkState, CompareChart, InstallState, LoadedBenchmark,
    Purpose, SaveState, Step, VerifyResult,
};
use crate::analysis::Responses;
use crate::audio::Channel;
use crate::eq::compare::{
    evaluate_raw, evaluate_verified, pick_winners, raw_loudness_match_preamp_db, summary_text,
};
use crate::eq::fit::Design;
use crate::eq::{CorrectionMethod, export};
use crate::platform::Applied;

impl App {
    pub(super) fn write_outputs(&mut self) {
        let same_gen = self.save.generation == self.measure.generation;
        let preserved_benchmark = if same_gen
            && matches!(
                self.save.benchmark,
                BenchmarkState::Done { .. } | BenchmarkState::LoadingSaved
            ) {
            std::mem::take(&mut self.save.benchmark)
        } else {
            BenchmarkState::Idle
        };
        self.save = SaveState {
            generation: self.measure.generation,
            benchmark: preserved_benchmark,
            ..SaveState::default()
        };
        let Some(design) = self.design.clone() else {
            return;
        };
        self.write_design_files(&design);
    }

    /// True when the apply step is available.
    #[must_use]
    pub fn can_apply(&self) -> bool {
        self.eq_host_running() && self.design.is_some()
    }

    /// What to tell the user on the way out, a sentence a line: where the measurement is
    /// saved and how to open it again, and whether the EQ stays installed. Nothing for a
    /// session that was only reviewed and left as it was.
    #[must_use]
    pub fn exit_summary(&self) -> Vec<String> {
        let mut lines = Vec::new();
        let host = self.eq_host_name();
        match &self.save.install {
            InstallState::Installed { applied: a, .. } => {
                let auto = match &a.autoload {
                    Some(output) => format!(", and loads it by itself for {output}"),
                    None => String::new(),
                };
                let extras = if self.save.extra_installed.is_empty() {
                    String::new()
                } else {
                    format!(" Also saved: {}.", self.save.extra_installed.join(", "))
                };
                lines.push(format!(
                    "The EQ stays installed: {host} has the preset {} loaded{auto}.{extras} Your \
                     previous {host} settings are backed up in {}.",
                    a.preset_name,
                    a.backup_dir.display()
                ));
            }
            InstallState::RolledBack(_) => {
                lines.push(format!("{host} is as it was before you installed the EQ."));
            }
            InstallState::NotInstalled => {}
        }
        if !self.reviewing()
            && let Some(dir) = self.session_dir()
        {
            lines.push(format!(
                "Your measurement is saved in {}. `correctsound review` opens it again, and \
                 `correctsound sessions` lists all of them.",
                dir.display()
            ));
        }
        lines
    }

    /// True when the platform's EQ host (EasyEffects on Linux) is running.
    #[must_use]
    pub fn eq_host_running(&self) -> bool {
        self.devices
            .as_ref()
            .and_then(|d| d.eq_host.as_ref())
            .is_some_and(|h| h.running)
    }

    /// The EQ host's name, for messages: "EasyEffects".
    #[must_use]
    pub fn eq_host_name(&self) -> &str {
        self.devices
            .as_ref()
            .and_then(|d| d.eq_host.as_ref())
            .map_or("the EQ host", |h| h.name.as_str())
    }

    pub(super) fn key_save(&mut self, code: KeyCode) {
        if self.measure.running() {
            if code == KeyCode::Char('s') {
                self.measure.cancel();
                self.abort_benchmark_if_running();
            }
            return;
        }
        if self.batch_designing() {
            if code == KeyCode::Char('s') {
                self.batch_job = None;
            }
            return;
        }
        if self.save.benchmark.is_done() && self.key_compare(code) {
            return;
        }
        match code {
            KeyCode::Tab => self.show_next_channels(),
            KeyCode::Char('a') if self.can_apply() && self.save.applied().is_none() => self.apply(),
            KeyCode::Char('p') if self.can_apply() => self.export_comparison_presets(),
            KeyCode::Char('p') => {
                self.message = Some(format!(
                    "{} is not running; cannot export comparison presets.",
                    self.eq_host_name()
                ));
            }
            KeyCode::Char('b') if self.can_apply() => self.start_benchmark(),
            KeyCode::Char('b') => {
                self.message = Some(format!(
                    "Benchmarking measures through {}, which is not running.",
                    self.eq_host_name()
                ));
            }
            KeyCode::Char('u') if self.save.applied().is_some() => self.roll_back(),
            KeyCode::Char('u') => {
                self.message = Some(format!(
                    "Nothing to roll back: {} is as it was.",
                    self.eq_host_name()
                ));
            }
            KeyCode::Char('v') if self.reviewing() => {
                self.message = Some(
                    "Verifying plays sweeps and records them; start a new run (correctsound) \
                     or press b to benchmark all methods with the mic."
                        .into(),
                );
            }
            KeyCode::Char('v') if self.save.applied().is_some() => {
                // The simulated mic goes back to the first position, as the screen asks.
                if let Some(state) = self.sim_state() {
                    state.lock().expect("sim state lock poisoned").mic_position = 0;
                }
                self.start_sweeps(Purpose::Verify);
            }
            KeyCode::Char('v') => {
                let host = self.eq_host_name();
                self.message = Some(if self.can_apply() {
                    format!(
                        "Verify measures again through {host} with the new EQ in it, so it comes \
                         after applying: press a first."
                    )
                } else {
                    format!("Verify measures through {host}, which is not running.")
                });
            }
            KeyCode::Enter => {
                self.restore_audition_if_active();
                self.quit = true;
            }
            _ => {}
        }
    }

    /// Handles interactive Compare & Audition keys when [`BenchmarkState::Done`] is active.
    /// Returns `true` when the key was handled.
    fn key_compare(&mut self, code: KeyCode) -> bool {
        match code {
            KeyCode::Up | KeyCode::Char('k') => {
                if let BenchmarkState::Done { cursor, .. } = &mut self.save.benchmark {
                    *cursor = cursor.saturating_sub(1);
                }
                true
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let BenchmarkState::Done {
                    cursor, entries, ..
                } = &mut self.save.benchmark
                {
                    *cursor = (*cursor + 1).min(entries.len());
                }
                true
            }
            KeyCode::Char(' ') => {
                if let BenchmarkState::Done {
                    cursor, selected, ..
                } = &mut self.save.benchmark
                    && *cursor >= 1
                    && let Some(slot) = selected.get_mut(*cursor - 1)
                {
                    *slot = !*slot;
                }
                true
            }
            KeyCode::Char('d') => {
                if let BenchmarkState::Done { chart, .. } = &mut self.save.benchmark {
                    *chart = match *chart {
                        CompareChart::Response => CompareChart::Decay,
                        CompareChart::Decay => CompareChart::Response,
                    };
                }
                true
            }
            KeyCode::Tab => {
                let has_mono = self.measure.both.is_some()
                    || match &self.save.benchmark {
                        BenchmarkState::Done { entries, .. } => {
                            entries.iter().any(|e| e.verify_both.is_some())
                        }
                        _ => false,
                    };
                if has_mono
                    && let BenchmarkState::Done { mono_lr_view, .. } = &mut self.save.benchmark
                {
                    if *mono_lr_view {
                        *mono_lr_view = false;
                        self.shown = super::Shown::Both;
                    } else if self.shown == super::Shown::Right {
                        *mono_lr_view = true;
                    } else {
                        self.shown = self.shown.next();
                    }
                    return true;
                }
                false
            }
            KeyCode::Char('l') => {
                if self.can_apply() {
                    self.audition_highlighted();
                } else {
                    self.message = Some(format!(
                        "{} is not running; cannot audition presets live.",
                        self.eq_host_name()
                    ));
                }
                true
            }
            KeyCode::Char('a') => {
                if self.can_apply() {
                    self.install_benchmark_selection();
                } else {
                    self.message = Some(format!(
                        "{} is not running; cannot install presets.",
                        self.eq_host_name()
                    ));
                }
                true
            }
            KeyCode::Char('u')
                if self.save.applied().is_none() && self.save.audition_applied.is_some() =>
            {
                self.restore_audition_if_active();
                self.message = Some(format!(
                    "Stopped live audition; {} is back to how it was.",
                    self.eq_host_name()
                ));
                true
            }
            KeyCode::Char('b') if self.can_apply() => {
                self.restore_audition_if_active();
                self.start_benchmark();
                true
            }
            _ => false,
        }
    }

    /// Loads the currently highlighted Compare row (loudness-matched, including Raw) into the
    /// EQ host temporarily for live A/B listening without touching autoload.
    fn audition_highlighted(&mut self) {
        let (cursor, eq, name) = match &self.save.benchmark {
            BenchmarkState::Done {
                cursor,
                raw_preamp_db,
                entries,
                ..
            } => {
                if *cursor == 0 {
                    let flat = crate::eq::EqSet {
                        preamp_db: *raw_preamp_db,
                        trim_db: [0.0, 0.0],
                        channels: [Vec::new(), Vec::new()],
                        fir: None,
                    };
                    (0usize, flat, "CoSo-Try-raw".to_owned())
                } else if let Some(entry) = entries.get(*cursor - 1) {
                    (
                        *cursor,
                        entry.design.eq.clone(),
                        format!("CoSo-Try-{}", entry.method.slug()),
                    )
                } else {
                    return;
                }
            }
            _ => return,
        };
        let parent = match self.session() {
            Ok(s) => s.dir().to_path_buf(),
            Err(e) => {
                self.set_error(&e);
                return;
            }
        };
        match self.system.load_temporary_eq(&eq, &name, &parent) {
            Ok(applied) => {
                if self.save.audition_applied.is_none() {
                    self.save.audition_applied = Some(applied);
                }
                if let BenchmarkState::Done { auditioning, .. } = &mut self.save.benchmark {
                    *auditioning = Some(cursor);
                }
                self.save.error = None;
                self.message = None;
            }
            Err(e) => self.save.error = Some(format!("Auditioning {name}: {e:#}")),
        }
    }

    /// Restores the EQ host if a live audition (`l`) changed it and the user did not install.
    pub(super) fn restore_audition_if_active(&mut self) {
        let Some(audition) = self.save.audition_applied.take() else {
            return;
        };
        if let BenchmarkState::Done { auditioning, .. } = &mut self.save.benchmark {
            *auditioning = None;
        }
        let restore = if let Some(installed) = self.save.applied().cloned() {
            self.system.reload_preset(&installed)
        } else {
            self.system.undo_eq(&audition).map(|_| ())
        };
        if let Err(e) = restore {
            self.save.error = Some(format!("Could not restore {}: {e:#}", self.eq_host_name()));
        }
    }

    /// Installs the checked benchmark preset(s): the primary pick is loaded and set as
    /// autoload (plus written to the session directory), and any additional checked picks are
    /// saved cleanly alongside it in the EQ host.
    fn install_benchmark_selection(&mut self) {
        let picks: Vec<(CorrectionMethod, Design)> = match &self.save.benchmark {
            BenchmarkState::Done {
                cursor,
                entries,
                selected,
                ..
            } => {
                let mut indices: Vec<usize> = selected
                    .iter()
                    .enumerate()
                    .filter_map(|(i, &on)| on.then_some(i))
                    .collect();
                if indices.is_empty() {
                    if *cursor >= 1 && *cursor <= entries.len() {
                        indices.push(*cursor - 1);
                    } else {
                        self.apply();
                        return;
                    }
                }
                // Highlighted checked method becomes primary (autoload); otherwise first checked.
                if *cursor >= 1
                    && let Some(pos) = indices.iter().position(|&i| i == *cursor - 1)
                {
                    let primary = indices.remove(pos);
                    indices.insert(0, primary);
                }
                indices
                    .into_iter()
                    .filter_map(|i| entries.get(i).map(|e| (e.method, e.design.clone())))
                    .collect()
            }
            _ => {
                self.apply();
                return;
            }
        };
        let Some((_, primary_design)) = picks.first().cloned() else {
            return;
        };
        let Some(sink) = self.sink().cloned() else {
            self.save.error = Some("no output device selected".into());
            return;
        };
        let parent = match self.session() {
            Ok(s) => s.dir().to_path_buf(),
            Err(e) => {
                self.set_error(&e);
                return;
            }
        };

        // Write session files for the primary selected design (preserving benchmark state).
        self.design = Some(primary_design.clone());
        self.design_options.method = primary_design.options.method;
        self.write_design_files(&primary_design);

        match self.system.apply_eq(&primary_design.eq, &parent, &sink) {
            Ok(applied) => {
                let mut extras = Vec::new();
                for (method, design) in picks.iter().skip(1) {
                    let extra_name = format!("{}-{}", applied.preset_name, method.slug());
                    match self.system.save_named_preset(&design.eq, &extra_name) {
                        Ok(_) => extras.push(extra_name),
                        Err(e) => {
                            self.save.error = Some(format!("Saving {extra_name}: {e:#}"));
                            break;
                        }
                    }
                }
                self.save.audition_applied = None;
                if let BenchmarkState::Done { auditioning, .. } = &mut self.save.benchmark {
                    *auditioning = None;
                }
                self.save.extra_installed = extras;
                self.save.install = InstallState::Installed {
                    applied,
                    verify: None,
                };
                self.message = None;
            }
            Err(e) => self.save.error = Some(format!("{e:#}")),
        }
    }

    /// Writes `CorrectSound.*`, `report.txt`, and response CSVs for `design` into the session
    /// without resetting `self.save.benchmark` or `self.save.install`.
    fn write_design_files(&mut self, design: &Design) {
        let header = format!(
            "CorrectSound report, {}\nOutput: {}\nMic: {}{}",
            chrono::Local::now().format("%Y-%m-%d %H:%M"),
            self.sink()
                .map(|s| s.description.clone())
                .unwrap_or_default(),
            self.cal
                .as_ref()
                .and_then(|c| c.serial.clone())
                .unwrap_or_else(|| "unknown".into()),
            if self.simulated() { " (simulated)" } else { "" }
        );
        let report_text = format!(
            "{}\n{}",
            export::report(design, &header),
            crate::insights::text(&self.curiosities)
        );
        let responses = self.measure.responses.clone();
        let result = (|| -> Result<Vec<PathBuf>> {
            let session = self.session()?;
            let mut written = Vec::new();
            if let Some(stereo) = design.eq.exported_fir_samples() {
                let irs_path = session.dir().join("CorrectSound.irs");
                crate::session::write_stereo_wav(&irs_path, &stereo)?;
                written.push(irs_path);
                let json = serde_json::to_string_pretty(&export::easyeffects_convolver_preset(
                    "CorrectSound",
                ))
                .unwrap_or_default();
                session.write("CorrectSound.json", &json)?;
                written.push(session.dir().join("CorrectSound.json"));
            } else {
                for (name, text) in [
                    ("left.txt", export::apo_text(&design.eq, 0)),
                    ("right.txt", export::apo_text(&design.eq, 1)),
                    (
                        "CorrectSound.json",
                        serde_json::to_string_pretty(&export::easyeffects_preset(&design.eq))
                            .unwrap_or_default(),
                    ),
                ] {
                    session.write(name, &text)?;
                    written.push(session.dir().join(name));
                }
            }
            session.write("report.txt", &report_text)?;
            written.push(session.dir().join("report.txt"));
            for (c, r) in responses.iter().enumerate() {
                if let Some(r) = r {
                    let name = if c == 0 {
                        "left-response"
                    } else {
                        "right-response"
                    };
                    session.save_response(name, &r.display)?;
                }
            }
            for (c, ch) in design.channels.iter().enumerate() {
                let name = Channel::BOTH[c].name().to_lowercase();
                session.save_response(&format!("{name}-predicted"), &ch.predicted)?;
            }
            Ok(written)
        })();
        match result {
            Ok(w) => self.save.written = w,
            Err(e) => self.save.error = Some(format!("{e:#}")),
        }
    }

    /// Starts designing all methods in the background for either preset export (`p`) or the
    /// live verification benchmark (`b`), so the key returns at once.
    fn start_batch_design(&mut self, kind: BatchKind) {
        if self.batch_job.is_some() {
            return;
        }
        let Some(inputs) = self.design_inputs() else {
            return;
        };
        let generation = self.measure.generation;
        self.save.error = None;
        let rx =
            crate::background::spawn(move || (generation, inputs.design_all_loudness_matched()));
        self.batch_job = Some((kind, rx));
    }

    /// Collects a finished background all-methods design and proceeds to preset export or
    /// benchmark sweeps.
    pub(super) fn poll_batch_design(&mut self) {
        let finished = match &self.batch_job {
            Some((kind, rx)) => match rx.try_recv() {
                Ok(payload) => Some(Ok((*kind, payload))),
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(Err(())),
            },
            None => None,
        };
        let Some(outcome) = finished else { return };
        self.batch_job = None;
        let Ok((kind, (generation, all))) = outcome else {
            return;
        };
        if generation != self.measure.generation || self.step != Step::Save {
            return;
        }
        match kind {
            BatchKind::ExportPresets => self.finish_export_presets(&all),
            BatchKind::Benchmark => self.begin_benchmark(all),
        }
    }

    /// Queues exporting one loudness-matched preset per [`CorrectionMethod`] into the EQ host
    /// without changing autoload or the currently active preset.
    pub(super) fn export_comparison_presets(&mut self) {
        self.start_batch_design(BatchKind::ExportPresets);
    }

    fn finish_export_presets(&mut self, all: &[(CorrectionMethod, Design)]) {
        let mut names = Vec::with_capacity(all.len());
        for (method, design) in all {
            let name = format!("CoSo-Cmp-{}", method.slug());
            match self.system.save_named_preset(&design.eq, &name) {
                Ok(_) => names.push(name),
                Err(e) => {
                    self.save.error = Some(format!("Exporting {name}: {e:#}"));
                    return;
                }
            }
        }
        self.save.exported_presets = names;
        self.save.error = None;
    }

    /// Starts designing and measuring every [`CorrectionMethod`] through the EQ host in turn
    /// and building a side-by-side summary.
    pub(super) fn start_benchmark(&mut self) {
        if self.measure.responses.iter().any(Option::is_none) {
            return;
        }
        if self.audio.is_none() {
            let (Some(mic), Some(sink)) = (self.mic().cloned(), self.sink().cloned()) else {
                self.save.error = Some(
                    "Need both a microphone and an output device connected to run the benchmark."
                        .into(),
                );
                return;
            };
            self.audio = Some(self.system.audio(&mic, &sink));
        }
        self.start_batch_design(BatchKind::Benchmark);
    }

    fn begin_benchmark(&mut self, all: Vec<(CorrectionMethod, Design)>) {
        if all.is_empty() {
            return;
        }
        let restore_applied = self.save.applied().cloned();
        self.save.benchmark = BenchmarkState::Running {
            queue: all,
            index: 0,
            entries: Vec::new(),
            restore_applied,
            temp_applied: None,
        };
        self.measure.verify = [None, None];
        self.save.error = None;
        self.run_next_benchmark_method();
    }

    fn run_next_benchmark_method(&mut self) {
        let (method, eq) = match &self.save.benchmark {
            BenchmarkState::Running { queue, index, .. } => match queue.get(*index) {
                Some((m, d)) => (*m, d.eq.clone()),
                None => return,
            },
            _ => return,
        };
        let parent = match self.session() {
            Ok(s) => s.dir().to_path_buf(),
            Err(e) => {
                self.save.error = Some(format!("{e:#}"));
                self.abort_benchmark_if_running();
                return;
            }
        };
        let name = format!("CoSo-Bench-{}", method.slug());
        match self.system.load_temporary_eq(&eq, &name, &parent) {
            Ok(applied) => {
                if let BenchmarkState::Running { temp_applied, .. } = &mut self.save.benchmark {
                    *temp_applied = Some(applied);
                }
            }
            Err(e) => {
                self.save.error = Some(format!("Loading {}: {e:#}", method.label()));
                self.abort_benchmark_if_running();
                return;
            }
        }
        // Reset simulated mic to position 0 for consistent verification across all methods.
        if let Some(state) = self.sim_state() {
            state.lock().expect("sim state lock poisoned").mic_position = 0;
        }
        // Keep `self.measure.verify` visible on both charts until each channel's new sweep
        // overwrites it; only clear `verify_analyses` and `verify_both` so stale data cannot be scored.
        self.measure.verify_analyses = [None, None];
        self.measure.verify_both = None;
        self.start_sweeps(Purpose::Verify);
        if !self.measure.running() {
            // `pre_sweep_checks` rejected the run (e.g. mic gain off unity).
            self.abort_benchmark_if_running();
        }
    }

    pub(super) fn finish_benchmark_step(&mut self) {
        let (method, design) = match &self.save.benchmark {
            BenchmarkState::Running { queue, index, .. } => match queue.get(*index) {
                Some((m, d)) => (*m, d.clone()),
                None => return,
            },
            _ => return,
        };
        let ([Some(ml), Some(mr)], [Some(vl), Some(vr)], [Some(al), Some(ar)]) = (
            &self.measure.responses,
            &self.measure.verify,
            &self.measure.verify_analyses,
        ) else {
            self.abort_benchmark_if_running();
            return;
        };

        // Persist per-method verification CSVs into the session directory.
        let verify_both = self.measure.verify_both.clone();
        if let Some(session) = &self.session {
            let slug = method.slug();
            let _ = session.save_response(&format!("verify-{slug}-left"), &vl.fit);
            let _ = session.save_response(&format!("verify-{slug}-right"), &vr.fit);
            if let Some((_, rb)) = &verify_both {
                let _ = session.save_response(&format!("verify-{slug}-both"), &rb.fit);
            }
        }

        let score = evaluate_verified(
            method,
            &design,
            [ml, mr],
            [al, ar],
            [vl, vr],
            verify_both.as_ref().map(|(a, _)| a),
        );
        let entry = BenchmarkEntry {
            method,
            score,
            design,
            verify: [vl.clone(), vr.clone()],
            analyses: [al.clone(), ar.clone()],
            verify_both,
        };
        let done = if let BenchmarkState::Running {
            queue,
            index,
            entries,
            ..
        } = &mut self.save.benchmark
        {
            entries.push(entry);
            *index += 1;
            *index >= queue.len()
        } else {
            return;
        };

        if !done {
            self.run_next_benchmark_method();
            return;
        }

        // All methods measured: restore the EQ host and build the final summary!
        let prev = std::mem::take(&mut self.save.benchmark);
        let BenchmarkState::Running {
            queue,
            entries,
            restore_applied,
            temp_applied,
            ..
        } = prev
        else {
            return;
        };
        self.restore_after_benchmark(restore_applied.as_ref(), temp_applied.as_ref());

        let (raw, raw_preamp_db) = if let (Some(al), Some(ar), Some(ml), Some(mr)) = (
            self.measure.positions[0].first(),
            self.measure.positions[1].first(),
            self.measure.responses[0].as_ref(),
            self.measure.responses[1].as_ref(),
        ) {
            let ref_design = queue
                .first()
                .map(|(_, d)| d)
                .or(self.design.as_ref())
                .expect("at least one design");
            let raw = evaluate_raw(
                ref_design,
                [ml, mr],
                [al, ar],
                self.measure.both.as_ref().map(|(a, _)| a),
            );
            let raw_preamp = raw_loudness_match_preamp_db(&queue, [ml, mr]);
            (raw, raw_preamp)
        } else {
            return;
        };

        let scores: Vec<_> = entries.iter().map(|e| e.score.clone()).collect();
        let text = summary_text(&raw, &scores);
        let summary_path = self.session().ok().and_then(|s| {
            s.write("benchmark-summary.txt", &text).ok()?;
            Some(s.dir().join("benchmark-summary.txt"))
        });
        self.save.benchmark = build_done_benchmark(raw, raw_preamp_db, entries, summary_path);
    }

    /// Scans `dir` for saved `verify-<method>-{left,right}-capture.wav` files when opening a
    /// session for `review`, and analyses them in the background so the interactive Compare
    /// screen opens with all previously measured methods ready.
    pub(super) fn start_saved_benchmark_load(&mut self, dir: &Path) {
        let Ok(listing) = crate::files::read_dir(dir) else {
            return;
        };
        let names: std::collections::HashSet<String> = listing
            .flatten()
            .filter_map(|e| {
                e.path()
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
            })
            .collect();
        let available: Vec<CorrectionMethod> = CorrectionMethod::ALL
            .iter()
            .copied()
            .filter(|m| {
                let slug = m.slug();
                names.contains(&format!("verify-{slug}-left-capture.wav"))
                    && names.contains(&format!("verify-{slug}-right-capture.wav"))
            })
            .collect();
        if available.is_empty() {
            return;
        }
        let Some(inputs) = self.design_inputs() else {
            return;
        };
        let Some(cal) = self.cal.clone() else {
            return;
        };
        let scale = self.spl_scale();
        let sweep_dbfs = self.measure.sweep_dbfs();
        let generation = self.measure.generation;
        let raw_both = self.measure.both.as_ref().map(|(a, _)| a.clone());
        let dir = dir.to_path_buf();
        let summary_path = names
            .contains("benchmark-summary.txt")
            .then(|| dir.join("benchmark-summary.txt"));

        self.save.generation = generation;
        self.save.benchmark = BenchmarkState::LoadingSaved;
        self.saved_benchmark_job = Some(crate::background::spawn(move || {
            let designs = inputs.design_all_loudness_matched();
            let sweep = crate::dsp::sweep::Sweep::new(crate::dsp::sweep::SweepParams::default());
            let decoded: Vec<_> = crate::background::map(available, |method| {
                let slug = method.slug();
                let load_ch = |ch: &str| -> Option<crate::dsp::sweep::SweepAnalysis> {
                    let rec = crate::session::read_wav(
                        &dir.join(format!("verify-{slug}-{ch}-capture.wav")),
                    )
                    .ok()?;
                    crate::dsp::sweep::SweepAnalysis::analyze(
                        &sweep,
                        &rec,
                        crate::dsp::sweep::IrWindow::default(),
                    )
                    .ok()
                };
                let (al, ar) = (load_ch("left")?, load_ch("right")?);
                let vl =
                    crate::analysis::responses(std::slice::from_ref(&al), &cal, scale, sweep_dbfs);
                let vr =
                    crate::analysis::responses(std::slice::from_ref(&ar), &cal, scale, sweep_dbfs);
                let vb = load_ch("both").map(|ab| {
                    let rb = crate::analysis::responses(
                        std::slice::from_ref(&ab),
                        &cal,
                        scale,
                        sweep_dbfs,
                    );
                    (ab, rb)
                });
                Some((method, [al, ar], [vl, vr], vb))
            });

            let measured = inputs.responses();
            let raw_analyses = inputs.first_analyses()?;
            let ref_design = designs.first().map(|(_, d)| d)?;
            let raw = evaluate_raw(ref_design, measured, raw_analyses, raw_both.as_ref());
            let raw_preamp_db = raw_loudness_match_preamp_db(&designs, measured);

            let mut entries = Vec::new();
            for item in decoded.into_iter().flatten() {
                let (method, [al, ar], [vl, vr], verify_both) = item;
                let Some((_, design)) = designs.iter().find(|(m, _)| *m == method) else {
                    continue;
                };
                let score = evaluate_verified(
                    method,
                    design,
                    measured,
                    [&al, &ar],
                    [&vl, &vr],
                    verify_both.as_ref().map(|(a, _)| a),
                );
                entries.push(BenchmarkEntry {
                    method,
                    score,
                    design: design.clone(),
                    verify: [vl, vr],
                    analyses: [al, ar],
                    verify_both,
                });
            }
            if entries.is_empty() {
                return None;
            }
            Some(LoadedBenchmark {
                generation,
                raw,
                raw_preamp_db,
                entries,
                summary_path,
            })
        }));
    }

    /// Collects a finished background saved-benchmark load from `open_session`.
    pub(super) fn poll_saved_benchmark(&mut self) {
        let finished = match &self.saved_benchmark_job {
            Some(rx) => match rx.try_recv() {
                Ok(payload) => Some(payload),
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(None),
            },
            None => None,
        };
        let Some(loaded) = finished else { return };
        self.saved_benchmark_job = None;
        match loaded {
            Some(b) if b.generation == self.measure.generation => {
                self.save.generation = b.generation;
                self.save.benchmark =
                    build_done_benchmark(b.raw, b.raw_preamp_db, b.entries, b.summary_path);
            }
            _ => {
                if self.save.benchmark.is_loading() {
                    self.save.benchmark = BenchmarkState::Idle;
                }
            }
        }
    }

    pub(super) fn abort_benchmark_if_running(&mut self) {
        if !self.save.benchmark.is_running() {
            return;
        }
        let prev = std::mem::take(&mut self.save.benchmark);
        if let BenchmarkState::Running {
            restore_applied,
            temp_applied,
            ..
        } = prev
        {
            self.restore_after_benchmark(restore_applied.as_ref(), temp_applied.as_ref());
        }
    }

    fn restore_after_benchmark(
        &mut self,
        restore_applied: Option<&Applied>,
        temp_applied: Option<&Applied>,
    ) {
        let result = if let Some(applied) = restore_applied {
            self.system.reload_preset(applied)
        } else if let Some(applied) = temp_applied {
            self.system.undo_eq(applied).map(|_| ())
        } else {
            Ok(())
        };
        if let Err(e) = result {
            self.save.error = Some(format!("Could not restore {}: {e:#}", self.eq_host_name()));
        }
    }

    pub(super) fn apply(&mut self) {
        let Some(design) = &self.design else { return };
        let eq = design.eq.clone();
        let Some(sink) = self.sink().cloned() else {
            self.save.error = Some("no output device selected".into());
            return;
        };
        let parent = match self.session() {
            Ok(s) => s.dir().to_path_buf(),
            Err(e) => {
                self.set_error(&e);
                return;
            }
        };
        match self.system.apply_eq(&eq, &parent, &sink) {
            Ok(applied) => {
                self.save.install = InstallState::Installed {
                    applied,
                    verify: None,
                };
                self.save.error = None;
            }
            Err(e) => self.save.error = Some(format!("{e:#}")),
        }
    }

    /// Puts the EQ host back as it was before the EQ was installed. The verification, made
    /// with the EQ in place, goes with it.
    pub(super) fn roll_back(&mut self) {
        let InstallState::Installed { applied, .. } = &self.save.install else {
            return;
        };
        match self.system.undo_eq(applied) {
            Ok(done) => {
                self.save.install = InstallState::RolledBack(done);
                self.save.extra_installed.clear();
                self.save.audition_applied = None;
                if let BenchmarkState::Done { auditioning, .. } = &mut self.save.benchmark {
                    *auditioning = None;
                }
                self.measure.verify = [None, None];
                self.measure.verify_both = None;
                self.save.error = None;
            }
            Err(e) => self.save.error = Some(format!("Could not roll back: {e:#}")),
        }
    }

    /// Compares the verification sweep with the prediction. The broadband offset is
    /// removed first (the EQ host's output has its own volume); what remains is shape.
    pub(super) fn finish_verify(&mut self) {
        if let Some(session) = &self.session {
            for (c, v) in self.measure.verify.iter().enumerate() {
                if let Some(v) = v {
                    let name = Channel::BOTH[c].name().to_lowercase();
                    // Same smoothing as `<channel>-predicted.csv`, for comparison.
                    if let Err(e) = session.save_response(&format!("verify-{name}"), &v.fit) {
                        self.save.error = Some(format!("{e:#}"));
                    }
                }
            }
        }
        let Some(design) = &self.design else { return };
        let mut results = [VerifyResult::default(); 2];
        for (c, result) in results.iter_mut().enumerate() {
            let Some(v) = &self.measure.verify[c] else {
                continue;
            };
            let ch = &design.channels[c];
            let expected = expected_at_first_position(
                c,
                &design.eq,
                &ch.predicted,
                self.measure.responses[c].as_ref(),
            );
            let diffs: Vec<(f64, f64)> = ch
                .predicted
                .freqs
                .iter()
                .zip(&expected)
                .zip(&v.fit.db)
                .filter(|((f, _), _)| ch.target.in_range(**f))
                .map(|((&f, p), m)| (f, m - p))
                .collect();
            if diffs.is_empty() {
                continue;
            }
            let mean = diffs.iter().map(|d| d.1).sum::<f64>() / diffs.len() as f64;
            let sq = diffs.iter().map(|d| (d.1 - mean).powi(2)).sum::<f64>();
            let (worst_hz, worst) = diffs
                .iter()
                .copied()
                .max_by(|a, b| (a.1 - mean).abs().total_cmp(&(b.1 - mean).abs()))
                .expect("not empty");
            *result = VerifyResult {
                rms_db: (sq / diffs.len() as f64).sqrt(),
                worst_db: worst - mean,
                worst_hz,
            };
        }
        if let InstallState::Installed { verify, .. } = &mut self.save.install {
            *verify = Some(results);
        }
    }

    /// Verification responses, if measured.
    #[must_use]
    pub fn verify_responses(&self) -> &[Option<Responses>; 2] {
        &self.measure.verify
    }
}

/// Builds [`BenchmarkState::Done`], highlighting and pre-checking the best overall method.
fn build_done_benchmark(
    raw: crate::eq::compare::MethodScore,
    raw_preamp_db: f64,
    entries: Vec<BenchmarkEntry>,
    summary_path: Option<PathBuf>,
) -> BenchmarkState {
    let scores: Vec<_> = entries.iter().map(|e| e.score.clone()).collect();
    let (best_all, _) = pick_winners(&scores);
    let mut selected = vec![false; entries.len()];
    let cursor = if let Some(best) = best_all {
        selected[best] = true;
        best + 1
    } else if !entries.is_empty() {
        selected[0] = true;
        1
    } else {
        0
    };
    BenchmarkState::Done {
        raw,
        raw_preamp_db,
        entries,
        summary_path,
        cursor,
        selected,
        auditioning: None,
        chart: CompareChart::Response,
        mono_lr_view: false,
    }
}

/// What verification should measure, dB per frequency of `predicted`: the first mic
/// position's own 500 ms response plus the EQ's actual magnitude shape and channel trim.
/// Computing directly from `eq.shape_db` keeps verification apples-to-apples for methods
/// whose `predicted` curve is based on FDW direct sound above 350 Hz (Two-Regime PEQ and
/// FIR) rather than the 500 ms room curve.
fn expected_at_first_position(
    channel: usize,
    eq: &crate::eq::EqSet,
    predicted: &crate::dsp::spectrum::Response,
    measured: Option<&crate::analysis::Responses>,
) -> Vec<f64> {
    let first = measured.map(|r| r.positions.first().unwrap_or(&r.fit));
    match first {
        Some(first) if first.freqs == predicted.freqs => {
            let eq_shape = eq.shape_db(channel, &first.freqs);
            first
                .db
                .iter()
                .zip(&eq_shape)
                .map(|(m, e)| m + e + eq.trim_db[channel])
                .collect()
        }
        _ => predicted.db.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::spectrum::Response;
    use crate::eq::{EqSet, Filter};

    #[test]
    fn expected_at_first_position_uses_eq_shape_not_fdw_vs_fit_difference() {
        let freqs = vec![100.0, 729.0, 2000.0];
        let pos1 = Response {
            freqs: freqs.clone(),
            db: vec![80.0, 78.0, 75.0],
        };
        let avg_500ms = Response {
            freqs: freqs.clone(),
            db: vec![79.0, 77.0, 74.0],
        };
        // Simulate an FDW-based predicted curve that sits 6.5 dB lower at 729 Hz than 500 ms fit.
        let predicted_fdw = Response {
            freqs: freqs.clone(),
            db: vec![79.0, 70.5, 74.0],
        };
        let measured = Responses {
            fit: avg_500ms.clone(),
            display: avg_500ms.clone(),
            two_regime: predicted_fdw.clone(),
            positions: vec![pos1.clone()],
            positions_display: vec![pos1.clone()],
            positions_two_regime: vec![predicted_fdw.clone()],
        };
        let eq = EqSet {
            preamp_db: -2.0,
            trim_db: [-0.5, 0.0],
            channels: [vec![Filter::peaking(100.0, -6.0, 4.0)], Vec::new()],
            fir: None,
        };

        let expected = expected_at_first_position(0, &eq, &predicted_fdw, Some(&measured));
        let eq_shape = eq.shape_db(0, &freqs);
        for i in 0..freqs.len() {
            let want = pos1.db[i] + eq_shape[i] + eq.trim_db[0];
            assert!(
                (expected[i] - want).abs() < 1e-9,
                "bin {i} ({} Hz): got {}, want {}",
                freqs[i],
                expected[i],
                want
            );
        }
    }
}
