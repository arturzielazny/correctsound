//! Stage 1 of the decoupled correction pipeline: computes a safe, spatially weighted ideal
//! target gain curve `G_ideal(f)` from two-regime measurements (1.05 s bass + FDW direct sound),
//! excess-phase cancellation masks, and multi-position consistency.
//!
//! Both [`super::two_regime`] (parametric shelves + bells) and [`super::fir`] (minimum-phase FIR)
//! render this exact same acoustic target.

use std::f64::consts::PI;

use super::method::DesignContext;
use super::target::{CUT_FLOOR_HZ, Target};
use crate::dsp::spectrum::{POINTS_PER_OCTAVE, Response, grid};

/// Below this frequency, Left and Right keep independent modal bass targets.
pub const SHARED_TREBLE_LO_HZ: f64 = 450.0;
/// Above this frequency, Left and Right share one smooth speaker-tonality target.
pub const SHARED_TREBLE_HI_HZ: f64 = 800.0;
/// Conservative broadband boost cap for the decoupled ideal target, dB.
pub const IDEAL_MAX_BOOST_DB: f64 = 3.0;
/// Deepest cut permitted in the ideal target curve, dB.
pub const IDEAL_MAX_CUT_DB: f64 = 28.0;

/// Safe ideal correction target shared by the two-regime PEQ and FIR renderers.
#[derive(Debug, Clone)]
pub struct IdealTarget {
    pub freqs: Vec<f64>,
    pub targets: [Target; 2],
    /// Two-regime measured response per channel, used for reporting and prediction.
    pub measured: [Response; 2],
    /// Ideal correction gain `G_ideal(f)` in dB (excluding preamp and L/R trim), per channel.
    pub gain_db: [Vec<f64>; 2],
    /// Per-frequency confidence weight in `(0, 1]` derived from multi-position consistency.
    pub weight: [Vec<f64>; 2],
    /// Channel trim (≤ 0 dB) equalising broadband L/R loudness.
    pub trim_db: [f64; 2],
    /// Left minus right reference level before trimming, dB.
    pub imbalance_db: f64,
}

