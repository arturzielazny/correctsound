//! Target curve and the frequency range the correction applies to.

use std::fmt;
use std::str::FromStr;

use anyhow::bail;
use serde::{Deserialize, Serialize};

use super::method::CorrectionMethod;
use crate::dsp::spectrum::{
    GRID_HIGH_HZ, GRID_LOW_HZ, POINTS_PER_OCTAVE, Response, octave_average_db,
};

/// Named target-curve profiles combining bass warmth and treble slope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum TargetPreset {
    /// Neutral straight slope (−0.5 dB/oct, no bass shelf): studio-monitor balance.
    Studio,
    /// Harman-inspired living-room balance (+3 dB smooth bass shelf below 120 Hz, −0.5 dB/oct).
    #[default]
    Natural,
    /// Fuller low-end warmth for quiet/moderate listening (+5 dB shelf below 130 Hz, −0.75 dB/oct).
    Warm,
}

impl TargetPreset {
    /// All target presets in cycle order.
    pub const ALL: &'static [Self] = &[Self::Studio, Self::Natural, Self::Warm];

    /// Short display name shown in the UI and reports.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Studio => "Studio",
            Self::Natural => "Natural",
            Self::Warm => "Warm",
        }
    }

    /// Concise UI tag describing the bass shelf.
    #[must_use]
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Studio => "Studio (0 dB)",
            Self::Natural => "Natural (+3 dB)",
            Self::Warm => "Warm (+5 dB)",
        }
    }

    /// Lowercase ASCII identifier for CLI flags.
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Studio => "studio",
            Self::Natural => "natural",
            Self::Warm => "warm",
        }
    }

    /// Low-frequency shelf boost in dB (0 dB for [`Self::Studio`]).
    #[must_use]
    pub const fn bass_shelf_db(self) -> f64 {
        match self {
            Self::Studio => 0.0,
            Self::Natural => 3.0,
            Self::Warm => 5.0,
        }
    }

    /// Half-boost corner frequency of the smooth bass shelf, Hz.
    #[must_use]
    pub const fn bass_shelf_hz(self) -> f64 {
        match self {
            Self::Studio | Self::Natural => 120.0,
            Self::Warm => 130.0,
        }
    }

    /// Default broadband tilt (dB/octave) paired with this preset.
    #[must_use]
    pub const fn default_tilt(self) -> f64 {
        match self {
            Self::Studio | Self::Natural => -0.5,
            Self::Warm => -0.75,
        }
    }

    /// Next preset in [`Self::ALL`], wrapping around.
    #[must_use]
    pub fn next(self) -> Self {
        let i = Self::ALL.iter().position(|&p| p == self).unwrap_or(0);
        Self::ALL[(i + 1) % Self::ALL.len()]
    }

    /// Previous preset in [`Self::ALL`], wrapping around.
    #[must_use]
    pub fn prev(self) -> Self {
        let i = Self::ALL.iter().position(|&p| p == self).unwrap_or(0);
        Self::ALL[(i + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

impl fmt::Display for TargetPreset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.slug())
    }
}

impl FromStr for TargetPreset {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "studio" | "flat" => Ok(Self::Studio),
            "natural" | "harman" => Ok(Self::Natural),
            "warm" => Ok(Self::Warm),
            other => {
                bail!("unknown target preset {other:?}; expected one of: studio, natural, warm")
            }
        }
    }
}

/// User-adjustable design options.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DesignOptions {
    /// Target-curve preset (Studio, Natural, Warm), setting bass warmth and default tilt.
    #[serde(default)]
    pub target_preset: TargetPreset,
    /// Target slope in dB per octave, pivoting at 1 kHz (0 = flat).
    pub tilt_db_per_oct: f64,
    /// Highest corrected frequency; `None`: each speaker's treble limit.
    pub high_limit_hz: Option<f64>,
    /// Filters per channel; `None`: chosen per channel (see `fit::fit_auto`).
    pub max_filters: Option<usize>,
    /// Correction algorithm to run.
    #[serde(default)]
    pub method: CorrectionMethod,
}

impl Default for DesignOptions {
    fn default() -> Self {
        let target_preset = TargetPreset::default();
        Self {
            target_preset,
            tilt_db_per_oct: target_preset.default_tilt(),
            high_limit_hz: None,
            max_filters: None,
            method: CorrectionMethod::default(),
        }
    }
}

