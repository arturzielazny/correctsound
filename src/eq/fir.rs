//! Minimum-phase and FDW mixed-phase FIR correction renderers built from [`IdealTarget`].
//!
//! Both renderers realise the exact same safe magnitude target `G_ideal(f)` in a 16,384-tap
//! (`341.3 ms`, 2.93 Hz resolution) kernel. Using 16,384 taps keeps both kernels inside a single
//! uniform `zita-convolver` partition level at PipeWire's default 1024-sample quantum, avoiding
//! EasyEffects 8.3.0's `Convproc::start_process(0, SCHED_FIFO)` inter-level partition shift bug:
//! - [`design_min_phase`] produces a causal minimum-phase kernel (~0 ms latency, zero
//!   pre-ringing, active modal damping).
//! - [`design_mixed_phase`] adds smooth speaker-crossover phase linearisation (from the 4 ms
//!   anechoic-ish window, when a 4th-order ~360° rotation is detected) and coherence-weighted
//!   45–260 Hz L/R bass phase alignment, centred at a 2,048-sample (42.7 ms) causal pre-delay.

use std::f64::consts::{PI, TAU};

use realfft::RealFftPlanner;
use realfft::num_complex::Complex;

use super::fit::{ChannelDesign, Design};
use super::ideal::IdealTarget;
use super::method::DesignContext;
use super::{EqSet, FirKernel};
use crate::dsp::phase::{min_phase_rad, wrap_pi};
use crate::dsp::spectrum::{Response, interpolate_log};
use crate::dsp::sweep::{lr_delay_samples, median_lr_delay_samples};
use crate::dsp::{SAMPLE_RATE, db_to_amplitude};

/// Output FIR kernel length for both minimum-phase and mixed-phase FIR (`16384 / 48000 ≈ 341.3 ms`,
/// 2.93 Hz resolution; fits in a single `zita-convolver` level at PipeWire's default 1024 quantum).
pub const FIR_TAPS: usize = 1 << 14;
/// Synthesis FFT length (4× [`FIR_TAPS`] for fine bass resolution and zero time-domain aliasing).
const SYNTH_FFT_LEN: usize = 1 << 16;
/// Causal main-peak offset for mixed-phase FIR (`2048 / 48000 ≈ 42.7 ms`).
pub const MIXED_PRE_DELAY: usize = 2048;
/// Minimum inter-speaker arrival offset (samples, ≈ 0.03 ms / 1 cm) worth time-aligning.
const MIN_TIME_ALIGN_SAMPLES: f64 = 1.5;
/// Maximum inter-speaker arrival offset (samples, 5.0 ms ≈ 1.7 m) corrected by FIR delay shift,
/// leaving > 1900 samples (~40 ms) of pre-delay margin on both channels.
const MAX_TIME_ALIGN_SAMPLES: f64 = 240.0;

/// Designs a causal minimum-phase FIR correction from `ctx`.
#[must_use]
pub fn design_min_phase(ctx: &DesignContext<'_>) -> Design {
    let ideal = IdealTarget::build(ctx);
    let bin_hz = f64::from(SAMPLE_RATE) / SYNTH_FFT_LEN as f64;
    let bins = SYNTH_FFT_LEN / 2 + 1;

    let kernels: [Vec<f32>; 2] = [0, 1].map(|c| {
        let mag = linear_magnitude_grid(&ideal.freqs, &ideal.gain_db[c], bin_hz, bins);
        let phi_min = min_phase_rad(&mag);
        synthesise_ir(&mag, &phi_min, FIR_TAPS, false)
    });

    finish_fir_design(ctx, &ideal, kernels, 0)
}