impl IdealTarget {
    /// Builds the ideal safe target gain curve from `ctx`.
    #[must_use]
    pub fn build(ctx: &DesignContext<'_>) -> Self {
        let freqs = grid();
        let measured: [Response; 2] = [0, 1].map(|c| {
            let r = &ctx.responses[c].two_regime;
            if r.freqs == freqs && r.db.len() == freqs.len() {
                r.clone()
            } else {
                ctx.responses[c].fit.clone()
            }
        });
        // Build the target from the standard 500 ms room curve so every correction method
        // (Classic, Tight, Two-Regime, Min-phase FIR, Mixed-phase FIR) aims at the exact same
        // target curve from 20 Hz to 20 kHz, including the speaker's bass roll-off below low_hz.
        let targets: [Target; 2] =
            [0, 1].map(|c| Target::for_response(&ctx.responses[c].fit, ctx.options));
        let imbalance_db = targets[0].reference_db - targets[1].reference_db;
        let trim_db = if imbalance_db > 0.0 {
            [-imbalance_db, 0.0]
        } else {
            [0.0, imbalance_db]
        }
        .map(|t| (t * 10.0).round() / 10.0);

        // Compute broad 1/2-oct power-smoothed responses for boost decisions so narrow acoustic
        // cancellation notches (-25 dB over 1/16 oct) do not pull the broadband envelope down.
        let broad: [Vec<f64>; 2] = [0, 1].map(|c| smooth_power_boxcar_db(&measured[c].db, 0.5));
        // Non-minimum-phase dip mask from excess-phase analysis across positions.
        let nmp_mask: [Vec<bool>; 2] =
            [0, 1].map(|c| aggregate_non_min_phase(ctx.analyses[c], freqs.len()));
        // Spatial consistency weights from multi-position spread.
        let weight: [Vec<f64>; 2] = [0, 1].map(|c| {
            let pos = if !ctx.responses[c].positions_two_regime.is_empty() {
                &ctx.responses[c].positions_two_regime
            } else {
                &ctx.responses[c].positions
            };
            spatial_weights(pos, freqs.len())
        });

        // Raw per-channel target error (measured - target) at high res and broad power res, plus
        // broad error relative to the un-shelved reference slope (separating room dips from the
        // user's requested Natural/Warm tonal bass shelf).
        let err_hi: [Vec<f64>; 2] = [0, 1].map(|c| {
            freqs
                .iter()
                .zip(&measured[c].db)
                .map(|(&f, &d)| d - targets[c].db_at(f))
                .collect()
        });
        let err_broad: [Vec<f64>; 2] = [0, 1].map(|c| {
            freqs
                .iter()
                .zip(&broad[c])
                .map(|(&f, &d)| d - targets[c].db_at(f))
                .collect()
        });
        let err_broad_flat: [Vec<f64>; 2] = [0, 1].map(|c| {
            freqs
                .iter()
                .zip(&broad[c])
                .map(|(&f, &d)| d - targets[c].slope_db_at(f))
                .collect()
        });

        // 1. Build a smooth, purely broadband positive boost envelope (`boost_db >= 0`) so narrow
        //    notches or NMP flags never punch single-bin brickwall holes into a tonal bass shelf.
        let mut boost_db = [vec![0.0; freqs.len()], vec![0.0; freqs.len()]];
        for (i, &f) in freqs.iter().enumerate() {
            let w_shared = raised_cosine(f, SHARED_TREBLE_LO_HZ, SHARED_TREBLE_HI_HZ);
            let avg_broad = 0.5 * (err_broad[0][i] + err_broad[1][i]);
            let avg_broad_flat = 0.5 * (err_broad_flat[0][i] + err_broad_flat[1][i]);
            for c in 0..2 {
                let t = &targets[c];
                if f <= t.low_hz || f > t.high_hz * 1.15 {
                    continue;
                }
                let e_br = err_broad[c][i] * (1.0 - w_shared) + avg_broad * w_shared;
                if e_br >= 0.0 {
                    continue;
                }
                let e_br_flat = err_broad_flat[c][i] * (1.0 - w_shared) + avg_broad_flat * w_shared;
                let ramp = ((f - t.low_hz) / (0.5 * t.low_hz.max(20.0))).clamp(0.0, 1.0);
                // Separate genuine room-dip deficit below the flat slope (which must never be
                // boosted when non-minimum-phase) from the user's smooth tonal bass shelf.
                let dip_fill = if nmp_mask[c][i] {
                    0.0
                } else {
                    (-e_br_flat).max(0.0).min(-e_br) * weight[c][i]
                };
                let shelf_want =
                    (-e_br - (-e_br_flat).max(0.0).min(-e_br)).max(0.0) * weight[c][i].max(0.75);
                let mut b = (dip_fill + shelf_want).min(IDEAL_MAX_BOOST_DB * ramp);
                if f > t.high_hz {
                    b *= 1.0 - raised_cosine(f, t.high_hz, t.high_hz * 1.15);
                }
                boost_db[c][i] = b.clamp(0.0, IDEAL_MAX_BOOST_DB);
            }
        }
        for c in 0..2 {
            let sm = smooth_db_boxcar(&smooth_db_boxcar(&boost_db[c], 1.0 / 3.0), 1.0 / 3.0);
            let low_hz = targets[c].low_hz;
            for (i, &f) in freqs.iter().enumerate() {
                if f <= low_hz {
                    boost_db[c][i] = 0.0;
                } else {
                    let ramp = ((f - low_hz) / (0.5 * low_hz.max(20.0))).clamp(0.0, 1.0);
                    boost_db[c][i] = sm[i].min(IDEAL_MAX_BOOST_DB * ramp);
                }
            }
        }

        // 2. Combine high-resolution modal cuts with the smooth broadband boost envelope via
        //    `min(boost_db, -e_hi)` so peaks are cut at full 1/48-oct precision without ever
        //    overshooting target or introducing step cliffs across cancellation troughs.
        let mut gain_db = [vec![0.0; freqs.len()], vec![0.0; freqs.len()]];
        for (i, &f) in freqs.iter().enumerate() {
            let w_shared = raised_cosine(f, SHARED_TREBLE_LO_HZ, SHARED_TREBLE_HI_HZ);
            let avg_hi = 0.5 * (err_hi[0][i] + err_hi[1][i]);

            for c in 0..2 {
                let t = &targets[c];
                if f < 18.0 || f > t.high_hz * 1.15 {
                    gain_db[c][i] = 0.0;
                    continue;
                }
                let e_hi = err_hi[c][i] * (1.0 - w_shared) + avg_hi * w_shared;

                let mut g = if f < t.low_hz {
                    // Below bass limit: cut-only down to speaker roll-off.
                    -e_hi.max(0.0)
                } else {
                    boost_db[c][i].min(-e_hi)
                };

                // Taper sub-bass cuts smoothly below CUT_FLOOR_HZ (including full-range speakers
                // where `t.low_hz == 20.0`) so FIR synthesis never sees an infrasonic step.
                if f < CUT_FLOOR_HZ && g < 0.0 {
                    g *= raised_cosine(f, 15.0, CUT_FLOOR_HZ);
                }

                // Smooth high-frequency taper above `t.high_hz`.
                if f > t.high_hz {
                    let hi_taper = 1.0 - raised_cosine(f, t.high_hz, t.high_hz * 1.15);
                    g *= hi_taper;
                }
                gain_db[c][i] = g.clamp(-IDEAL_MAX_CUT_DB, IDEAL_MAX_BOOST_DB);
            }
        }

        // Light smoothing above 250 Hz so cut/boost transitions have no kinks, while keeping
        // 20–220 Hz untouched so narrow room-mode notches stay razor-sharp.
        for g in &mut gain_db {
            let sm = smooth_db_boxcar(g, 1.0 / 12.0);
            for (i, &f) in freqs.iter().enumerate() {
                let blend = raised_cosine(f, 220.0, 320.0);
                g[i] = g[i] * (1.0 - blend) + sm[i] * blend;
            }
        }

        Self {
            freqs,
            targets,
            measured,
            gain_db,
            weight,
            trim_db,
            imbalance_db,
        }
    }
}

