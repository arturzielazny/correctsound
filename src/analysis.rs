//! Turns sweep analyses into calibrated, smoothed responses.

use serde::{Deserialize, Serialize};

use crate::cal::Calibration;
use crate::dsp::level::SplScale;
use crate::dsp::phase::{blend_two_regime_power, fdw_power_to_db};
use crate::dsp::spectrum::{Response, Smoothing, average_power, grid, smooth_power};
use crate::dsp::sweep::SweepAnalysis;

/// The smoothings of one channel's (position-averaged) response, in dB SPL.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Responses {
    /// 1/48 octave, for display.
    pub display: Response,
    /// Variable smoothing (500 ms window), for the classic fitter.
    pub fit: Response,
    /// Two-regime response: 1.05 s long-window bass (1/48 oct) below 200 Hz blended into
    /// FDW (~8-cycle) direct-sound response above 350 Hz.
    #[serde(default)]
    pub two_regime: Response,
    /// Each mic position on its own, fit-smoothed, when there are several (used to check
    /// which corrections hold across positions).
    #[serde(default)]
    pub positions: Vec<Response>,
    /// Each mic position on its own, two-regime smoothed, when there are several.
    #[serde(default)]
    pub positions_two_regime: Vec<Response>,
    /// Each mic position on its own at the display smoothing, when there are several: shown
    /// faintly behind their average.
    #[serde(default)]
    pub positions_display: Vec<Response>,
}

/// Smoothing of the curves shown: 1/48 octave, fine enough to show every room resonance.
const DISPLAY_SMOOTHING: Smoothing = Smoothing::Fixed(1.0 / 48.0);

/// Power-averages the positions of one channel and applies calibration.
///
/// Levels are dB SPL at the sweep's playback level (`sweep_dbfs`).
///
/// # Panics
///
/// Panics if `positions` is empty.
#[must_use]
pub fn responses(
    positions: &[SweepAnalysis],
    cal: &Calibration,
    scale: SplScale,
    sweep_dbfs: f64,
) -> Responses {
    assert!(
        !positions.is_empty(),
        "at least one measurement is required"
    );
    let spectra: Vec<&[f64]> = positions.iter().map(|a| a.power.as_slice()).collect();
    let power = average_power(&spectra);
    let long_spectra: Vec<&[f64]> = positions.iter().map(|a| a.long_power.as_slice()).collect();
    let long_power = average_power(&long_spectra);
    let fdw_spectra: Vec<&[f64]> = positions
        .iter()
        .map(|a| a.phase.fdw_power.as_slice())
        .collect();
    let fdw_power = average_power(&fdw_spectra);
    let bin_hz = positions[0].bin_hz;
    let finish = |power: &[f64], smoothing| {
        let mut r = smooth_power(power, bin_hz, smoothing);
        for (d, &f) in r.db.iter_mut().zip(&r.freqs) {
            *d = scale.spl(*d + sweep_dbfs) - cal.db_at(f);
        }
        r
    };
    let finish_two_regime = |fit_r: &Response, long_p: &[f64], fdw_p: &[f64]| {
        let long_r = finish(long_p, DISPLAY_SMOOTHING);
        let freqs = grid();
        // Apply calibration and gentle variable smoothing to FDW direct-sound power.
        let fdw_cal_db: Vec<f64> = fdw_power_to_db(fdw_p)
            .into_iter()
            .zip(&freqs)
            .map(|(d, &f)| scale.spl(d + sweep_dbfs) - cal.db_at(f))
            .collect();
        let mut fdw_smooth_db = smooth_grid_variable(&freqs, &fdw_cal_db);
        // Add the ultra-smooth broadband room-gain envelope `S_broad(fit - fdw)` rather than a
        // flat scalar offset. Any on-axis speaker response (shelves, tilts, driver peaks) cancels
        // out identically in `fit - fdw`, while local room comb ripples (< 1.5 oct) average out:
        // preserving both the room's natural reverberant HF absorption slope (so neutral speakers
        // match the in-room target tilt without double-shelving treble) and compensating the FDW
        // window's shrinking integration time from 350 Hz (23 ms) to 4+ kHz (2 ms).
        let room_gain_diff = active_room_gain_diff(fit_r, &fdw_smooth_db);
        let broad_room_gain = smooth_broadband_trend(&room_gain_diff, 2.0);
        for (d, &rg) in fdw_smooth_db.iter_mut().zip(&broad_room_gain) {
            if rg.is_finite() {
                *d += rg;
            }
        }
        Response {
            db: blend_two_regime_power(&long_r.db, &fdw_smooth_db, &freqs),
            freqs,
        }
    };
    let fit = finish(&power, Smoothing::Variable);
    let each = |smoothing: Smoothing| {
        if positions.len() > 1 {
            positions
                .iter()
                .map(|a| finish(&a.power, smoothing))
                .collect()
        } else {
            Vec::new()
        }
    };
    let pos_fit = each(Smoothing::Variable);
    let positions_two_regime = if positions.len() > 1 {
        pos_fit
            .iter()
            .zip(positions)
            .map(|(fp, a)| finish_two_regime(fp, &a.long_power, &a.phase.fdw_power))
            .collect()
    } else {
        Vec::new()
    };
    let two_regime = finish_two_regime(&fit, &long_power, &fdw_power);
    Responses {
        display: finish(&power, DISPLAY_SMOOTHING),
        fit,
        two_regime,
        positions: pos_fit,
        positions_two_regime,
        positions_display: each(DISPLAY_SMOOTHING),
    }
}