/// Designs a mixed-phase FIR correction with the exact same magnitude as [`design_min_phase`],
/// plus crossover phase linearisation and coherence-weighted L/R bass phase alignment.
#[must_use]
pub fn design_mixed_phase(ctx: &DesignContext<'_>) -> Design {
    let ideal = IdealTarget::build(ctx);
    let bin_hz = f64::from(SAMPLE_RATE) / SYNTH_FFT_LEN as f64;
    let bins = SYNTH_FFT_LEN / 2 + 1;
    let lin_freqs: Vec<f64> = (0..bins).map(|k| k as f64 * bin_hz).collect();

    let mags: [Vec<f64>; 2] =
        [0, 1].map(|c| linear_magnitude_grid(&ideal.freqs, &ideal.gain_db[c], bin_hz, bins));
    let phi_mins: [Vec<f64>; 2] = [0, 1].map(|c| min_phase_rad(&mags[c]));

    // 1. Speaker crossover excess-phase inverse from the 4 ms window.
    let all_phases: Vec<&crate::dsp::phase::PhaseAnalysis> = ctx
        .analyses
        .iter()
        .flat_map(|ch| ch.iter().map(|a| &a.phase))
        .collect();
    let xover_phi_grid = estimate_crossover_phase(&all_phases, &ideal.freqs);
    let xover_phi_lin: Vec<f64> = lin_freqs
        .iter()
        .map(|&f| {
            if f <= 0.0 || f >= 18_000.0 {
                0.0
            } else {
                interpolate_log(&ideal.freqs, &xover_phi_grid, f)
            }
        })
        .collect();

    // 2. Inter-speaker time alignment from acoustic timing reference chirp (when present).
    // Positive `dt` means Right arrived later than Left, so Left is delayed by `+dt/2` and Right
    // advanced by `-dt/2` around `MIXED_PRE_DELAY`, matching direct-sound arrival without
    // changing the average latency.
    let align_samples = median_lr_delay_samples(ctx.analyses[0], ctx.analyses[1])
        .filter(|dt| dt.abs() >= MIN_TIME_ALIGN_SAMPLES)
        .map_or(0.0, |dt| {
            dt.clamp(-MAX_TIME_ALIGN_SAMPLES, MAX_TIME_ALIGN_SAMPLES)
        });

    // 3. Post-magnitude-EQ L vs R FDW bass phase alignment (45–260 Hz), weighted by coherence².
    let lr_corr_grid =
        estimate_lr_bass_phase_corr(ctx.analyses, &ideal.freqs, &phi_mins, bin_hz, align_samples);
    let lr_corr_lin: Vec<f64> = lin_freqs
        .iter()
        .map(|&f| {
            if !(30.0..=300.0).contains(&f) {
                0.0
            } else {
                interpolate_log(&ideal.freqs, &lr_corr_grid, f)
            }
        })
        .collect();

    let rate = f64::from(SAMPLE_RATE);
    let kernels: [Vec<f32>; 2] = [0, 1].map(|c| {
        let sign_lr = if c == 0 { -0.5 } else { 0.5 };
        let ch_delay_s =
            (MIXED_PRE_DELAY as f64 + if c == 0 { 0.5 } else { -0.5 } * align_samples) / rate;
        let mut phi = Vec::with_capacity(bins);
        for k in 0..bins {
            let f = lin_freqs[k];
            let delay_phi = -TAU * f * ch_delay_s;
            let p = if k == 0 || k + 1 == bins {
                0.0
            } else {
                phi_mins[c][k] - xover_phi_lin[k] + sign_lr * lr_corr_lin[k] + delay_phi
            };
            phi.push(p);
        }
        synthesise_ir(&mags[c], &phi, FIR_TAPS, true)
    });

    finish_fir_design(ctx, &ideal, kernels, MIXED_PRE_DELAY)
}

fn finish_fir_design(
    ctx: &DesignContext<'_>,
    ideal: &IdealTarget,
    kernels: [Vec<f32>; 2],
    pre_delay_samples: usize,
) -> Design {
    let freqs = &ideal.freqs;
    let fir = FirKernel::new(SAMPLE_RATE, kernels, pre_delay_samples);

    let eq_curves: [Vec<f64>; 2] = [0, 1].map(|c| fir.magnitude_db(c, freqs));
    let max_gain = (0..2)
        .flat_map(|c| eq_curves[c].iter().map(move |v| v + ideal.trim_db[c]))
        .fold(f64::NEG_INFINITY, f64::max);
    let preamp_db = if max_gain > 0.0 {
        -((max_gain + 0.5) * 10.0).ceil() / 10.0
    } else {
        0.0
    };

    let channels = [0, 1].map(|c| {
        let target = ideal.targets[c].clone();
        let measured = ideal.measured[c].clone();
        let predicted = Response {
            freqs: freqs.clone(),
            db: measured
                .db
                .iter()
                .zip(&eq_curves[c])
                .map(|(m, e)| m + e + ideal.trim_db[c])
                .collect(),
        };
        let rms = |r: &Response, offset: f64| {
            let (sum, n) = r
                .freqs
                .iter()
                .zip(&r.db)
                .filter(|(f, _)| target.in_range(**f))
                .fold((0.0, 0usize), |(s, n), (&f, &d)| {
                    (s + (d - target.db_at(f) - offset).powi(2), n + 1)
                });
            if n == 0 { 0.0 } else { (sum / n as f64).sqrt() }
        };
        ChannelDesign {
            rms_before_db: rms(&measured, 0.0),
            rms_after_db: rms(&predicted, ideal.trim_db[c]),
            target,
            filters: Vec::new(),
            auto: None,
            measured,
            predicted,
        }
    });

    Design {
        channels,
        eq: EqSet {
            preamp_db,
            trim_db: ideal.trim_db,
            channels: [Vec::new(), Vec::new()],
            fir: Some(fir),
        },
        options: *ctx.options,
        imbalance_db: ideal.imbalance_db,
    }
}

