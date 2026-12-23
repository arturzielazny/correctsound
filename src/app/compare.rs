//! Step 4 (Compare): unified loudness-matched multi-method comparison, target tuning, live A/B
//! auditioning, incremental microphone verification, preset installation, and file export.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;

use super::keys::KeyCode;
use super::{App, InstallState, Purpose};
use crate::analysis::Responses;
use crate::audio::Channel;
use crate::dsp::sweep::SweepAnalysis;
use crate::eq::compare::{
    MethodScore, design_all_loudness_matched, evaluate_predicted, evaluate_raw, evaluate_verified,
    raw_loudness_match_preamp_db, recommendation, summary_text,
};
use crate::eq::fit::Design;
use crate::eq::method::DesignContext;
use crate::eq::target::{DesignOptions, HIGH_LIMIT_PRESETS, TuningKey};
use crate::eq::{CorrectionMethod, export};
use crate::platform::{Applied, PresetCleanup, preset_name};

/// Owned measurements shared with background design jobs without copying per key press.
pub(super) struct DesignSnapshot {
    responses: [Responses; 2],
    analyses: [Vec<SweepAnalysis>; 2],
    raw_both: Option<SweepAnalysis>,
}

/// Completed background 3-method design batch.
pub(super) struct CompareBatch {
    pub generation: u64,
    pub options: DesignOptions,
    pub raw: MethodScore,
    pub raw_preamp_db: f64,
    pub entries: Vec<(CorrectionMethod, Design, MethodScore)>,
}

/// Completed live-microphone verification for one correction method at one tuning configuration.
#[derive(Debug, Clone)]
pub struct VerifiedEntry {
    pub method: CorrectionMethod,
    pub options_key: TuningKey,
    /// True when reloaded from legacy captures whose exact original `DesignOptions` were not saved.
    pub legacy: bool,
    pub score: MethodScore,
    pub design: Design,
    /// Calibrated verification responses (`[left, right]`) measured through the EQ host.
    pub verify: [Responses; 2],
    /// Full verification sweep analyses (`[left, right]`), carrying post-EQ bass waterfalls.
    pub analyses: [SweepAnalysis; 2],
    /// Simultaneous `L+R` verification sweep and calibrated response, when captured.
    pub verify_both: Option<(SweepAnalysis, Responses)>,
}

/// Active sequential microphone verification run (1 method for `v`, or all unverified for `b`).
#[derive(Debug, Clone)]
pub struct VerifyQueue {
    pub methods: Vec<CorrectionMethod>,
    pub index: usize,
    pub options_key: TuningKey,
    /// Preset installed before verification started (if any), to reload when finished/stopped.
    pub restore_applied: Option<Applied>,
    /// Temporary EQ host handle opened for verification, rolled back if nothing was installed.
    pub temp_applied: Option<Applied>,
}

/// Which lower-pane chart mode is shown on the Compare screen (`d` cycles).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompareChart {
    /// Wide: stacked Response (60%) + Equalizer filter curves (40%). Compact: full-height Response.
    #[default]
    ResponseEq,
    /// Compact-only: full-height Equalizer filter curves (on wide screens, shown together with Response).
    EqOnly,
    /// Bass decay waterfall (verified post-EQ decay, or raw room decay on Row 0).
    Decay,
    /// Compact-only: Details, tuning options, and filter table (always visible in sidebar on wide screens).
    Details,
}

impl CompareChart {
    /// Next chart mode for `d`: two states (`ResponseEq ↔ Decay`) on wide screens where EQ curve
    /// and Details sidebar are already visible, and four single-pane states on compact terminals.
    #[must_use]
    pub fn next(self, compact: bool) -> Self {
        if !compact {
            return match self {
                Self::Decay => Self::ResponseEq,
                Self::ResponseEq | Self::EqOnly | Self::Details => Self::Decay,
            };
        }
        match self {
            Self::ResponseEq => Self::EqOnly,
            Self::EqOnly => Self::Decay,
            Self::Decay => Self::Details,
            Self::Details => Self::ResponseEq,
        }
    }
}

/// Background reload payload of saved verification captures on `correctsound review`.
pub(super) struct LoadedVerifications {
    pub generation: u64,
    pub entries: Vec<VerifiedEntry>,
}

/// Full state of the unified Step 4 (`Compare`) screen.
#[derive(Debug, Default)]
pub struct CompareState {
    /// Measurement generation these designs and verifications belong to.
    pub generation: u64,
    /// Uncorrected Position-1 baseline score (`Row 0`).
    pub raw: Option<MethodScore>,
    /// Flat preamp (dB, ≤ 0) matching Raw's 300–3000 Hz level to the loudness-matched methods.
    pub raw_preamp_db: f64,
    /// Loudness-matched designs and predicted scores in fixed [`CorrectionMethod::ALL`] order.
    pub designs: Vec<(CorrectionMethod, Design, MethodScore)>,
    /// Verified mic measurements, retained across tuning tweaks and partial/cancelled runs.
    pub verified: Vec<VerifiedEntry>,
    /// Active single-method (`v`) or multi-method (`b`) verification queue.
    pub verify_queue: Option<VerifyQueue>,
    /// True while saved `verify-<slug>-*-capture.wav` files are reloading in the background.
    pub loading_saved: bool,
    /// Highlighted row: `0` = Raw (no EQ), `1..=designs.len()` = `designs[cursor - 1]`.
    pub cursor: usize,
    /// Checked presets to install together (`selected[i]` corresponds to `designs[i]`).
    pub selected: Vec<bool>,
    /// Currently auditioned row in the EQ host (`l`), if any (`0` = Raw, `1..` = method).
    pub auditioning: Option<usize>,
    /// Lower chart mode (`d`).
    pub chart: CompareChart,
    /// When true, the chart shows the simultaneous `L+R` summed-mono capture (`Tab`).
    pub mono_lr_view: bool,
    /// Scroll offset into the sidebar filter list (`[` / `]`).
    pub filter_scroll: usize,
    /// Set by the renderer so `d` adapts cleanly between wide (2 states) and compact (4 states).
    compact_layout: Cell<bool>,
    /// One-time Enter guard when an EQ host is running and nothing is installed yet.
    pub quit_guard: bool,
    /// Set by `D`: CorrectSound's presets in the EQ host that nothing uses, shown to the user
    /// until the next key (`y` deletes them, any other keeps them).
    pub delete_confirm: Option<PresetCleanup>,
    /// EQ host install / rollback state.
    pub install: InstallState,
    /// Temporary EQ host handle opened by live auditioning (`l`).
    pub audition_applied: Option<Applied>,
    /// Canonical session files written for the primary method.
    pub written: Vec<PathBuf>,
    /// Directory containing exported multi-method files from `e`, if exported.
    pub exported_dir: Option<PathBuf>,
    /// Comparison presets exported into the EQ host (`CS-Compare-*`) via `e`.
    pub exported_presets: Vec<String>,
    /// The number and date the next install's presets are named with
    /// ([`preset_name::installed`]), from the EQ host's presets when Compare opens and after
    /// each change to them.
    pub next_preset: Option<(u32, chrono::NaiveDate)>,
    /// Path to `benchmark-summary.txt`, once written.
    pub summary_path: Option<PathBuf>,
    /// True when tuning or selection changed since root session files were last written.
    pub files_dirty: bool,
    /// Last action error shown in the status bar.
    pub error: Option<String>,
}