/// Hashable key for the shared tuning options (`TargetPreset`, `Tilt`, `High limit`,
/// `Filters`), ignoring `method` so cached verification captures match across method rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TuningKey {
    pub target_preset: TargetPreset,
    pub tilt_hundredths: i32,
    pub high_limit_hz_round: Option<u32>,
    pub max_filters: Option<usize>,
}

impl DesignOptions {
    /// Canonical key of the shared tuning parameters (excluding [`Self::method`]).
    #[must_use]
    pub fn tuning_key(&self) -> TuningKey {
        TuningKey {
            target_preset: self.target_preset,
            tilt_hundredths: (self.tilt_db_per_oct * 100.0).round() as i32,
            high_limit_hz_round: self.high_limit_hz.map(|h| h.round().max(0.0) as u32),
            max_filters: self.max_filters,
        }
    }

    /// "auto" or the frequency, for display.
    #[must_use]
    pub fn high_limit_label(&self) -> String {
        self.high_limit_hz
            .map_or_else(|| "auto".to_owned(), |h| format!("{h:.0} Hz"))
    }

    /// "auto" or the count, for display.
    #[must_use]
    pub fn filters_label(&self) -> String {
        self.max_filters
            .map_or_else(|| "auto".to_owned(), |n| n.to_string())
    }
}

/// Selectable high limits on the result screen (`None` = automatic).
pub const HIGH_LIMIT_PRESETS: [Option<f64>; 5] = [
    None,
    Some(300.0),
    Some(2_000.0),
    Some(10_000.0),
    Some(20_000.0),
];

/// Searching up from here, the first frequency where the octave-averaged response falls
/// [`ROLLOFF_DB`] under target is the speaker's treble limit (automatic high limit).
const TREBLE_SEARCH_FROM_HZ: f64 = 2_000.0;

/// Band over which the reference level is taken.
pub const REFERENCE_BAND: (f64, f64) = (300.0, 3_000.0);

/// Below the bass limit, room resonances are still cut down to this frequency.
pub const CUT_FLOOR_HZ: f64 = 25.0;