/// Variable log-grid smoothing (1/12 oct up to 350 Hz, widening to 1/3 oct at 1.2 kHz and
/// 1/2 oct above 5 kHz) for FDW direct-sound spectra so treble shelving tracks speaker tonality
/// rather than comb ripples.
fn smooth_grid_variable(freqs: &[f64], db: &[f64]) -> Vec<f64> {
    let n = freqs.len();
    if n == 0 {
        return Vec::new();
    }
    let ppo = crate::dsp::spectrum::POINTS_PER_OCTAVE;
    let power: Vec<f64> = db.iter().map(|&d| crate::dsp::db_to_power(d)).collect();
    let mut cum = Vec::with_capacity(n + 1);
    cum.push(0.0);
    for &p in &power {
        cum.push(cum.last().copied().unwrap_or(0.0) + p);
    }
    (0..n)
        .map(|i| {
            let f = freqs[i];
            let width = if f < 350.0 {
                1.0 / 12.0
            } else if f < 1200.0 {
                let t = (f / 350.0).log2() / (1200.0 / 350.0_f64).log2();
                (1.0 / 12.0) * (1.0 - t) + (1.0 / 3.0) * t
            } else if f < 5000.0 {
                let t = (f / 1200.0).log2() / (5000.0 / 1200.0_f64).log2();
                (1.0 / 3.0) * (1.0 - t) + (1.0 / 2.0) * t
            } else {
                0.5
            };
            let half = ((width * ppo) / 2.0).round() as usize;
            let eff_half = half.min(i).min(n - 1 - i);
            let lo = i - eff_half;
            let hi = i + eff_half;
            let avg = (cum[hi + 1] - cum[lo]) / (hi - lo + 1) as f64;
            crate::dsp::power_to_db(avg)
        })
        .collect()
}

/// Computes `fit_r.db - fdw_smooth_db` clamped to physical room-gain bounds (`[-6, +12]` dB) and
/// held constant outside the speaker's active (`≥ −10 dB` relative to midrange) `≥ 200 Hz`
/// passband so sub-200 Hz standing waves and post-rolloff noise-floor window differences never
/// skew the broadband room-gain envelope.
fn active_room_gain_diff(fit_r: &Response, fdw_smooth_db: &[f64]) -> Vec<f64> {
    let freqs = &fit_r.freqs;
    let n = freqs.len();
    if n == 0 {
        return Vec::new();
    }
    let mid_ref = fit_r.mean_between(300.0, 3_000.0);
    let active_floor = mid_ref - 10.0;
    let mut diff: Vec<f64> = fit_r
        .db
        .iter()
        .zip(fdw_smooth_db)
        .map(|(&r_db, &f_db)| (r_db - f_db).clamp(-6.0, 12.0))
        .collect();

    let lo_idx = freqs
        .iter()
        .zip(&fit_r.db)
        .position(|(&f, &d)| f >= 200.0 && d >= active_floor)
        .unwrap_or_else(|| freqs.partition_point(|&f| f < 200.0).min(n - 1));
    let hi_idx = freqs
        .iter()
        .zip(&fit_r.db)
        .rposition(|(&f, &d)| f >= 300.0 && d >= active_floor)
        .unwrap_or(n - 1)
        .max(lo_idx);

    // Average over a 1/3-octave patch inside each active passband edge before holding outward.
    let patch = ((crate::dsp::spectrum::POINTS_PER_OCTAVE / 3.0).round() as usize).max(1);
    let lo_end = (lo_idx + patch).min(hi_idx + 1);
    let lo_hold = diff[lo_idx..lo_end].iter().sum::<f64>() / (lo_end - lo_idx) as f64;
    for slot in &mut diff[..lo_idx] {
        *slot = lo_hold;
    }

    let hi_start = (hi_idx + 1).saturating_sub(patch).max(lo_idx);
    let hi_hold = diff[hi_start..=hi_idx].iter().sum::<f64>() / (hi_idx + 1 - hi_start) as f64;
    for slot in &mut diff[hi_idx + 1..] {
        *slot = hi_hold;
    }
    diff
}