impl CompareState {
    /// Records whether the last rendered frame used the compact layout (`< 115×28`).
    pub fn set_compact_layout(&self, compact: bool) {
        self.compact_layout.set(compact);
    }

    /// True when the last rendered frame used the compact layout.
    #[must_use]
    pub fn is_compact_layout(&self) -> bool {
        self.compact_layout.get()
    }

    /// Details of the currently installed EQ, if installed.
    #[must_use]
    pub fn applied(&self) -> Option<&Applied> {
        match &self.install {
            InstallState::Installed { applied, .. } => Some(applied),
            _ => None,
        }
    }

    /// Method currently installed, if any.
    #[must_use]
    pub fn installed_method(&self) -> Option<CorrectionMethod> {
        match &self.install {
            InstallState::Installed { method, .. } => *method,
            _ => None,
        }
    }

    /// The methods saved beside the installed one, with their presets' names.
    #[must_use]
    pub fn extra_installed(&self) -> &[(CorrectionMethod, String)] {
        match &self.install {
            InstallState::Installed { extras, .. } => extras,
            _ => &[],
        }
    }

    /// The row of `method` in the leaderboard: 1 for the first method (0 is Raw).
    #[must_use]
    pub fn row_of(&self, method: CorrectionMethod) -> usize {
        self.designs
            .iter()
            .position(|(m, _, _)| *m == method)
            .map_or(0, |i| i + 1)
    }

    /// What `a` installs, as indices into [`Self::designs`], the one it loads first: the
    /// checked methods (the highlighted one first when it is checked), or else the highlighted
    /// one. Empty on Raw with nothing checked.
    #[must_use]
    pub fn install_picks(&self) -> Vec<usize> {
        let mut picks: Vec<usize> = self
            .selected
            .iter()
            .enumerate()
            .filter_map(|(i, &on)| (on && i < self.designs.len()).then_some(i))
            .collect();
        if picks.is_empty() {
            if self.cursor >= 1 && self.cursor <= self.designs.len() {
                picks.push(self.cursor - 1);
            }
        } else if self.cursor >= 1
            && let Some(pos) = picks.iter().position(|&i| i == self.cursor - 1)
        {
            let primary = picks.remove(pos);
            picks.insert(0, primary);
        }
        picks
    }

    /// What rolling the EQ host back did, if rolled back.
    #[must_use]
    pub fn rolled_back(&self) -> Option<&str> {
        match &self.install {
            InstallState::RolledBack(done) => Some(done.as_str()),
            _ => None,
        }
    }

    /// True while a verification sweep (`v` or `b`) is actively running.
    #[must_use]
    pub fn verifying(&self) -> bool {
        self.verify_queue.is_some()
    }

    /// Currently sweeping `(1_based_index, total, method)` when verifying.
    #[must_use]
    pub fn verifying_current(&self) -> Option<(usize, usize, CorrectionMethod)> {
        let q = self.verify_queue.as_ref()?;
        let method = *q.methods.get(q.index)?;
        Some((q.index + 1, q.methods.len(), method))
    }

    /// Highlighted method enum (`None` when cursor is on `Raw (no EQ)`).
    #[must_use]
    pub fn highlighted_method(&self) -> Option<CorrectionMethod> {
        (self.cursor >= 1)
            .then(|| self.designs.get(self.cursor - 1).map(|(m, _, _)| *m))
            .flatten()
    }

    /// Highlighted `(method, design, predicted_score)` (`None` when cursor is on `Raw`).
    #[must_use]
    pub fn highlighted_design(&self) -> Option<(CorrectionMethod, &Design, &MethodScore)> {
        (self.cursor >= 1)
            .then(|| {
                self.designs
                    .get(self.cursor - 1)
                    .map(|(m, d, s)| (*m, d, s))
            })
            .flatten()
    }

    /// Matching verified entry for `method` at `key` (returns `None` when options changed).
    #[must_use]
    pub fn verified_for(&self, method: CorrectionMethod, key: TuningKey) -> Option<&VerifiedEntry> {
        self.verified
            .iter()
            .find(|v| v.method == method && v.options_key == key)
    }

    /// True when `method` has a cached verified entry for *earlier* tuning options (not `key`).
    #[must_use]
    pub fn has_earlier_verify(&self, method: CorrectionMethod, key: TuningKey) -> bool {
        self.verified_for(method, key).is_none() && self.verified.iter().any(|v| v.method == method)
    }

    /// Verified entry matching the currently highlighted method and `key`, if any.
    #[must_use]
    pub fn highlighted_verified(&self, key: TuningKey) -> Option<&VerifiedEntry> {
        let m = self.highlighted_method()?;
        self.verified_for(m, key)
    }

    /// Active score per method in [`Self::designs`] order: verified score when matching `key`,
    /// otherwise the predicted score.
    #[must_use]
    pub fn active_scores(&self, key: TuningKey) -> Vec<MethodScore> {
        self.designs
            .iter()
            .map(|(m, _, pred)| {
                self.verified_for(*m, key)
                    .map_or_else(|| pred.clone(), |v| v.score.clone())
            })
            .collect()
    }

    /// Design for `method`, if built.
    #[must_use]
    pub fn design_for(&self, method: CorrectionMethod) -> Option<&Design> {
        self.designs
            .iter()
            .find(|(m, _, _)| *m == method)
            .map(|(_, d, _)| d)
    }

    /// True if any method has a verified measurement for `key`.
    #[must_use]
    pub fn any_verified(&self, key: TuningKey) -> bool {
        self.verified.iter().any(|v| v.options_key == key)
    }

    /// Count of methods verified for `key`.
    #[must_use]
    pub fn verified_count(&self, key: TuningKey) -> usize {
        self.designs
            .iter()
            .filter(|(m, _, _)| self.verified_for(*m, key).is_some())
            .count()
    }

    /// Stores or replaces a verified entry for `(entry.method, entry.options_key)`.
    pub fn insert_verified(&mut self, entry: VerifiedEntry) {
        if let Some(slot) = self
            .verified
            .iter_mut()
            .find(|v| v.method == entry.method && v.options_key == entry.options_key)
        {
            *slot = entry;
        } else {
            self.verified.push(entry);
        }
    }

    /// Primary method to install/export: highlighted checked method if checked, else first checked,
    /// else highlighted method (if on a method row), else recommended method.
    #[must_use]
    pub fn primary_index(&self, key: TuningKey) -> Option<usize> {
        if self.designs.is_empty() {
            return None;
        }
        let checked: Vec<usize> = self
            .selected
            .iter()
            .enumerate()
            .filter_map(|(i, &on)| on.then_some(i))
            .collect();
        if !checked.is_empty() {
            if self.cursor >= 1 && checked.contains(&(self.cursor - 1)) {
                return Some(self.cursor - 1);
            }
            return Some(checked[0]);
        }
        if self.cursor >= 1 && self.cursor <= self.designs.len() {
            return Some(self.cursor - 1);
        }
        let scores = self.active_scores(key);
        recommendation(&scores).map(|(i, _)| i).or(Some(0))
    }
}

/// The measurement snapshot and tuning options a 3-method batch is designed from.
pub(super) struct DesignInputs {
    snapshot: Arc<DesignSnapshot>,
    options: DesignOptions,
}