pub(super) fn raised_cosine(x: f64, lo: f64, hi: f64) -> f64 {
    if x <= lo {
        0.0
    } else if x >= hi || hi <= lo {
        1.0
    } else {
        let t = (x - lo) / (hi - lo);
        0.5 - 0.5 * (PI * t).cos()
    }
}

fn smooth_power_boxcar_db(db: &[f64], width_oct: f64) -> Vec<f64> {
    let n = db.len();
    if n == 0 {
        return Vec::new();
    }
    let half = ((width_oct * POINTS_PER_OCTAVE) / 2.0).round() as usize;
    let mut cum = Vec::with_capacity(n + 1);
    cum.push(0.0);
    for &v in db {
        cum.push(cum.last().copied().unwrap_or(0.0) + crate::dsp::db_to_power(v));
    }
    (0..n)
        .map(|i| {
            let eff_half = half.min(i).min(n - 1 - i);
            let lo = i - eff_half;
            let hi = i + eff_half;
            crate::dsp::power_to_db((cum[hi + 1] - cum[lo]) / (hi - lo + 1) as f64)
        })
        .collect()
}

fn smooth_db_boxcar(db: &[f64], width_oct: f64) -> Vec<f64> {
    let n = db.len();
    if n == 0 {
        return Vec::new();
    }
    let half = ((width_oct * POINTS_PER_OCTAVE) / 2.0).round() as usize;
    let mut cum = Vec::with_capacity(n + 1);
    cum.push(0.0);
    for &v in db {
        cum.push(cum.last().copied().unwrap_or(0.0) + v);
    }
    (0..n)
        .map(|i| {
            let eff_half = half.min(i).min(n - 1 - i);
            let lo = i - eff_half;
            let hi = i + eff_half;
            (cum[hi + 1] - cum[lo]) / (hi - lo + 1) as f64
        })
        .collect()
}

/// Marks a grid point as non-minimum-phase when at least half of the measured positions show
/// a non-minimum-phase excess-group-delay spike there (with a small ±2-bin neighbourhood).
fn aggregate_non_min_phase(analyses: &[crate::dsp::sweep::SweepAnalysis], n: usize) -> Vec<bool> {
    let mut mask = vec![false; n];
    if analyses.is_empty() {
        return mask;
    }
    let needed = analyses.len().div_ceil(2);
    for (i, slot) in mask.iter_mut().enumerate() {
        let hits = analyses
            .iter()
            .filter(|a| {
                let flags = &a.phase.non_min_phase;
                let lo = i.saturating_sub(2);
                let hi = (i + 2).min(flags.len().saturating_sub(1));
                !flags.is_empty() && flags[lo..=hi].iter().any(|&b| b)
            })
            .count();
        *slot = hits >= needed;
    }
    mask
}