/// Least-squares line `(intercept_at_0, slope_per_index)` over `ys` indexed `0..ys.len()`.
fn fit_edge_line(ys: &[f64]) -> (f64, f64) {
    let m = ys.len();
    if m <= 1 {
        return (ys.first().copied().unwrap_or(0.0), 0.0);
    }
    let mf = m as f64;
    let mx = 0.5 * (mf - 1.0);
    let my = ys.iter().sum::<f64>() / mf;
    let (mut cov, mut var) = (0.0, 0.0);
    for (i, &y) in ys.iter().enumerate() {
        let dx = i as f64 - mx;
        cov += dx * (y - my);
        var += dx * dx;
    }
    let slope = if var > 0.0 { cov / var } else { 0.0 };
    (my - slope * mx, slope)
}

/// Two-pass slope-preserving broadband trend smoother (`width_oct` per pass) on the log grid.
///
/// Extrapolating outside `[0..n)` along a least-squares linear fit over the outer `half`-point
/// (~1 octave) segment preserves any constant broadband slope in dB/octave right up to 20 Hz and
/// 20 kHz without amplifying single-bin edge ripples.
fn smooth_broadband_trend(db: &[f64], width_oct: f64) -> Vec<f64> {
    let n = db.len();
    if n <= 1 {
        return db.to_vec();
    }
    let half = ((width_oct * crate::dsp::spectrum::POINTS_PER_OCTAVE) / 2.0).round() as usize;
    if half == 0 {
        return db.to_vec();
    }
    let fit_len = half.clamp(2, n);
    let pass = |src: &[f64]| -> Vec<f64> {
        let (lo_a, lo_b) = fit_edge_line(&src[..fit_len]);
        let hi_base = n - fit_len;
        let (hi_a, hi_b) = fit_edge_line(&src[hi_base..]);
        let sample = |idx: isize| -> f64 {
            if idx < 0 {
                lo_a + lo_b * idx as f64
            } else if (idx as usize) >= n {
                hi_a + hi_b * (idx - hi_base as isize) as f64
            } else {
                src[idx as usize]
            }
        };
        let span = (2 * half + 1) as f64;
        let mut sum: f64 = (-(half as isize)..=(half as isize)).map(sample).sum();
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            out.push(sum / span);
            let drop_idx = i as isize - half as isize;
            let add_idx = i as isize + half as isize + 1;
            sum += sample(add_idx) - sample(drop_idx);
        }
        out
    };
    pass(&pass(db))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::sim::{SimBackend, SimConfig, SimState};
    use crate::audio::{Channel, Program, Route, Source};
    use crate::dsp::sweep::{IrWindow, Sweep, SweepParams};
    use std::sync::{Arc, Mutex};

    #[test]
    fn two_regime_matches_room_midrange_level_in_reverberant_room() {
        let config = SimConfig::living_room();
        let state = Arc::new(Mutex::new(SimState::default()));
        let backend = SimBackend::new(config.clone(), state);
        let sweep = Sweep::new(SweepParams::default());
        let sig: Arc<[f32]> = sweep.samples_f32().into();
        let rec = backend.render_offline(
            Source::new(
                Program::Once {
                    signal: sig,
                    pre: 24_000,
                    post: 72_000,
                },
                Channel::Left,
            ),
            Route::Hardware,
        );
        let a = SweepAnalysis::analyze(&sweep, &rec, IrWindow::default()).expect("sweep");
        let r = responses(
            &[a],
            &config.calibration(),
            SplScale::from_sens_factor(config.sens_factor),
            sweep.params().peak_dbfs,
        );
        let diff =
            (r.two_regime.mean_between(300.0, 3_000.0) - r.fit.mean_between(300.0, 3_000.0)).abs();
        assert!(
            diff < 0.2,
            "two_regime midrange level drifted {diff:.2} dB from 500 ms room fit"
        );
    }

    #[test]
    fn smooth_broadband_trend_preserves_constant_slope_without_amplifying_edge_spike() {
        let freqs = grid();
        let sloped: Vec<f64> = freqs
            .iter()
            .map(|&f| 3.0 - 0.5 * (f / 1000.0).log2())
            .collect();
        let out = smooth_broadband_trend(&sloped, 2.0);
        for (i, (&got, &exp)) in out.iter().zip(&sloped).enumerate() {
            assert!(
                (got - exp).abs() < 1e-9,
                "index {i}: slope distorted {got:.6} vs {exp:.6}"
            );
        }
        // Single-bin +10 dB spike right at the 20 kHz boundary must be damped, not doubled.
        let mut spiked = vec![2.0; freqs.len()];
        *spiked.last_mut().expect("non-empty") = 12.0;
        let damped = smooth_broadband_trend(&spiked, 2.0);
        assert!(
            *damped.last().expect("non-empty") < 3.0,
            "edge spike was not damped: {:.2} dB",
            damped.last().expect("non-empty")
        );
    }
}