impl DesignInputs {
    pub(super) fn design_batch(&self, generation: u64) -> CompareBatch {
        let measured = [&self.snapshot.responses[0], &self.snapshot.responses[1]];
        let analyses = [
            self.snapshot.analyses[0].as_slice(),
            self.snapshot.analyses[1].as_slice(),
        ];
        let designs = design_all_loudness_matched(&DesignContext {
            responses: measured,
            analyses,
            options: &self.options,
        });
        let raw_preamp_db = raw_loudness_match_preamp_db(&designs, measured);
        let ref_design = &designs[0].1;
        let first_analyses = [
            self.snapshot.analyses[0]
                .first()
                .expect("measured left analysis"),
            self.snapshot.analyses[1]
                .first()
                .expect("measured right analysis"),
        ];
        let raw = evaluate_raw(
            ref_design,
            measured,
            first_analyses,
            self.snapshot.raw_both.as_ref(),
        );
        let entries: Vec<(CorrectionMethod, Design, MethodScore)> = designs
            .into_iter()
            .map(|(m, d)| {
                let pred = evaluate_predicted(m, &d, measured);
                (m, d, pred)
            })
            .collect();
        CompareBatch {
            generation,
            options: self.options,
            raw,
            raw_preamp_db,
            entries,
        }
    }

    pub(super) fn responses(&self) -> [&Responses; 2] {
        [&self.snapshot.responses[0], &self.snapshot.responses[1]]
    }
}

impl App {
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

    /// True when applying / verifying / live auditioning through the EQ host is available.
    #[must_use]
    pub fn can_apply(&self) -> bool {
        self.eq_host_running() && !self.compare.designs.is_empty()
    }

    /// True while a 3-method redesign is running in the background.
    #[must_use]
    pub fn designing(&self) -> bool {
        self.design_job.is_some()
    }

    /// Shared measurement snapshot for background design jobs.
    pub(super) fn design_inputs(&mut self) -> Option<DesignInputs> {
        let generation = self.measure.generation;
        let snapshot = match &self.design_snapshot {
            Some((g, snap)) if *g == generation => Arc::clone(snap),
            _ => {
                let [Some(l), Some(r)] = &self.measure.responses else {
                    return None;
                };
                if self.measure.positions[0].is_empty() || self.measure.positions[1].is_empty() {
                    return None;
                }
                let snap = Arc::new(DesignSnapshot {
                    responses: [l.clone(), r.clone()],
                    analyses: [
                        self.measure.positions[0].clone(),
                        self.measure.positions[1].clone(),
                    ],
                    raw_both: self.measure.both.as_ref().map(|(a, _)| a.clone()),
                });
                self.design_snapshot = Some((generation, Arc::clone(&snap)));
                snap
            }
        };
        Some(DesignInputs {
            snapshot,
            options: self.design_options,
        })
    }

    /// Designs all 3 loudness-matched methods immediately on entering `Step::Compare` (in
    /// parallel across threads via `background::map`), placing the cursor on the recommended
    /// `0 ms` method on first entry for a measurement generation.
    pub(super) fn enter_compare(&mut self) {
        if let Some(job) = self.design_job.take() {
            let _ = crate::background::wait(&job);
        }
        let fresh_gen = self.compare.generation != self.measure.generation;
        let stale_opts = self
            .compare
            .designs
            .first()
            .is_none_or(|(_, d, _)| d.options.tuning_key() != self.design_options.tuning_key());
        if fresh_gen {
            self.compare = CompareState {
                generation: self.measure.generation,
                ..CompareState::default()
            };
        }
        self.refresh_next_preset();
        if fresh_gen || stale_opts {
            let Some(inputs) = self.design_inputs() else {
                return;
            };
            let batch = inputs.design_batch(self.measure.generation);
            self.apply_compare_batch(batch, fresh_gen);
        } else {
            self.sync_active_design();
        }
        if fresh_gen && !self.reviewing() {
            self.write_primary_files();
        }
    }

    /// Starts a coalesced background 3-method redesign after a tuning key (`p/t/h/f/x`), so
    /// every keypress returns immediately (< 1 ms).
    pub(super) fn redesign_soon(&mut self) {
        if self.design_job.is_some() {
            return;
        }
        let Some(inputs) = self.design_inputs() else {
            return;
        };
        let generation = self.measure.generation;
        self.design_job = Some(crate::background::spawn(move || {
            inputs.design_batch(generation)
        }));
    }