/// Interpolates the log-grid target `gain_db` onto the linear FFT grid, tapering cleanly to 0 dB
/// at DC and Nyquist.
fn linear_magnitude_grid(freqs: &[f64], gain_db: &[f64], bin_hz: f64, bins: usize) -> Vec<f64> {
    let mut mag = Vec::with_capacity(bins);
    for k in 0..bins {
        let f = k as f64 * bin_hz;
        let g = if k == 0 || k + 1 == bins || !(15.0..=22_500.0).contains(&f) {
            0.0
        } else {
            let mut v = interpolate_log(freqs, gain_db, f);
            if f > 20_000.0 {
                let t = ((22_500.0 - f) / 2_500.0).clamp(0.0, 1.0);
                v *= 0.5 - 0.5 * (PI * t).cos();
            }
            v
        };
        mag.push(db_to_amplitude(g));
    }
    mag
}

/// Converts one-sided `(mag, phase)` on `SYNTH_FFT_LEN` into a windowed `taps`-sample impulse.
fn synthesise_ir(mag: &[f64], phase: &[f64], taps: usize, fade_head: bool) -> Vec<f32> {
    let mut planner = RealFftPlanner::<f64>::new();
    let ifft = planner.plan_fft_inverse(SYNTH_FFT_LEN);
    let mut spec: Vec<Complex<f64>> = mag
        .iter()
        .zip(phase)
        .enumerate()
        .map(|(k, (&m, &p))| {
            if k == 0 || k + 1 == mag.len() {
                Complex::new(m, 0.0)
            } else {
                Complex::from_polar(m, p)
            }
        })
        .collect();
    let mut time = ifft.make_output_vec();
    ifft.process(&mut spec, &mut time)
        .expect("buffer sizes match the plan");

    let inv_n = 1.0 / SYNTH_FFT_LEN as f64;
    let mut h: Vec<f64> = time[..taps].iter().map(|&v| v * inv_n).collect();
    if fade_head {
        let head = 512.min(taps / 8);
        for (i, v) in h.iter_mut().enumerate().take(head) {
            *v *= 0.5 - 0.5 * (PI * i as f64 / head as f64).cos();
        }
    }
    let tail = taps / 10;
    let tail_start = taps - tail;
    for (i, v) in h[tail_start..].iter_mut().enumerate() {
        *v *= 0.5 + 0.5 * (PI * i as f64 / tail as f64).cos();
    }
    h.into_iter().map(|v| v as f32).collect()
}