/// The target and correction range for one channel.
///
/// Below `low_hz` (the speaker's −6 dB bass limit) the target rolls off smoothly along a
/// fitted Butterworth high-pass curve matching the speaker's natural enclosure slope (12–24
/// dB/oct), and only peaks above it are cut: reducing sub-bass boom without asking the
/// woofer for extra excursion or creating a step at `low_hz`.
fn default_shelf_hz() -> f64 {
    120.0
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Target {
    pub reference_db: f64,
    pub tilt_db_per_oct: f64,
    /// Smooth low-end bass shelf boost in dB (0 for Studio, +3 Natural, +5 Warm).
    #[serde(default)]
    pub bass_shelf_db: f64,
    /// Half-boost corner frequency of the smooth bass shelf, Hz.
    #[serde(default = "default_shelf_hz")]
    pub bass_shelf_hz: f64,
    pub low_hz: f64,
    pub high_hz: f64,
    /// Smooth −3 dB corner frequency (Hz) of the speaker's natural bass roll-off (`0` when
    /// full-range down to `CUT_FLOOR_HZ`).
    #[serde(default)]
    pub rolloff_fc_hz: f64,
    /// Butterworth filter order of the bass roll-off (`2.0` = 12 dB/oct sealed .. `4.0` = 24
    /// dB/oct ported).
    #[serde(default)]
    pub rolloff_order: f64,
    /// Sampled smooth roll-off curve below `low_hz` as `(Hz, dB SPL)`, ascending (kept for
    /// `cut_only` detection and serialisation compatibility).
    #[serde(default)]
    pub roll_off: Vec<(f64, f64)>,
}

impl Target {
    /// Un-shelved reference slope in dB at `freq` (used to detect the speaker's physical
    /// low/high roll-off independently of user bass warmth).
    #[must_use]
    pub fn slope_db_at(&self, freq: f64) -> f64 {
        self.reference_db + self.tilt_db_per_oct * (freq / 1000.0).log2()
    }

    /// Smooth bass shelf boost (dB) at `freq`: full `bass_shelf_db` well below `bass_shelf_hz`,
    /// half at `bass_shelf_hz`, and near 0 dB in the midrange (`> 300 Hz`).
    #[must_use]
    pub fn bass_shelf_at(&self, freq: f64) -> f64 {
        if self.bass_shelf_db.abs() < 1e-9 || self.bass_shelf_hz <= 0.0 {
            return 0.0;
        }
        let x = (freq / self.bass_shelf_hz).log2();
        self.bass_shelf_db / (1.0 + (2.5 * x).exp())
    }

    /// Passband target level in dB at `freq` (including bass shelf, before speaker roll-off).
    #[must_use]
    pub fn passband_db_at(&self, freq: f64) -> f64 {
        self.slope_db_at(freq) + self.bass_shelf_at(freq)
    }

    /// Passband target level with any positive low-end lift (`bass_shelf` + negative-tilt gain
    /// above `reference_db`) tapered smoothly to zero across `[0.80·low_hz .. 1.35·low_hz]` when
    /// the speaker rolls off in the bass, so sub-bass room modes below `low_hz` are cut down to
    /// the speaker's actual enclosure roll-off rather than a shelf-boosted target the woofer
    /// cannot reach.
    fn effective_passband_db_at(&self, freq: f64, has_rolloff: bool) -> f64 {
        let pass = self.passband_db_at(freq);
        if !has_rolloff || pass <= self.reference_db {
            return pass;
        }
        let lo = self.low_hz * 0.80;
        let hi = self.low_hz * 1.35;
        let w = if freq <= lo {
            0.0
        } else if freq >= hi || hi <= lo {
            1.0
        } else {
            let t = (freq - lo) / (hi - lo);
            0.5 - 0.5 * (std::f64::consts::PI * t).cos()
        };
        self.reference_db + (pass - self.reference_db) * w
    }

    /// Natural speaker high-pass attenuation (dB, ≥ 0) at `freq`, smooth (`C∞`) across `low_hz`.
    fn rolloff_drop_db(&self, freq: f64) -> f64 {
        if self.rolloff_fc_hz <= 0.0 || self.rolloff_order <= 0.0 {
            return 0.0;
        }
        let f = freq.max(1.0);
        let ratio = (self.rolloff_fc_hz / f).powf(2.0 * self.rolloff_order);
        10.0 * (1.0 + ratio).log10()
    }

    /// Target level in dB at `freq`: smoothly rolls off below the speaker's natural bass knee.
    #[must_use]
    pub fn db_at(&self, freq: f64) -> f64 {
        let has_rolloff = self.rolloff_fc_hz > 0.0 && self.rolloff_order > 0.0;
        if has_rolloff {
            return self.effective_passband_db_at(freq, true) - self.rolloff_drop_db(freq);
        }
        // Fallback for legacy deserialised targets that only stored `roll_off` points.
        if !self.roll_off.is_empty() && freq < self.low_hz {
            return interpolate(&self.roll_off, freq);
        }
        self.passband_db_at(freq)
    }

    /// True in the main correction range (cuts and boosts).
    #[must_use]
    pub fn in_range(&self, freq: f64) -> bool {
        (self.low_hz..=self.high_hz).contains(&freq)
    }

    /// True below the bass limit where resonances are still cut (no boosts).
    #[must_use]
    pub fn cut_only(&self, freq: f64) -> bool {
        !self.roll_off.is_empty() && (self.cut_floor_hz()..self.low_hz).contains(&freq)
    }

    /// Lowest frequency any filter acts on.
    #[must_use]
    pub fn cut_floor_hz(&self) -> f64 {
        if self.roll_off.is_empty() {
            self.low_hz
        } else {
            CUT_FLOOR_HZ.min(self.low_hz)
        }
    }

    /// Builds the target for a fit-smoothed response.
    ///
    /// The reference level is the channel's own mean over [`REFERENCE_BAND`]; level
    /// differences between channels are handled separately by a trim. The range starts
    /// at the speaker's bass limit, found from the octave-averaged response.
    #[must_use]
    pub fn for_response(fit: &Response, options: &DesignOptions) -> Self {
        let mut t = Self {
            reference_db: fit.mean_between(REFERENCE_BAND.0, REFERENCE_BAND.1),
            tilt_db_per_oct: options.tilt_db_per_oct,
            bass_shelf_db: options.target_preset.bass_shelf_db(),
            bass_shelf_hz: options.target_preset.bass_shelf_hz(),
            low_hz: GRID_LOW_HZ,
            high_hz: GRID_HIGH_HZ,
            rolloff_fc_hz: 0.0,
            rolloff_order: 0.0,
            roll_off: Vec::new(),
        };
        if let Some(r) = rolloff(fit, &t) {
            t.low_hz = r.max(GRID_LOW_HZ);
        }
        t.high_hz = match options.high_limit_hz {
            Some(h) if h.is_finite() => h.clamp(CUT_FLOOR_HZ, GRID_HIGH_HZ),
            _ => treble_limit(fit, &t),
        };
        if t.low_hz > CUT_FLOOR_HZ {
            let smooth = octave_average_db(fit, 1.0);
            let (fc, order, pts) = fit_smooth_rolloff(fit, &smooth, &t);
            t.rolloff_fc_hz = fc;
            t.rolloff_order = order;
            t.roll_off = pts;
        }
        t
    }
}

/// Bounds on the speaker's fitted low-frequency roll-off slope (dB/octave): 12 dB/oct = 2nd-order
/// sealed enclosure, 24 dB/oct = 4th-order ported enclosure.
const ROLLOFF_SLOPE_MIN: f64 = 12.0;
const ROLLOFF_SLOPE_MAX: f64 = 24.0;
/// Fallback slope when the measurement has too few points below `low_hz` to estimate one.
const ROLLOFF_SLOPE_DEFAULT: f64 = 18.0;

/// Fits a smooth Butterworth high-pass roll-off `(fc_hz, order, sampled_points)` matching the
/// speaker's physical `−6 dB` bass limit at `target.low_hz` and rolling off monotonically at its
/// measured enclosure slope (12–24 dB/oct) without being pulled upward by sub-bass room modes or
/// bleeding artificial attenuation into the upper-bass passband.
fn fit_smooth_rolloff(
    fit: &Response,
    smooth_1oct: &[f64],
    target: &Target,
) -> (f64, f64, Vec<(f64, f64)>) {
    // `rolloff()` locates `low_hz` where the speaker sits `ROLLOFF_DB` (6 dB) below flat
    // `reference_db`. Anchoring the Butterworth attenuation to `ROLLOFF_DB` at `low_hz` keeps
    // `(fc, order)` equal to the speaker's true physical enclosure roll-off (invariant to both
    // `TargetPreset` and `tilt_db_per_oct`) so upper-bass passband punch is preserved.
    let knee_spl = target.reference_db - ROLLOFF_DB;
    // Use the 70th-percentile slope (lower 30th-percentile response envelope) below `low_hz` so
    // a booming sub-bass room mode (like a +13 dB mode at 45 Hz) cannot drag the target upward.
    let mut slopes: Vec<f64> = fit
        .freqs
        .iter()
        .zip(smooth_1oct)
        .filter(|&(&f, _)| f >= GRID_LOW_HZ && f <= target.low_hz * 0.80)
        .filter_map(|(&f, &d)| {
            let oct = (target.low_hz / f).log2();
            let extra_drop = knee_spl - d;
            (oct > 0.2).then(|| extra_drop / oct)
        })
        .collect();
    let slope = if slopes.is_empty() {
        ROLLOFF_SLOPE_DEFAULT
    } else {
        slopes.sort_by(f64::total_cmp);
        let idx = ((slopes.len() as f64 * 0.70).floor() as usize).min(slopes.len() - 1);
        slopes[idx].clamp(ROLLOFF_SLOPE_MIN, ROLLOFF_SLOPE_MAX)
    };
    let order = slope / 6.0;
    let ratio_at_knee = (crate::dsp::db_to_power(ROLLOFF_DB) - 1.0).max(1.0);
    let fc = target.low_hz * ratio_at_knee.powf(1.0 / (2.0 * order));

    let pts: Vec<(f64, f64)> = fit
        .freqs
        .iter()
        .copied()
        .filter(|&f| f >= GRID_LOW_HZ && f <= target.low_hz)
        .map(|f| {
            let drop = 10.0 * (1.0 + (fc / f.max(1.0)).powf(2.0 * order)).log10();
            (f, target.effective_passband_db_at(f, true) - drop)
        })
        .collect();
    (fc, order, pts)
}

/// The speaker's treble limit: above it the octave-averaged response stays more than
/// [`ROLLOFF_DB`] below target all the way to the top (a roll-off, unlike a broad dip it
/// recovers from); the top of the grid when it never does. Not below
/// [`TREBLE_SEARCH_FROM_HZ`]. Up to there the whole passband is corrected (with wide
/// filters only, above 5 kHz).
fn treble_limit(response: &Response, target: &Target) -> f64 {
    let dev: Vec<f64> = response
        .freqs
        .iter()
        .zip(octave_average_db(response, 1.0))
        .map(|(&f, d)| d - target.slope_db_at(f))
        .collect();
    let last_ok = response
        .freqs
        .iter()
        .zip(&dev)
        .rposition(|(_, d)| *d >= -ROLLOFF_DB);
    match last_ok {
        Some(i) if i + 1 < response.freqs.len() => response.freqs[i + 1].max(TREBLE_SEARCH_FROM_HZ),
        _ => GRID_HIGH_HZ,
    }
}

/// Linear interpolation in log frequency over ascending `(Hz, dB)` points, held at the ends.
fn interpolate(points: &[(f64, f64)], freq: f64) -> f64 {
    match points.iter().position(|p| p.0 >= freq) {
        None => points.last().map_or(0.0, |p| p.1),
        Some(0) => points[0].1,
        Some(i) => {
            let (a, b) = (points[i - 1], points[i]);
            let t = (freq / a.0).ln() / (b.0 / a.0).ln();
            a.1 + (b.1 - a.1) * t
        }
    }
}

/// Searching down from here, the speaker's low-frequency limit is where the response stays
/// [`ROLLOFF_DB`] below reference all the way down to [`GRID_LOW_HZ`].
const ROLLOFF_SEARCH_FROM_HZ: f64 = 200.0;
const ROLLOFF_DB: f64 = 6.0;

/// The speaker's bass limit: below it the asymmetric half-octave 75th-percentile envelope stays
/// more than [`ROLLOFF_DB`] below [`Target::reference_db`] all the way down to [`GRID_LOW_HZ`]
/// (a genuine enclosure roll-off, unlike a 60–150 Hz room/SBIR cancellation dip that recovers
/// below it).
///
/// Over the asymmetric 0.5-octave window `[f·2^(-0.375) .. f·2^(+0.125)]`, 75% of the window lies
/// below `f` and 25% above `f`, so on any monotonic roll-off slope (12–24 dB/oct) the 75th
/// percentile equals the curve value at `f` with zero slope bias. At the same time, room notches
/// and broad SBIR dips above a real bass passband cannot fake an early roll-off, while a single
/// narrow room-mode spike (< 0.125 oct wide) below the roll-off cannot fake bass extension.
/// Comparing against flat `reference_db` keeps the detected physical bass limit invariant to user
/// tilt and preset.
fn rolloff(response: &Response, target: &Target) -> Option<f64> {
    let dev: Vec<f64> = response
        .db
        .iter()
        .map(|&d| d - target.reference_db)
        .collect();
    let lo_span = (POINTS_PER_OCTAVE * 0.375).round() as usize;
    let hi_span = (POINTS_PER_OCTAVE * 0.125).round() as usize;
    let start = response
        .freqs
        .iter()
        .rposition(|&f| f <= ROLLOFF_SEARCH_FROM_HZ)?;
    let mut scratch = Vec::with_capacity(lo_span + hi_span + 1);
    let first_ok = (0..=start).find(|&i| {
        let lo = i.saturating_sub(lo_span);
        let hi = (i + hi_span + 1).min(dev.len());
        scratch.clear();
        scratch.extend_from_slice(&dev[lo..hi]);
        scratch.sort_by(f64::total_cmp);
        let idx = ((scratch.len() - 1) * 3) / 4;
        scratch[idx] >= -ROLLOFF_DB
    });
    match first_ok {
        Some(0) => None,
        Some(i) => Some(response.freqs[i - 1]),
        None => Some(response.freqs[start]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::spectrum::grid;

    fn response(f: impl Fn(f64) -> f64) -> Response {
        let freqs = grid();
        let db = freqs.iter().map(|&x| f(x)).collect();
        Response { freqs, db }
    }

    #[test]
    fn finds_rolloff() {
        // Flat 80 dB above 60 Hz, -24 dB/oct below.
        let r = response(|f| {
            if f >= 60.0 {
                80.0
            } else {
                80.0 - 24.0 * (60.0 / f).log2()
            }
        });
        let t = Target::for_response(&r, &DesignOptions::default());
        assert!((t.reference_db - 80.0).abs() < 1e-9);
        // The octave-averaged response is 6 dB down about a quarter octave below 60 Hz.
        assert!(t.low_hz > 48.0 && t.low_hz < 58.0, "low {}", t.low_hz);
    }

    #[test]
    fn room_mode_below_rolloff_is_not_bass_extension() {
        // A small speaker rolling off at 70 Hz, with a narrow room-mode spike at 45 Hz
        // that pokes back up to the target level (as measured on a desktop pair).
        let r = response(|f| {
            let base = if f >= 70.0 {
                80.0
            } else {
                80.0 - 24.0 * (70.0 / f).log2()
            };
            let spike = 20.0 * (-((f / 45.0).log2() * 24.0).powi(2)).exp();
            base + spike
        });
        let t = Target::for_response(&r, &DesignOptions::default());
        assert!(t.low_hz > 55.0 && t.low_hz < 70.0, "low {}", t.low_hz);
    }

    #[test]
    fn full_range_speaker_starts_at_20hz() {
        let r = response(|_| 80.0);
        let t = Target::for_response(&r, &DesignOptions::default());
        assert_eq!(t.low_hz, 20.0);
        assert!((t.high_hz - 20_000.0).abs() < 200.0, "high {}", t.high_hz);
    }

    #[test]
    fn automatic_high_limit_follows_the_treble_roll_off() {
        // Flat to 12 kHz, then -24 dB/oct.
        let r = response(|f| {
            if f <= 12_000.0 {
                80.0
            } else {
                80.0 - 24.0 * (f / 12_000.0).log2()
            }
        });
        let flat = DesignOptions {
            tilt_db_per_oct: 0.0,
            ..DesignOptions::default()
        };
        let t = Target::for_response(&r, &flat);
        assert!(
            t.high_hz > 12_000.0 && t.high_hz < 16_000.0,
            "high {}",
            t.high_hz
        );
        let fixed = DesignOptions {
            high_limit_hz: Some(10_000.0),
            ..flat
        };
        assert_eq!(Target::for_response(&r, &fixed).high_hz, 10_000.0);
    }

    #[test]
    fn rolloff_is_continuous_at_low_hz_and_strictly_monotonic_despite_sub_bass_mode() {
        // Ported speaker rolling off at 75 Hz with a huge +15 dB room mode at 45 Hz.
        let r = response(|f| {
            let base = if f >= 75.0 {
                80.0
            } else {
                80.0 - 18.0 * (75.0 / f).log2()
            };
            let mode = 15.0 * (-((f / 45.0).log2() * 14.0).powi(2)).exp();
            base + mode
        });
        let t = Target::for_response(&r, &DesignOptions::default());
        assert!(!t.roll_off.is_empty());
        // No cliff at low_hz: just below low_hz must match passband(low_hz) within 0.05 dB.
        let just_below = t.db_at(t.low_hz * 0.999);
        let at_knee = t.db_at(t.low_hz);
        assert!(
            (at_knee - just_below).abs() < 0.05,
            "cliff at low_hz ({:.1} Hz): below={just_below:.2}, knee={at_knee:.2}",
            t.low_hz
        );
        // Strictly monotonic non-decreasing with frequency across the entire roll-off tail.
        for pair in t.roll_off.windows(2) {
            assert!(
                pair[1].1 >= pair[0].1 - 1e-9,
                "roll-off was not monotonic between {:.1} Hz ({:.2}) and {:.1} Hz ({:.2})",
                pair[0].0,
                pair[0].1,
                pair[1].0,
                pair[1].1
            );
        }
    }

    #[test]
    fn target_presets_keep_speaker_rolloff_invariant_and_add_smooth_bass_shelf() {
        for &p in TargetPreset::ALL {
            assert_eq!(p.slug().parse::<TargetPreset>().expect("parse"), p);
            assert_eq!(p.next().prev(), p);
            assert_eq!(p.prev().next(), p);
        }
        let r = response(|f| {
            if f >= 70.0 {
                80.0
            } else {
                80.0 - 18.0 * (70.0 / f).log2()
            }
        });
        let studio = Target::for_response(
            &r,
            &DesignOptions {
                target_preset: TargetPreset::Studio,
                tilt_db_per_oct: -0.5,
                ..DesignOptions::default()
            },
        );
        let natural = Target::for_response(
            &r,
            &DesignOptions {
                target_preset: TargetPreset::Natural,
                tilt_db_per_oct: -0.5,
                ..DesignOptions::default()
            },
        );
        let warm = Target::for_response(
            &r,
            &DesignOptions {
                target_preset: TargetPreset::Warm,
                tilt_db_per_oct: -0.5,
                ..DesignOptions::default()
            },
        );
        // Same physical speaker roll-off across all 3 presets.
        assert!((studio.low_hz - natural.low_hz).abs() < 1e-9);
        assert!((studio.low_hz - warm.low_hz).abs() < 1e-9);
        // Smooth bass warmth below 120 Hz, vanishing cleanly in the midrange.
        let gain_nat_80 = natural.db_at(80.0) - studio.db_at(80.0);
        let gain_warm_80 = warm.db_at(80.0) - studio.db_at(80.0);
        assert!(
            (2.0..=2.8).contains(&gain_nat_80),
            "natural +80 Hz: {gain_nat_80}"
        );
        assert!(
            (3.8..=4.8).contains(&gain_warm_80),
            "warm +80 Hz: {gain_warm_80}"
        );
        assert!((natural.db_at(1000.0) - studio.db_at(1000.0)).abs() < 0.02);
    }

    #[test]
    fn sbir_cancellation_dip_above_rolloff_is_not_mistaken_for_bass_limit() {
        // A 42 Hz speaker with a deep -15 dB wall-cancellation dip across 70-105 Hz that
        // recovers to full bass output from 35-65 Hz.
        let r = response(|f| {
            let base = if f >= 42.0 {
                80.0
            } else {
                80.0 - 18.0 * (42.0 / f).log2()
            };
            let sbir_dip = -15.0 * (-((f / 85.0).log2() / 0.25).powi(2)).exp();
            base + sbir_dip
        });
        let t = Target::for_response(&r, &DesignOptions::default());
        assert!(
            t.low_hz < 45.0,
            "SBIR dip at 85 Hz must not fool low_hz into rolling off early; got {:.1} Hz",
            t.low_hz
        );
        // Smooth roll-off all the way to 20 Hz (no flat horizontal stub at 20-22.7 Hz).
        assert!(
            t.db_at(20.0) < t.db_at(22.7) - 0.5,
            "target flattened out between 22.7 Hz ({:.2}) and 20 Hz ({:.2})",
            t.db_at(22.7),
            t.db_at(20.0)
        );
    }

    #[test]
    fn broad_sbir_dip_plus_low_notch_does_not_fake_midbass_rolloff() {
        // A 32 Hz speaker whose bass passband has both a sharp room notch near 40 Hz and a
        // broad -8 dB SBIR dip across 55-150 Hz, with healthy bass output at 32-36 Hz and 45 Hz.
        let r = response(|f| {
            let base = if f >= 32.0 {
                80.0
            } else {
                80.0 - 24.0 * (32.0 / f).log2()
            };
            let notch = -20.0 * (-((f / 40.0).log2() / 0.06).powi(2)).exp();
            let sbir = -8.0 * (-((f / 90.0).log2() / 0.65).powi(2)).exp();
            base + notch + sbir
        });
        let t = Target::for_response(&r, &DesignOptions::default());
        assert!(
            t.low_hz < 50.0,
            "broad SBIR dip + 40 Hz notch must not push low_hz into midbass; got {:.1} Hz",
            t.low_hz
        );
    }
}