    /// Polls a finished background 3-method redesign and starts one follow-up run if options
    /// changed again while it ran.
    pub(super) fn poll_design(&mut self) {
        let Some(job) = &self.design_job else { return };
        match job.try_recv() {
            Ok(batch) => {
                self.design_job = None;
                if batch.generation != self.measure.generation {
                    return;
                }
                let stale = batch.options.tuning_key() != self.design_options.tuning_key();
                self.apply_compare_batch(batch, false);
                if stale {
                    self.redesign_soon();
                } else if self.compare.auditioning.is_some() {
                    self.refresh_audition_after_redesign();
                }
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => self.design_job = None,
        }
    }

    fn apply_compare_batch(&mut self, batch: CompareBatch, pick_initial_cursor: bool) {
        let len = batch.entries.len();
        self.compare.generation = batch.generation;
        self.compare.raw = Some(batch.raw);
        self.compare.raw_preamp_db = batch.raw_preamp_db;
        self.compare.designs = batch.entries;
        if self.compare.selected.len() != len {
            self.compare.selected = vec![false; len];
        }
        if pick_initial_cursor || self.compare.cursor > len {
            let key = self.design_options.tuning_key();
            let scores = self.compare.active_scores(key);
            self.compare.cursor = recommendation(&scores)
                .map(|(i, _)| i + 1)
                .unwrap_or_else(|| usize::from(len > 0));
            self.compare.filter_scroll = 0;
        }
        self.compare.files_dirty = true;
        self.designs_run += 1;
        self.sync_active_design();
    }

    /// Keeps `self.design`, `self.design_options.method`, and `self.curiosities` synchronized
    /// with the highlighted row (or recommended method when cursor is on `Raw`).
    pub(super) fn sync_active_design(&mut self) {
        let key = self.design_options.tuning_key();
        let active = self.compare.highlighted_design().or_else(|| {
            let idx = self.compare.primary_index(key)?;
            self.compare.designs.get(idx).map(|(m, d, s)| (*m, d, s))
        });
        let Some((method, design, _)) = active else {
            return;
        };
        let design = design.clone();
        self.design_options.method = method;
        if let [Some(l), Some(r)] = &self.measure.responses {
            self.curiosities = crate::insights::insights(&crate::insights::Inputs {
                responses: [l, r],
                analyses: [&self.measure.positions[0], &self.measure.positions[1]],
                design: &design,
                ambient_spl: self.level.ambient_spl,
                level_spl: self
                    .level
                    .room_noise
                    .map(|_| self.level.set_spl().unwrap_or(self.level.target_spl)),
                needed_spl: self.level.room_noise.map(|_| self.level.target_spl),
                bass_noise_spl: self.level.room_noise.map(|n| n[1]),
            });
        }
        self.design = Some(design);
    }

    /// Waits for any in-flight redesign so installs/exports use the exact requested options.
    fn settle_compare_designs(&mut self) {
        if let Some(job) = self.design_job.take()
            && let Some(batch) = crate::background::wait(&job)
            && batch.generation == self.measure.generation
        {
            self.apply_compare_batch(batch, false);
        }
        let stale = self
            .compare
            .designs
            .first()
            .is_none_or(|(_, d, _)| d.options.tuning_key() != self.design_options.tuning_key());
        if stale && let Some(inputs) = self.design_inputs() {
            let batch = inputs.design_batch(self.measure.generation);
            self.apply_compare_batch(batch, false);
        }
    }

    /// Handles keys on the unified Step 4 (`Compare`) screen.
    pub(super) fn key_compare(&mut self, code: KeyCode) {
        if self.measure.running() || self.compare.verifying() {
            match code {
                KeyCode::Char('s') => {
                    self.measure.cancel();
                    self.abort_verify_if_running();
                    self.message = Some("Verification stopped; completed checks kept.".into());
                }
                KeyCode::Up | KeyCode::Char('k') => self.move_compare_cursor(-1),
                KeyCode::Down | KeyCode::Char('j') => self.move_compare_cursor(1),
                KeyCode::Tab => self.cycle_compare_channel(),
                KeyCode::Char('d') => {
                    self.compare.chart = self.compare.chart.next(self.compare.is_compact_layout());
                }
                _ => {}
            }
            return;
        }

        if code != KeyCode::Enter {
            self.compare.quit_guard = false;
        }

        match code {
            // Row inspection (never changes audio or checks a box).
            KeyCode::Up | KeyCode::Char('k' | 'M') => self.move_compare_cursor(-1),
            KeyCode::Down | KeyCode::Char('j' | 'm') => self.move_compare_cursor(1),
            KeyCode::Char(c @ '0'..='3') => {
                let row = (c as u8 - b'0') as usize;
                if row <= self.compare.designs.len() {
                    self.compare.cursor = row;
                    self.compare.filter_scroll = 0;
                    self.sync_active_design();
                }
            }
            // Keep checkboxes (for installing 1–2 presets together).
            KeyCode::Char(' ') => {
                if self.compare.cursor >= 1
                    && let Some(slot) = self.compare.selected.get_mut(self.compare.cursor - 1)
                {
                    *slot = !*slot;
                    self.compare.files_dirty = true;
                }
            }
            // Chart & sidebar navigation.
            KeyCode::Tab => self.cycle_compare_channel(),
            KeyCode::Char('d') => {
                self.compare.chart = self.compare.chart.next(self.compare.is_compact_layout());
            }
            KeyCode::Char('[') => {
                self.compare.filter_scroll = self.compare.filter_scroll.saturating_sub(1);
            }
            KeyCode::Char(']') => {
                let max_len = self
                    .compare
                    .highlighted_design()
                    .map(|(_, d, _)| d.channels[0].filters.len().max(d.channels[1].filters.len()))
                    .unwrap_or(0);
                if self.compare.filter_scroll + 1 < max_len {
                    self.compare.filter_scroll += 1;
                }
            }
            // Shared target & tuning options (applied across all 3 methods in background).
            KeyCode::Char('p') => {
                self.design_options.target_preset = self.design_options.target_preset.next();
                self.design_options.tilt_db_per_oct =
                    self.design_options.target_preset.default_tilt();
                self.redesign_soon();
            }
            KeyCode::Char('P') => {
                self.design_options.target_preset = self.design_options.target_preset.prev();
                self.design_options.tilt_db_per_oct =
                    self.design_options.target_preset.default_tilt();
                self.redesign_soon();
            }
            KeyCode::Char('t') => {
                self.design_options.tilt_db_per_oct =
                    (self.design_options.tilt_db_per_oct - 0.25).max(-1.5);
                self.redesign_soon();
            }
            KeyCode::Char('T') => {
                self.design_options.tilt_db_per_oct =
                    (self.design_options.tilt_db_per_oct + 0.25).min(0.0);
                self.redesign_soon();
            }
            KeyCode::Char('h') => {
                let i = HIGH_LIMIT_PRESETS
                    .iter()
                    .position(|&h| h == self.design_options.high_limit_hz)
                    .unwrap_or(0);
                self.design_options.high_limit_hz =
                    HIGH_LIMIT_PRESETS[(i + 1) % HIGH_LIMIT_PRESETS.len()];
                self.redesign_soon();
            }
            KeyCode::Char('f' | 'F') => {
                let highlighted = self.compare.highlighted_design();
                if highlighted.is_some_and(|(m, _, _)| m.is_fir()) {
                    self.message = Some(
                        "FIR methods use a 16,384-tap kernel, not parametric bands; highlight a PEQ row to adjust filters."
                            .into(),
                    );
                    return;
                }
                let auto = highlighted
                    .or_else(|| {
                        self.compare
                            .designs
                            .iter()
                            .find(|(m, _, _)| !m.is_fir())
                            .map(|(m, d, s)| (*m, d, s))
                    })
                    .map_or(10, |(_, d, _)| {
                        d.channels
                            .iter()
                            .map(|c| c.filters.len())
                            .max()
                            .unwrap_or(10)
                    });
                let current = self.design_options.max_filters.unwrap_or(auto);
                self.design_options.max_filters = Some(if code == KeyCode::Char('f') {
                    (current + 1).min(20)
                } else {
                    current.saturating_sub(1).max(1)
                });
                self.redesign_soon();
            }
            KeyCode::Char('x') => {
                let method = self.design_options.method;
                self.design_options = DesignOptions {
                    method,
                    ..DesignOptions::default()
                };
                self.redesign_soon();
            }
            // Live loudness-matched A/B listening.
            KeyCode::Char('l') => {
                if self.can_apply() {
                    self.audition_highlighted();
                } else {
                    self.message = Some(format!(
                        "{} is not running; cannot audition presets live.",
                        self.eq_host_name()
                    ));
                }
            }
            // Mic verification: `v` verifies highlighted method (~25s); `b` verifies unverified; `B` all 3.
            KeyCode::Char('v') => {
                if !self.can_apply() {
                    self.message = Some(format!(
                        "Verification measures through {}, which is not running.",
                        self.eq_host_name()
                    ));
                    return;
                }
                match self.compare.highlighted_method() {
                    Some(method) => self.start_verify_methods(vec![method]),
                    None => {
                        self.message = Some(
                            "Raw is already measured; move to a correction method (↓) and press v, or b to verify all."
                                .into(),
                        );
                    }
                }
            }
            KeyCode::Char('b' | 'B') => {
                if !self.can_apply() {
                    self.message = Some(format!(
                        "Verification measures through {}, which is not running.",
                        self.eq_host_name()
                    ));
                    return;
                }
                self.settle_compare_designs();
                let key = self.design_options.tuning_key();
                let force_all = code == KeyCode::Char('B');
                let mut todo: Vec<CorrectionMethod> = self
                    .compare
                    .designs
                    .iter()
                    .map(|(m, _, _)| *m)
                    .filter(|&m| force_all || self.compare.verified_for(m, key).is_none())
                    .collect();
                if todo.is_empty() {
                    todo = self.compare.designs.iter().map(|(m, _, _)| *m).collect();
                }
                self.start_verify_methods(todo);
            }
            // Install checked (or highlighted) method(s) in the EQ host.
            KeyCode::Char('a') => {
                if self.can_apply() {
                    self.install_selection();
                } else {
                    self.message = Some(format!(
                        "{} is not running; press e to export EQ files for all methods.",
                        self.eq_host_name()
                    ));
                }
            }
            // Export all 3 loudness-matched methods to disk (+ EQ host presets if running).
            KeyCode::Char('e') => self.export_all_methods(),
            // Open the full preset manager (assignments, Flat fallback, deletion).
            KeyCode::Char('o') => self.open_presets(),
            // Delete the presets earlier sessions left in the EQ host (pressed twice).
            KeyCode::Char('D') => self.ask_delete_presets(),
            // Stop live audition, or roll back installed EQ.
            KeyCode::Char('u') => {
                if self.compare.audition_applied.is_some() {
                    self.restore_audition_if_active();
                    self.message = Some(format!(
                        "Stopped live listening; {} is back to how it was.",
                        self.eq_host_name()
                    ));
                } else if self.compare.applied().is_some() {
                    self.roll_back();
                } else {
                    self.message = Some(format!(
                        "Nothing to roll back: {} is as it was.",
                        self.eq_host_name()
                    ));
                }
            }
            // Commit & quit (with one-time guard if an EQ host is running and nothing is installed).
            KeyCode::Enter => {
                if self.can_apply()
                    && !self.reviewing()
                    && self.compare.applied().is_none()
                    && self.compare.rolled_back().is_none()
                    && self.compare.exported_dir.is_none()
                    && !self.compare.quit_guard
                {
                    self.compare.quit_guard = true;
                    let target_name = self
                        .compare
                        .primary_index(self.design_options.tuning_key())
                        .and_then(|i| self.compare.designs.get(i))
                        .map_or("an EQ", |(m, _, _)| m.label());
                    self.message = Some(format!(
                        "No EQ installed yet — press a to install {target_name}, e to export all 3, or Enter again to quit."
                    ));
                    return;
                }
                self.settle_compare_designs();
                if self.compare.files_dirty && !self.reviewing() {
                    self.write_primary_files();
                }
                self.restore_audition_if_active();
                self.quit = true;
            }
            _ => {}
        }
    }

    fn move_compare_cursor(&mut self, delta: isize) {
        let max_row = self.compare.designs.len();
        if max_row == 0 {
            return;
        }
        let next = if delta < 0 {
            self.compare.cursor.saturating_sub(delta.unsigned_abs())
        } else {
            (self.compare.cursor + delta as usize).min(max_row)
        };
        if next != self.compare.cursor {
            self.compare.cursor = next;
            self.compare.filter_scroll = 0;
            self.sync_active_design();
        }
    }

    fn cycle_compare_channel(&mut self) {
        let has_mono = self.measure.both.is_some()
            || self
                .compare
                .verified
                .iter()
                .any(|v| v.verify_both.is_some());
        if has_mono {
            if self.compare.mono_lr_view {
                self.compare.mono_lr_view = false;
                self.shown = super::Shown::Both;
            } else if self.shown == super::Shown::Right {
                self.compare.mono_lr_view = true;
            } else {
                self.show_next_channels();
            }
        } else {
            self.show_next_channels();
        }
    }

    /// Concise CamelCase tag describing the current target and tuning (for EQ host preset names),
    /// e.g. `"Natural"`, `"Warm-300Hz"`, or `"Studio-Tilt-1.0"`.
    fn target_preset_tag(&self) -> String {
        let o = &self.design_options;
        let mut tag = o.target_preset.label().to_owned();
        if (o.tilt_db_per_oct - o.target_preset.default_tilt()).abs() >= 0.05 {
            tag.push_str(&format!("-Tilt{:.2}", o.tilt_db_per_oct));
        }
        if let Some(hz) = o.high_limit_hz {
            tag.push_str(&format!("-{hz:.0}Hz"));
        }
        tag
    }

    fn method_preset_tag(&self, method: CorrectionMethod) -> String {
        format!("{}-{}", method.preset_tag(), self.target_preset_tag())
    }

    /// Loads the highlighted row (loudness-matched, including `Raw`) into the EQ host temporarily
    /// for live A/B listening, or stops listening if already live on that exact row.
    fn audition_highlighted(&mut self) {
        self.settle_compare_designs();
        let cursor = self.compare.cursor;
        if self.compare.auditioning == Some(cursor) {
            self.restore_audition_if_active();
            self.message = Some(format!(
                "Stopped live listening; {} is back to how it was.",
                self.eq_host_name()
            ));
            return;
        }
        let (eq, name) = if cursor == 0 {
            (
                crate::eq::EqSet {
                    preamp_db: self.compare.raw_preamp_db,
                    trim_db: [0.0, 0.0],
                    channels: [Vec::new(), Vec::new()],
                    fir: None,
                },
                preset_name::listen(0, "Raw"),
            )
        } else if let Some((method, design, _)) = self.compare.designs.get(cursor - 1) {
            (
                design.eq.clone(),
                preset_name::listen(cursor, method.preset_tag()),
            )
        } else {
            return;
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
                if self.compare.audition_applied.is_none() {
                    self.compare.audition_applied = Some(applied);
                }
                self.compare.auditioning = Some(cursor);
                self.compare.error = None;
                self.message = None;
            }
            Err(e) => self.compare.error = Some(format!("Auditioning {name}: {e:#}")),
        }
    }