/// Estimates the speaker's smooth 4th-order (~360°) crossover excess phase (radians, 0 above
/// 12 kHz, anchored to `2π` below 150 Hz) from the 4 ms window across all valid positions.
///
/// Only captures whose 200–350 Hz low-frequency plateau sits in `250°..=420°` are accepted
/// (a 4th-order LR4 crossover normalised at 8–12 kHz reads ~280–345° at 200–350 Hz, whereas
/// 2nd-order ~180° crossovers sit below 190° and are skipped cleanly so no synthetic bass
/// rotation is injected).
fn estimate_crossover_phase(
    phases: &[&crate::dsp::phase::PhaseAnalysis],
    freqs: &[f64],
) -> Vec<f64> {
    let n = freqs.len();
    let plateau_indices: Vec<usize> = freqs
        .iter()
        .enumerate()
        .filter(|&(_, &f)| (200.0..=350.0).contains(&f))
        .map(|(i, _)| i)
        .collect();
    if plateau_indices.is_empty() {
        return vec![0.0; n];
    }

    let mut valid: Vec<&[f64]> = Vec::new();
    let mut plateau_buf = Vec::with_capacity(plateau_indices.len());
    for pa in phases {
        let p = &pa.xover_excess_phase_rad;
        if p.len() == n {
            plateau_buf.clear();
            plateau_buf.extend(plateau_indices.iter().map(|&i| p[i].to_degrees()));
            plateau_buf.sort_by(f64::total_cmp);
            let plateau_deg = plateau_buf[plateau_buf.len() / 2];
            // Accept only genuine ~360° (4th-order) crossover rotations; skip 2nd-order
            // (~180°) crossovers and comb-induced unwrap jumps cleanly.
            if (250.0..=420.0).contains(&plateau_deg) {
                valid.push(p.as_slice());
            }
        }
    }
    if valid.is_empty() {
        return vec![0.0; n];
    }

    // Pointwise median across valid captures, then heavy 1/2-oct smoothing so only the smooth
    // speaker crossover remains (zero desk-bounce wiggles).
    let mut med = vec![0.0; n];
    let mut scratch = Vec::with_capacity(valid.len());
    for i in 0..n {
        scratch.clear();
        scratch.extend(valid.iter().map(|v| v[i]));
        scratch.sort_by(f64::total_cmp);
        med[i] = scratch[scratch.len() / 2];
    }

    // Smooth on 1/2-octave boxcar, tapering gently toward 2*pi below 120 Hz and 0 above 10 kHz.
    let half = 24usize; // 1/4 oct each side on 96 ppo grid
    let mut out = vec![0.0; n];
    for (i, &f) in freqs.iter().enumerate() {
        let lo = i.saturating_sub(half);
        let hi = (i + half).min(n - 1);
        let avg = med[lo..=hi].iter().sum::<f64>() / (hi - lo + 1) as f64;
        if f < 150.0 {
            let t = ((f - 50.0) / 100.0).clamp(0.0, 1.0);
            let w = 0.5 - 0.5 * (PI * t).cos();
            out[i] = TAU * (1.0 - w) + avg * w;
        } else if f > 10_000.0 {
            let t = ((16_000.0 - f) / 6_000.0).clamp(0.0, 1.0);
            out[i] = avg * (0.5 - 0.5 * (PI * t).cos());
        } else {
            out[i] = avg;
        }
    }
    out
}