/// Confidence weight in `[0.2, 1.0]` per grid point from across-position dB spread.
fn spatial_weights(positions: &[Response], n: usize) -> Vec<f64> {
    if positions.len() < 2 || positions.iter().any(|p| p.db.len() != n) {
        return vec![1.0; n];
    }
    // Normalise each position's broadband midrange mean so level drift doesn't count as spread.
    let mid_means: Vec<f64> = positions
        .iter()
        .map(|p| p.mean_between(300.0, 3_000.0))
        .collect();
    let count = positions.len() as f64;
    (0..n)
        .map(|i| {
            let mean = positions
                .iter()
                .zip(&mid_means)
                .map(|(p, &m)| p.db[i] - m)
                .sum::<f64>()
                / count;
            let var = positions
                .iter()
                .zip(&mid_means)
                .map(|(p, &m)| ((p.db[i] - m) - mean).powi(2))
                .sum::<f64>()
                / (count - 1.0);
            let std_db = var.sqrt();
            (1.0 / (1.0 + (std_db / 2.5).powi(2))).clamp(0.2, 1.0)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spatial_weights_penalise_position_sensitive_spots() {
        let freqs = grid();
        let n = freqs.len();
        let mut p1 = vec![80.0; n];
        let mut p2 = vec![80.0; n];
        // Stable mode at index 100 (+10 dB at both spots), unstable comb dip at index 400.
        p1[100] = 90.0;
        p2[100] = 90.0;
        p1[400] = 72.0;
        p2[400] = 84.0;
        let r1 = Response {
            freqs: freqs.clone(),
            db: p1,
        };
        let r2 = Response { freqs, db: p2 };
        let w = spatial_weights(&[r1, r2], n);
        assert!(w[100] > 0.95, "stable peak weight {}", w[100]);
        assert!(w[400] < 0.25, "unstable comb weight {}", w[400]);
    }

    #[test]
    fn narrow_cancellation_notch_does_not_punch_cliff_into_tonal_bass_shelf() {
        use crate::analysis::Responses;
        use crate::eq::target::DesignOptions;

        let freqs = grid();
        // Flat 80 dB speaker above 35 Hz with a deep -22 dB narrow room cancellation notch at 88 Hz.
        let db: Vec<f64> = freqs
            .iter()
            .map(|&f| {
                let drop = 10.0 * (1.0 + (35.0 / f).powi(8)).log10();
                let notch = -22.0 * (-((f / 88.0).log2() / 0.04).powi(2)).exp();
                80.0 - drop + notch
            })
            .collect();
        let r = Response {
            freqs: freqs.clone(),
            db,
        };
        let resp = Responses {
            display: r.clone(),
            fit: r.clone(),
            two_regime: r,
            positions: Vec::new(),
            positions_two_regime: Vec::new(),
            positions_display: Vec::new(),
        };
        let opts = DesignOptions::default(); // Natural (+3 dB bass shelf below 120 Hz)
        let ideal = IdealTarget::build(&DesignContext {
            responses: [&resp, &resp],
            analyses: [&[], &[]],
            options: &opts,
        });
        // Across 65..110 Hz (spanning the -22 dB notch at 88 Hz), the ideal gain must carry the
        // smooth Natural bass-shelf boost (~+1.5..+3.0 dB) continuously without dropping to 0 dB
        // or creating any > 0.3 dB single-bin step cliff.
        for i in 1..freqs.len() {
            let f = freqs[i];
            if (65.0..=110.0).contains(&f) {
                let g = ideal.gain_db[0][i];
                let step = (g - ideal.gain_db[0][i - 1]).abs();
                assert!(
                    g > 1.2 && g <= IDEAL_MAX_BOOST_DB,
                    "expected smooth Natural bass shelf across 88 Hz notch, got {g:.2} dB at {f:.1} Hz"
                );
                assert!(
                    step < 0.3,
                    "single-bin cliff {step:.2} dB at {f:.1} Hz inside bass shelf"
                );
            }
        }
    }
}