    /// Reloads the live auditioned preset when tuning (`p/t/h/f/x`) finishes redesigning, so what
    /// the user hears always matches the updated curves on screen.
    fn refresh_audition_after_redesign(&mut self) {
        let Some(row) = self.compare.auditioning else {
            return;
        };
        let (eq, name) = if row == 0 {
            (
                crate::eq::EqSet {
                    preamp_db: self.compare.raw_preamp_db,
                    trim_db: [0.0, 0.0],
                    channels: [Vec::new(), Vec::new()],
                    fir: None,
                },
                preset_name::listen(0, "Raw"),
            )
        } else if let Some((method, design, _)) = self.compare.designs.get(row - 1) {
            (
                design.eq.clone(),
                preset_name::listen(row, method.preset_tag()),
            )
        } else {
            return;
        };
        let Ok(parent) = self.session().map(|s| s.dir().to_path_buf()) else {
            return;
        };
        if let Err(e) = self.system.load_temporary_eq(&eq, &name, &parent) {
            self.restore_audition_if_active();
            self.compare.error = Some(format!("Stopped live audition ({e:#})"));
        }
    }

    /// Restores the EQ host if temporary live auditioning (`l`) changed it.
    pub(super) fn restore_audition_if_active(&mut self) {
        let Some(audition) = self.compare.audition_applied.take() else {
            return;
        };
        self.compare.auditioning = None;
        let restore = if let Some(installed) = self.compare.applied().cloned() {
            self.system.reload_preset(&installed)
        } else {
            self.system.undo_eq(&audition).map(|_| ())
        };
        if let Err(e) = restore {
            self.compare.error = Some(format!("Could not restore {}: {e:#}", self.eq_host_name()));
        }
    }

    /// Starts sequential microphone verification for `methods` through the EQ host.
    fn start_verify_methods(&mut self, methods: Vec<CorrectionMethod>) {
        if methods.is_empty() || self.measure.responses.iter().any(Option::is_none) {
            return;
        }
        self.settle_compare_designs();
        self.restore_audition_if_active();
        if self.audio.is_none() {
            let (Some(mic), Some(sink)) = (self.mic().cloned(), self.sink().cloned()) else {
                self.compare.error =
                    Some("Need both a microphone and an output device connected to verify.".into());
                return;
            };
            self.audio = Some(self.system.audio(&mic, &sink));
        }
        let restore_applied = self.compare.applied().cloned();
        self.compare.verify_queue = Some(VerifyQueue {
            methods,
            index: 0,
            options_key: self.design_options.tuning_key(),
            restore_applied,
            temp_applied: None,
        });
        self.compare.error = None;
        self.message = None;
        self.run_next_verify_method();
    }