/// Computes the coherence-weighted L−R residual phase correction (radians) in `45–260 Hz` after
/// accounting for the minimum-phase EQ's own phase shift and any applied inter-speaker time
/// alignment `align_samples`.
///
/// Compares paired per-position captures using [`crate::dsp::phase::PhaseAnalysis::signed_fdw_phase_rad`]
/// plus each pair's measured inter-speaker timing offset when an acoustic timing chirp was present
/// (gracefully falling back to peak-aligned phase on legacy recordings without a chirp).
fn estimate_lr_bass_phase_corr(
    analyses: [&[crate::dsp::sweep::SweepAnalysis]; 2],
    freqs: &[f64],
    phi_mins: &[Vec<f64>; 2],
    bin_hz: f64,
    align_samples: f64,
) -> Vec<f64> {
    let n = freqs.len();
    let pairs = analyses[0].len().min(analyses[1].len());
    if pairs == 0
        || analyses[0][..pairs]
            .iter()
            .any(|a| a.phase.fdw_phase_rad.len() != n)
        || analyses[1][..pairs]
            .iter()
            .any(|a| a.phase.fdw_phase_rad.len() != n)
    {
        return vec![0.0; n];
    }

    let bins = phi_mins[0].len();
    let rate = f64::from(SAMPLE_RATE);
    let phi_min_at = |c: usize, f: f64| -> f64 {
        let k = (f / bin_hz).clamp(0.0, (bins - 2) as f64);
        let i = k.floor() as usize;
        let t = k - i as f64;
        phi_mins[c][i] * (1.0 - t) + phi_mins[c][i + 1] * t
    };

    let mut mean_diff = vec![0.0; n];
    let mut coh = vec![0.0; n];
    for (i, &f) in freqs.iter().enumerate() {
        let z = analyses[0][..pairs]
            .iter()
            .zip(&analyses[1][..pairs])
            .map(|(l, r)| {
                let dt_residual = lr_delay_samples(l, r).unwrap_or(0.0) - align_samples;
                let d = wrap_pi(
                    l.phase.signed_fdw_phase_rad(i) - r.phase.signed_fdw_phase_rad(i)
                        + TAU * f * dt_residual / rate,
                );
                Complex::from_polar(1.0, d)
            })
            .sum::<Complex<f64>>()
            / pairs as f64;
        coh[i] = z.norm();
        mean_diff[i] = wrap_pi(z.arg() + phi_min_at(0, f) - phi_min_at(1, f));
    }

    // Smooth over ±1/8 octave weighted by coherence² and gate to 45–260 Hz with raised cosines.
    let half = 12usize;
    let mut corr = vec![0.0; n];
    for (i, &f) in freqs.iter().enumerate() {
        let band_w = if (45.0..=65.0).contains(&f) {
            0.5 - 0.5 * (PI * (f - 45.0) / 20.0).cos()
        } else if (65.0..=180.0).contains(&f) {
            1.0
        } else if (180.0..=260.0).contains(&f) {
            0.5 + 0.5 * (PI * (f - 180.0) / 80.0).cos()
        } else {
            0.0
        };
        if band_w == 0.0 {
            continue;
        }
        let lo = i.saturating_sub(half);
        let hi = (i + half).min(n - 1);
        let mut z = Complex::new(0.0, 0.0);
        let mut w_sum = 0.0;
        for j in lo..=hi {
            let w = coh[j] * coh[j];
            z += Complex::from_polar(w, mean_diff[j]);
            w_sum += w;
        }
        if w_sum > 1e-6 {
            let avg = z / w_sum;
            let conf = avg.norm().min(1.0);
            corr[i] = avg.arg() * conf * conf * band_w;
        }
    }
    corr
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::spectrum::grid;

    #[test]
    fn min_phase_fir_tracks_target_magnitude_with_zero_pre_ringing() {
        let freqs = grid();
        // Synthetic target: -12 dB narrow bass notch at 98 Hz + -6 dB treble roll-off.
        let gain_db: Vec<f64> = freqs
            .iter()
            .map(|&f| {
                let notch = -12.0 * (-((f / 98.0).log2() / 0.04).powi(2)).exp();
                let shelf = if f > 4_000.0 {
                    -6.0 * ((f / 4_000.0).log2() / 2.0).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                notch + shelf
            })
            .collect();
        let bin_hz = f64::from(SAMPLE_RATE) / SYNTH_FFT_LEN as f64;
        let bins = SYNTH_FFT_LEN / 2 + 1;
        let mag = linear_magnitude_grid(&freqs, &gain_db, bin_hz, bins);
        let phi = min_phase_rad(&mag);
        let ir = synthesise_ir(&mag, &phi, FIR_TAPS, false);
        let peak_idx = ir
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
            .map_or(0, |(i, _)| i);
        assert!(
            peak_idx <= 4,
            "minimum-phase peak should sit at t≈0, got {peak_idx}"
        );

        let fir = FirKernel::new(SAMPLE_RATE, [ir.clone(), ir], 0);
        let got = fir.magnitude_db(0, &freqs);
        let rms = (freqs
            .iter()
            .zip(&gain_db)
            .zip(&got)
            .filter(|&((&f, _), _)| (30.0..=18_000.0).contains(&f))
            .map(|((_, &t), &g)| (g - t).powi(2))
            .sum::<f64>()
            / 800.0)
            .sqrt();
        assert!(rms < 0.25, "min-phase FIR magnitude RMS error {rms:.3} dB");
    }

    #[test]
    fn mixed_phase_fir_has_low_pre_ringing_and_exact_delay() {
        let freqs = grid();
        let gain_db = vec![-3.0; freqs.len()];
        let bin_hz = f64::from(SAMPLE_RATE) / SYNTH_FFT_LEN as f64;
        let bins = SYNTH_FFT_LEN / 2 + 1;
        let mag = linear_magnitude_grid(&freqs, &gain_db, bin_hz, bins);
        let phi_min = min_phase_rad(&mag);
        let delay_s = MIXED_PRE_DELAY as f64 / f64::from(SAMPLE_RATE);
        let phi: Vec<f64> = (0..bins)
            .map(|k| {
                if k == 0 || k + 1 == bins {
                    0.0
                } else {
                    phi_min[k] - TAU * (k as f64 * bin_hz) * delay_s
                }
            })
            .collect();
        let ir = synthesise_ir(&mag, &phi, FIR_TAPS, true);
        let (peak_idx, peak_val) = ir
            .iter()
            .enumerate()
            .fold((0, 0.0f32), |(bi, bv), (i, &v)| {
                if v.abs() > bv { (i, v.abs()) } else { (bi, bv) }
            });
        assert!(
            peak_idx.abs_diff(MIXED_PRE_DELAY) <= 4,
            "expected peak near {MIXED_PRE_DELAY}, got {peak_idx}"
        );
        let pre_peak = ir[..peak_idx - 96]
            .iter()
            .map(|v| v.abs())
            .fold(0.0f32, f32::max);
        let pre_db = 20.0 * f64::from(pre_peak / peak_val.max(1e-12)).max(1e-9).log10();
        assert!(pre_db < -45.0, "pre-ringing too high: {pre_db:.1} dB");
    }

    fn phase_from_ir(ir: &[f64]) -> crate::dsp::phase::PhaseAnalysis {
        let peak = ir
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
            .map_or(0, |(i, _)| i);
        crate::dsp::phase::PhaseAnalysis::analyze(ir, peak, f64::from(SAMPLE_RATE))
    }

    #[test]
    fn crossover_phase_estimator_linearises_lr4_and_skips_second_order() {
        let rate = f64::from(SAMPLE_RATE);
        let freqs = grid();
        let peak = 2000;

        // 4th-order Linkwitz-Riley (LR4) crossover at 2 kHz has exact 2nd-order all-pass phase
        // with Q = 1/sqrt(2) (~360° total rotation).
        let mut ir_lr4 = vec![0.0; 1 << 15];
        ir_lr4[peak] = 1.0;
        let lr4 =
            crate::dsp::biquad::Biquad::all_pass(rate, 2_000.0, std::f64::consts::FRAC_1_SQRT_2);
        lr4.process(&mut ir_lr4[peak..]);
        let p_lr4 = phase_from_ir(&ir_lr4);
        let est_lr4 = estimate_crossover_phase(&[&p_lr4], &freqs);
        let i50 = freqs
            .iter()
            .enumerate()
            .min_by(|a, b| (a.1 - 50.0).abs().total_cmp(&(b.1 - 50.0).abs()))
            .map_or(0, |(i, _)| i);
        let i200 = freqs
            .iter()
            .enumerate()
            .min_by(|a, b| (a.1 - 200.0).abs().total_cmp(&(b.1 - 200.0).abs()))
            .map_or(0, |(i, _)| i);
        let i12k = freqs
            .iter()
            .enumerate()
            .min_by(|a, b| (a.1 - 12_000.0).abs().total_cmp(&(b.1 - 12_000.0).abs()))
            .map_or(0, |(i, _)| i);
        assert!(
            (est_lr4[i50].to_degrees() - 360.0).abs() < 15.0,
            "expected ~360° LR4 low-frequency anchor at 50 Hz, got {:.1}°",
            est_lr4[i50].to_degrees()
        );
        assert!(
            (260.0..=360.0).contains(&est_lr4[i200].to_degrees()),
            "expected 260–360° LR4 phase at 200 Hz (normalised at 8–12 kHz), got {:.1}°",
            est_lr4[i200].to_degrees()
        );
        assert!(
            est_lr4[i12k].to_degrees().abs() < 20.0,
            "expected ~0° LR4 phase at 12 kHz, got {:.1}°",
            est_lr4[i12k].to_degrees()
        );

        // 2nd-order Linkwitz-Riley (LR2) crossover at 2 kHz is a 1st-order all-pass (~180°
        // rotation): must be skipped cleanly rather than blended to 360°.
        let k = (PI * 2_000.0 / rate).tan();
        let a1 = (k - 1.0) / (k + 1.0);
        let mut ir_lr2 = vec![0.0; 1 << 15];
        let mut x_prev = 0.0;
        let mut y_prev = 0.0;
        for (i, slot) in ir_lr2.iter_mut().enumerate() {
            let x = if i == peak { 1.0 } else { 0.0 };
            let y = a1 * x + x_prev - a1 * y_prev;
            *slot = y;
            x_prev = x;
            y_prev = y;
        }
        let p_lr2 = phase_from_ir(&ir_lr2);
        let est_lr2 = estimate_crossover_phase(&[&p_lr2], &freqs);
        assert!(
            est_lr2.iter().all(|&p| p == 0.0),
            "2nd-order (~180°) crossover must be skipped, got max {:.1}°",
            est_lr2
                .iter()
                .map(|p| p.abs().to_degrees())
                .fold(0.0_f64, f64::max)
        );
    }
}
