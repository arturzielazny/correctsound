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
    let finish_two_regime = |long_p: &[f64], fdw_p: &[f64]| {
        let long_r = finish(long_p, DISPLAY_SMOOTHING);
        let freqs = grid();
        // Apply calibration and gentle variable smoothing to FDW direct-sound power.
        let fdw_cal_db: Vec<f64> = fdw_power_to_db(fdw_p)
            .into_iter()
            .zip(&freqs)
            .map(|(d, &f)| scale.spl(d + sweep_dbfs) - cal.db_at(f))
            .collect();
        let fdw_smooth_db = smooth_grid_variable(&freqs, &fdw_cal_db);
        Response {
            db: blend_two_regime_power(&long_r.db, &fdw_smooth_db, &freqs),
            freqs,
        }
    };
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
    let positions_two_regime = if positions.len() > 1 {
        positions
            .iter()
            .map(|a| finish_two_regime(&a.long_power, &a.phase.fdw_power))
            .collect()
    } else {
        Vec::new()
    };
    Responses {
        display: finish(&power, DISPLAY_SMOOTHING),
        fit: finish(&power, Smoothing::Variable),
        two_regime: finish_two_regime(&long_power, &fdw_power),
        positions: each(Smoothing::Variable),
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
            let lo = i.saturating_sub(half);
            let hi = (i + half).min(n - 1);
            let avg = (cum[hi + 1] - cum[lo]) / (hi - lo + 1) as f64;
            crate::dsp::power_to_db(avg)
        })
        .collect()
}