    fn run_next_verify_method(&mut self) {
        let method = match &self.compare.verify_queue {
            Some(q) => match q.methods.get(q.index) {
                Some(&m) => m,
                None => return,
            },
            None => return,
        };
        let Some(eq) = self.compare.design_for(method).map(|d| d.eq.clone()) else {
            self.abort_verify_if_running();
            return;
        };
        let parent = match self.session() {
            Ok(s) => s.dir().to_path_buf(),
            Err(e) => {
                self.compare.error = Some(format!("{e:#}"));
                self.abort_verify_if_running();
                return;
            }
        };
        let name = preset_name::verify(self.compare.row_of(method), method.preset_tag());
        match self.system.load_temporary_eq(&eq, &name, &parent) {
            Ok(applied) => {
                if let Some(q) = &mut self.compare.verify_queue {
                    q.temp_applied = Some(applied);
                }
            }
            Err(e) => {
                self.compare.error = Some(format!("Loading {}: {e:#}", method.label()));
                self.abort_verify_if_running();
                return;
            }
        }
        // Reset simulated mic to Position 1 for consistent verification across all methods.
        if let Some(state) = self.sim_state() {
            state.lock().expect("sim state lock poisoned").mic_position = 0;
        }
        self.measure.verify = [None, None];
        self.measure.verify_analyses = [None, None];
        self.measure.verify_both = None;
        self.start_sweeps(Purpose::Verify);
        if !self.measure.running() {
            // `pre_sweep_checks` rejected the run (e.g. mic gain off unity).
            self.abort_verify_if_running();
        }
    }

    /// Commits one completed verification method immediately (so cancelling mid-run never loses
    /// finished work) and advances to the next queued method if any.
    pub(super) fn finish_verify_step(&mut self) {
        let (method, options_key) = match &self.compare.verify_queue {
            Some(q) => match q.methods.get(q.index) {
                Some(&m) => (m, q.options_key),
                None => return,
            },
            None => return,
        };
        let Some(design) = self.compare.design_for(method).cloned() else {
            self.abort_verify_if_running();
            return;
        };
        let ([Some(ml), Some(mr)], [Some(vl), Some(vr)], [Some(al), Some(ar)]) = (
            &self.measure.responses,
            &self.measure.verify,
            &self.measure.verify_analyses,
        ) else {
            self.abort_verify_if_running();
            return;
        };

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
        self.compare.insert_verified(VerifiedEntry {
            method,
            options_key,
            legacy: false,
            score,
            design,
            verify: [vl.clone(), vr.clone()],
            analyses: [al.clone(), ar.clone()],
            verify_both,
        });
        self.write_summary_file();
        self.save_session_info();

        let done = if let Some(q) = &mut self.compare.verify_queue {
            q.index += 1;
            q.index >= q.methods.len()
        } else {
            return;
        };
        if !done {
            self.run_next_verify_method();
            return;
        }

        let Some(q) = self.compare.verify_queue.take() else {
            return;
        };
        self.restore_after_verify(q.restore_applied.as_ref(), q.temp_applied.as_ref());
    }

    /// Cancels an active verification queue while preserving all methods already verified.
    pub(super) fn abort_verify_if_running(&mut self) {
        let Some(q) = self.compare.verify_queue.take() else {
            return;
        };
        self.restore_after_verify(q.restore_applied.as_ref(), q.temp_applied.as_ref());
    }

    fn restore_after_verify(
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
            self.compare.error = Some(format!("Could not restore {}: {e:#}", self.eq_host_name()));
        }
    }

    /// Installs checked `[x]` method(s) (or the highlighted method when none are checked) into
    /// the EQ host: primary becomes autoload and writes root session files, extras are saved
    /// alongside it cleanly.
    fn install_selection(&mut self) {
        self.settle_compare_designs();
        let indices = self.compare.install_picks();
        if indices.is_empty() {
            self.message = Some(
                "Move to a correction method (↓) or check one with Space before pressing a to install."
                    .into(),
            );
            return;
        }
        if self.installed_as_picked() {
            // Listening to it stops: what plays is the installed preset.
            self.restore_audition_if_active();
            let name = self
                .compare
                .applied()
                .map_or_else(String::new, |a| a.preset_name.clone());
            self.message = Some(format!(
                "{name} is already installed in {}. Nothing changed.",
                self.eq_host_name()
            ));
            return;
        }

        let picks: Vec<(CorrectionMethod, Design)> = indices
            .into_iter()
            .filter_map(|i| self.compare.designs.get(i).map(|(m, d, _)| (*m, d.clone())))
            .collect();
        let Some((primary_method, primary_design)) = picks.first().cloned() else {
            return;
        };
        let Some(sink) = self.sink().cloned() else {
            self.compare.error = Some("no output device selected".into());
            return;
        };
        let parent = match self.session() {
            Ok(s) => s.dir().to_path_buf(),
            Err(e) => {
                self.set_error(&e);
                return;
            }
        };

        self.design = Some(primary_design.clone());
        self.design_options.method = primary_method;
        self.write_design_files(&primary_design);
        self.write_summary_file();
        self.save_session_info();

        // The number again, in case another install happened since Compare opened.
        self.refresh_next_preset();
        let names = self.install_names();
        let Some((_, primary_name)) = names.first() else {
            return;
        };
        match self
            .system
            .apply_eq(&primary_design.eq, primary_name, &parent, &sink)
        {
            Ok(applied) => {
                let persist = !self.simulated();
                let today = chrono::Local::now().format("%Y-%m-%d").to_string();
                let target_tag = self.target_preset_tag();
                self.preset_ledger.record(
                    primary_name,
                    crate::preset_meta::PresetRecord {
                        sink_name: sink.name.clone(),
                        sink_description: sink.description.clone(),
                        method: Some(primary_method.label().to_owned()),
                        target: Some(target_tag.clone()),
                        created: Some(today.clone()),
                    },
                    persist,
                );
                self.compare.error = None;
                let mut extras = Vec::new();
                for ((method, design), (_, name)) in picks.iter().zip(&names).skip(1) {
                    match self.system.save_named_preset(&design.eq, name) {
                        Ok(_) => {
                            self.preset_ledger.record(
                                name,
                                crate::preset_meta::PresetRecord {
                                    sink_name: sink.name.clone(),
                                    sink_description: sink.description.clone(),
                                    method: Some(method.label().to_owned()),
                                    target: Some(target_tag.clone()),
                                    created: Some(today.clone()),
                                },
                                persist,
                            );
                            extras.push((*method, name.clone()));
                        }
                        Err(e) => {
                            self.compare.error = Some(format!("Saving {name}: {e:#}"));
                            break;
                        }
                    }
                }
                self.compare.audition_applied = None;
                self.compare.auditioning = None;
                self.compare.install = InstallState::Installed {
                    applied,
                    method: Some(primary_method),
                    extras,
                    options_key: Some(self.design_options.tuning_key()),
                };
                self.refresh_next_preset();
                self.compare.files_dirty = false;
                self.compare.quit_guard = false;
                self.message = None;
            }
            Err(e) => self.compare.error = Some(format!("{e:#}")),
        }
    }

    /// Reads the number the next install's presets take from the EQ host's presets, with
    /// today's date ([`CompareState::next_preset`]).
    pub(super) fn refresh_next_preset(&mut self) {
        let names = self.system.preset_names();
        let number = preset_name::next_number(names.iter().map(String::as_str));
        self.compare.next_preset = Some((number, chrono::Local::now().date_naive()));
    }

    /// The presets `a` would install now, the one it loads first: each method with its
    /// preset's name, `CS-07-261202-03-HighResFIR-Natural`. Empty on Raw with nothing checked.
    #[must_use]
    pub fn install_names(&self) -> Vec<(CorrectionMethod, String)> {
        let Some((number, date)) = self.compare.next_preset else {
            return Vec::new();
        };
        self.compare
            .install_picks()
            .into_iter()
            .filter_map(|i| {
                let (method, _, _) = self.compare.designs.get(i)?;
                let tag = self.method_preset_tag(*method);
                Some((*method, preset_name::installed(number, date, i + 1, &tag)))
            })
            .collect()
    }

    /// Whether `a` would install what is installed now: the same methods with the same tuning.
    #[must_use]
    pub fn installed_as_picked(&self) -> bool {
        let InstallState::Installed {
            method: Some(method),
            extras,
            options_key,
            ..
        } = &self.compare.install
        else {
            return false;
        };
        let picks: Vec<CorrectionMethod> = self
            .compare
            .install_picks()
            .into_iter()
            .filter_map(|i| self.compare.designs.get(i).map(|(m, _, _)| *m))
            .collect();
        let Some((first, rest)) = picks.split_first() else {
            return false;
        };
        first == method
            && *options_key == Some(self.design_options.tuning_key())
            && rest.len() == extras.len()
            && rest.iter().all(|m| extras.iter().any(|(e, _)| e == m))
    }

    /// `D`: lists CorrectSound's presets in the EQ host that nothing uses now, this session's
    /// included, and asks whether to delete them ([`Self::answer_delete_presets`]).
    pub(super) fn ask_delete_presets(&mut self) {
        if self.devices.as_ref().is_none_or(|d| d.eq_host.is_none()) {
            self.message = Some("No EQ program was found to delete presets from.".into());
            return;
        }
        // Listening stops first: the preset loaded for it is one to delete, not one in use.
        self.restore_audition_if_active();
        match self.system.unused_presets() {
            Ok(found) if found.is_empty() => {
                self.compare.error = None;
                self.message = Some(deleted_presets_message(&found, self.eq_host_name()));
            }
            Ok(found) => {
                self.compare.error = None;
                self.message = None;
                self.compare.delete_confirm = Some(found);
            }
            Err(e) => self.compare.error = Some(format!("Could not list the presets: {e:#}")),
        }
    }

    /// The key after `D`: `y` deletes the presets it listed, any other key keeps them.
    pub(super) fn answer_delete_presets(&mut self, code: KeyCode) {
        let Some(agreed) = self.compare.delete_confirm.take() else {
            return;
        };
        if code != KeyCode::Char('y') {
            self.message = Some("Nothing was deleted.".into());
            return;
        }
        match self.system.delete_unused_presets(&agreed) {
            Ok(done) => {
                let persist = !self.simulated();
                self.preset_ledger
                    .remove_many(done.deleted.iter().map(String::as_str), persist);
                // What the screen says is saved in the EQ host must still be there.
                if let InstallState::Installed { extras, .. } = &mut self.compare.install {
                    extras.retain(|(_, name)| !done.deleted.contains(name));
                }
                self.compare
                    .exported_presets
                    .retain(|name| !done.deleted.contains(name));
                self.refresh_next_preset();
                if self.overlay == Some(super::Overlay::Presets) {
                    self.refresh_presets();
                }
                self.compare.error = None;
                self.message = Some(deleted_presets_message(&done, self.eq_host_name()));
            }
            Err(e) => {
                let msg = format!("Could not delete the presets: {e:#}");
                if self.overlay == Some(super::Overlay::Presets) {
                    self.message = Some(msg);
                } else {
                    self.compare.error = Some(msg);
                }
            }
        }
    }

    /// Rolls the EQ host back to how it was before installation.
    fn roll_back(&mut self) {
        let InstallState::Installed { applied, .. } = &self.compare.install else {
            return;
        };
        match self.system.undo_eq(applied) {
            Ok(done) => {
                self.compare.install = InstallState::RolledBack(done);
                self.compare.audition_applied = None;
                self.compare.auditioning = None;
                self.compare.error = None;
                self.message = None;
            }
            Err(e) => self.compare.error = Some(format!("Could not roll back: {e:#}")),
        }
    }

    /// Exports all 3 loudness-matched methods into `<session>/methods/<slug>/`, updates root
    /// canonical files for the primary pick, and saves `CS-Compare-<row>-<Method>-<Target>` presets
    /// in the EQ host if one is running (without changing autoload or active preset).
    fn export_all_methods(&mut self) {
        self.settle_compare_designs();
        if self.compare.designs.is_empty() {
            return;
        }
        self.write_primary_files();
        let all: Vec<(CorrectionMethod, Design)> = self
            .compare
            .designs
            .iter()
            .map(|(m, d, _)| (*m, d.clone()))
            .collect();
        let header_base = self.report_header();
        let curiosities = crate::insights::text(&self.curiosities);
        let export_res = (|| -> Result<PathBuf> {
            let session = self.session()?;
            let methods_dir = session.dir().join("methods");
            for (method, design) in &all {
                let dir = methods_dir.join(method.slug());
                crate::files::create_dir_all(&dir)?;
                if let Some(stereo) = design.eq.exported_fir_samples() {
                    crate::session::write_stereo_wav(&dir.join("CorrectSound.irs"), &stereo)?;
                    let json = serde_json::to_string_pretty(&export::easyeffects_convolver_preset(
                        "CorrectSound",
                    ))
                    .unwrap_or_default();
                    crate::files::write(dir.join("CorrectSound.json"), json)?;
                } else {
                    crate::files::write(dir.join("left.txt"), export::apo_text(&design.eq, 0))?;
                    crate::files::write(dir.join("right.txt"), export::apo_text(&design.eq, 1))?;
                    let json =
                        serde_json::to_string_pretty(&export::easyeffects_preset(&design.eq))
                            .unwrap_or_default();
                    crate::files::write(dir.join("CorrectSound.json"), json)?;
                }
                let report = format!("{}\n{curiosities}", export::report(design, &header_base));
                crate::files::write(dir.join("report.txt"), report)?;
            }
            Ok(methods_dir)
        })();

        match export_res {
            Ok(dir) => {
                self.compare.exported_dir = Some(dir);
                self.compare.files_dirty = false;
                self.compare.quit_guard = false;
                self.compare.error = None;
            }
            Err(e) => {
                self.compare.error = Some(format!("Exporting files: {e:#}"));
                return;
            }
        }

        if self.can_apply() {
            let persist = !self.simulated();
            let sink_info = self.sink().map(|s| (s.name.clone(), s.description.clone()));
            let today = chrono::Local::now().format("%Y-%m-%d").to_string();
            let target_tag = self.target_preset_tag();
            let mut names = Vec::with_capacity(all.len());
            for (method, design) in &all {
                let row = self.compare.row_of(*method);
                let name = preset_name::compare(row, &self.method_preset_tag(*method));
                match self.system.save_named_preset(&design.eq, &name) {
                    Ok(_) => {
                        if let Some((ref sink_name, ref sink_description)) = sink_info {
                            self.preset_ledger.record(
                                &name,
                                crate::preset_meta::PresetRecord {
                                    sink_name: sink_name.clone(),
                                    sink_description: sink_description.clone(),
                                    method: Some(method.label().to_owned()),
                                    target: Some(target_tag.clone()),
                                    created: Some(today.clone()),
                                },
                                persist,
                            );
                        }
                        names.push(name);
                    }
                    Err(e) => {
                        self.compare.error = Some(format!("Exporting {name}: {e:#}"));
                        return;
                    }
                }
            }
            self.compare.exported_presets = names;
        }
        self.save_session_info();
        self.message = None;
    }

    fn report_header(&self) -> String {
        format!(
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
        )
    }

    /// Writes canonical root session files for the primary method plus `benchmark-summary.txt`.
    fn write_primary_files(&mut self) {
        let key = self.design_options.tuning_key();
        let Some(idx) = self.compare.primary_index(key) else {
            return;
        };
        let Some((_, design, _)) = self.compare.designs.get(idx) else {
            return;
        };
        let design = design.clone();
        self.write_design_files(&design);
        self.write_summary_file();
        self.compare.files_dirty = false;
    }

    fn write_summary_file(&mut self) {
        let Some(raw) = self.compare.raw.clone() else {
            return;
        };
        let scores = self.compare.active_scores(self.design_options.tuning_key());
        if scores.is_empty() {
            return;
        }
        let text = summary_text(&raw, &scores);
        if let Ok(session) = self.session()
            && session.write("benchmark-summary.txt", &text).is_ok()
        {
            self.compare.summary_path = Some(session.dir().join("benchmark-summary.txt"));
        }
    }

    /// Writes `CorrectSound.*`, `report.txt`, and response CSVs for `design` into the session.
    fn write_design_files(&mut self, design: &Design) {
        let header = self.report_header();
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
            Ok(w) => self.compare.written = w,
            Err(e) => self.compare.error = Some(format!("{e:#}")),
        }
    }

    /// Scans `dir` for saved `verify-<method>-{left,right[,both]}-capture.wav` files on `review`
    /// and analyses them in the background against the session's designs.
    pub(super) fn start_saved_verify_load(&mut self, dir: &Path, has_saved_options: bool) {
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
        let available: Vec<(CorrectionMethod, &'static str)> = CorrectionMethod::ALL
            .iter()
            .copied()
            .filter_map(|m| {
                let slug = m.slug();
                if names.contains(&format!("verify-{slug}-left-capture.wav"))
                    && names.contains(&format!("verify-{slug}-right-capture.wav"))
                {
                    return Some((m, slug));
                }
                m.legacy_slugs().iter().copied().find_map(|legacy_slug| {
                    (names.contains(&format!("verify-{legacy_slug}-left-capture.wav"))
                        && names.contains(&format!("verify-{legacy_slug}-right-capture.wav")))
                    .then_some((m, legacy_slug))
                })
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
        let options_key = self.design_options.tuning_key();
        let designs: Vec<(CorrectionMethod, Design)> = self
            .compare
            .designs
            .iter()
            .map(|(m, d, _)| (*m, d.clone()))
            .collect();
        let dir = dir.to_path_buf();
        let legacy = !has_saved_options;

        self.compare.loading_saved = true;
        self.saved_verify_job = Some(crate::background::spawn(move || {
            let sweep = crate::dsp::sweep::Sweep::new(crate::dsp::sweep::SweepParams::default());
            let decoded: Vec<_> = crate::background::map(available, |(method, slug)| {
                let load_ch = |ch: &str| -> Option<SweepAnalysis> {
                    let rec = crate::session::read_wav(
                        &dir.join(format!("verify-{slug}-{ch}-capture.wav")),
                    )
                    .ok()?;
                    SweepAnalysis::analyze(&sweep, &rec, crate::dsp::sweep::IrWindow::default())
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
                entries.push(VerifiedEntry {
                    method,
                    options_key,
                    legacy,
                    score,
                    design: design.clone(),
                    verify: [vl, vr],
                    analyses: [al, ar],
                    verify_both,
                });
            }
            LoadedVerifications {
                generation,
                entries,
            }
        }));
    }

    /// Collects a finished background saved-verification reload on `review`.
    pub(super) fn poll_saved_verify(&mut self) {
        let finished = match &self.saved_verify_job {
            Some(rx) => match rx.try_recv() {
                Ok(payload) => Some(Ok(payload)),
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(Err(())),
            },
            None => None,
        };
        let Some(outcome) = finished else { return };
        self.saved_verify_job = None;
        self.compare.loading_saved = false;
        let Ok(loaded) = outcome else { return };
        if loaded.generation != self.measure.generation {
            return;
        }
        for entry in loaded.entries {
            self.compare.insert_verified(entry);
        }
        // Highlight the best verified method if the user hasn't moved away yet.
        let key = self.design_options.tuning_key();
        let scores = self.compare.active_scores(key);
        if let Some((best, _)) = recommendation(&scores) {
            self.compare.cursor = best + 1;
            self.sync_active_design();
        }
    }

    /// What to tell the user on the way out, a sentence a line: where the measurement is saved
    /// and how to open it again, and whether the EQ stays installed.
    #[must_use]
    pub fn exit_summary(&self) -> Vec<String> {
        let mut lines = Vec::new();
        let host = self.eq_host_name();
        match &self.compare.install {
            InstallState::Installed { applied: a, .. } => {
                let auto = match &a.autoload {
                    Some(output) => format!(", and loads it by itself for {output}"),
                    None => String::new(),
                };
                let extras = match self.compare.extra_installed() {
                    [] => String::new(),
                    saved => format!(
                        " Also saved: {}.",
                        saved
                            .iter()
                            .map(|(_, name)| name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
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
        if let Some(dir) = &self.compare.exported_dir {
            lines.push(format!(
                "Exported all {} methods to {}.",
                self.compare.designs.len(),
                dir.display()
            ));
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
}

/// What deleting the unused presets did (or, with nothing to delete, found), for the user:
/// "Deleted 28 presets and 12 FIR filter files from EasyEffects. CS-07-261202-03-HighResFIR-Natural
/// stays: it is still in use."
fn deleted_presets_message(done: &PresetCleanup, host: &str) -> String {
    let presets = count(done.deleted.len(), "preset", "presets");
    let files = count(
        done.filter_files.len(),
        "FIR filter file",
        "FIR filter files",
    );
    let what = match (done.deleted.is_empty(), done.filter_files.is_empty()) {
        (true, true) => format!("CorrectSound has nothing in {host} that could be deleted"),
        (false, true) => format!("Deleted {presets} from {host}"),
        (true, false) => format!("Deleted {files} from {host}"),
        (false, false) => format!("Deleted {presets} and {files} from {host}"),
    };
    match done.kept.as_slice() {
        [] => format!("{what}."),
        [one] => format!("{what}. {one} stays: it is still in use."),
        more => format!("{what}. {} stay: they are still in use.", more.join(", ")),
    }
}

/// "1 preset", "3 presets".
fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}
