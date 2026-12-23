//! Minimum-phase FIR correction renderer built from [`IdealTarget`].
//!
//! Realises the safe magnitude target `G_ideal(f)` in a causal 16,384-tap (`341.3 ms`, 2.93 Hz
//! resolution) minimum-phase kernel (~0 ms latency, zero pre-ringing, active modal damping).
//! Using 16,384 taps keeps the kernel inside a single uniform `zita-convolver` partition level at
//! PipeWire's default 1024-sample quantum, avoiding EasyEffects 8.3.0's
//! `Convproc::start_process(0, SCHED_FIFO)` inter-level partition shift bug.

use std::f64::consts::PI;

use realfft::RealFftPlanner;
use realfft::num_complex::Complex;

use super::fit::{ChannelDesign, Design};
use super::ideal::IdealTarget;
use super::method::DesignContext;
use super::{EqSet, FirKernel};
use crate::dsp::phase::min_phase_rad;
use crate::dsp::spectrum::{Response, interpolate_log};
use crate::dsp::{SAMPLE_RATE, db_to_amplitude};

/// Output FIR kernel length (`16384 / 48000 ≈ 341.3 ms`, 2.93 Hz resolution; fits in a single
/// `zita-convolver` level at PipeWire's default 1024 quantum).
pub const FIR_TAPS: usize = 1 << 14;
/// Synthesis FFT length (4× [`FIR_TAPS`] for fine bass resolution and zero time-domain aliasing).
const SYNTH_FFT_LEN: usize = 1 << 16;

/// Designs a causal minimum-phase FIR correction from `ctx`.
#[must_use]
pub fn design_min_phase(ctx: &DesignContext<'_>) -> Design {
    let ideal = IdealTarget::build(ctx);
    let bin_hz = f64::from(SAMPLE_RATE) / SYNTH_FFT_LEN as f64;
    let bins = SYNTH_FFT_LEN / 2 + 1;

    let kernels: [Vec<f32>; 2] = [0, 1].map(|c| {
        let mag = linear_magnitude_grid(&ideal.freqs, &ideal.gain_db[c], bin_hz, bins);
        let phi_min = min_phase_rad(&mag);
        synthesise_ir(&mag, &phi_min, FIR_TAPS)
    });

    finish_fir_design(ctx, &ideal, kernels)
}

fn finish_fir_design(
    ctx: &DesignContext<'_>,
    ideal: &IdealTarget,
    kernels: [Vec<f32>; 2],
) -> Design {
    let freqs = &ideal.freqs;
    let fir = FirKernel::new(SAMPLE_RATE, kernels, 0);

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
    let lo_taper_hz = 10.0;
    let lo_full_hz = freqs.first().copied().unwrap_or(20.0);
    let mut mag = Vec::with_capacity(bins);
    for k in 0..bins {
        let f = k as f64 * bin_hz;
        let g = if k == 0 || k + 1 == bins || !(lo_taper_hz..=22_500.0).contains(&f) {
            0.0
        } else {
            let mut v = interpolate_log(freqs, gain_db, f);
            if f < lo_full_hz {
                let t = ((f - lo_taper_hz) / (lo_full_hz - lo_taper_hz).max(1.0)).clamp(0.0, 1.0);
                v *= 0.5 - 0.5 * (PI * t).cos();
            } else if f > 20_000.0 {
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
fn synthesise_ir(mag: &[f64], phase: &[f64], taps: usize) -> Vec<f32> {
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
    let tail = taps / 10;
    let tail_start = taps - tail;
    for (i, v) in h[tail_start..].iter_mut().enumerate() {
        *v *= 0.5 + 0.5 * (PI * i as f64 / tail as f64).cos();
    }
    h.into_iter().map(|v| v as f32).collect()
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
        let ir = synthesise_ir(&mag, &phi, FIR_TAPS);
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
    fn min_phase_fir_tapers_sub_20hz_cuts_smoothly_without_step_ringing() {
        let freqs = grid();
        let bin_hz = f64::from(SAMPLE_RATE) / SYNTH_FFT_LEN as f64;
        let bins = SYNTH_FFT_LEN / 2 + 1;

        // 1. Even a hard -15 dB value right at 20 Hz must taper smoothly across 10..20 Hz
        //    without any single-bin step cliff.
        let flat_cut = vec![-15.0; freqs.len()];
        let flat_mag = linear_magnitude_grid(&freqs, &flat_cut, bin_hz, bins);
        for k in 1..=28 {
            let step_db = 20.0 * (flat_mag[k] / flat_mag[k - 1]).log10();
            assert!(
                step_db.abs() < 2.0,
                "abrupt sub-20 Hz taper step {:.2} dB between {:.1} and {:.1} Hz",
                step_db,
                (k - 1) as f64 * bin_hz,
                k as f64 * bin_hz
            );
        }

        // 2. Deep -15 dB cut at 22 Hz (e.g. full-range speaker with a 22 Hz room mode) must have
        //    no sub-20 Hz cliff and still reach full depth at 22 Hz.
        let gain_db: Vec<f64> = freqs
            .iter()
            .map(|&f| -15.0 * (-((f / 22.0).log2() / 0.15).powi(2)).exp())
            .collect();
        let mag = linear_magnitude_grid(&freqs, &gain_db, bin_hz, bins);
        for k in 1..=27 {
            let step_db = 20.0 * (mag[k] / mag[k - 1]).log10();
            assert!(
                step_db.abs() < 2.0,
                "abrupt sub-bass magnitude step {:.2} dB between {:.1} and {:.1} Hz",
                step_db,
                (k - 1) as f64 * bin_hz,
                k as f64 * bin_hz
            );
        }
        let phi = min_phase_rad(&mag);
        let ir = synthesise_ir(&mag, &phi, FIR_TAPS);
        let fir = FirKernel::new(SAMPLE_RATE, [ir.clone(), ir], 0);
        let got = fir.magnitude_db(0, &[22.0, 28.0]);
        assert!(
            (got[0] + 15.0).abs() < 0.8,
            "expected ~-15 dB at 22 Hz, got {:.2} dB",
            got[0]
        );
        assert!(
            got[1].abs() < 0.5,
            "expected ~0 dB at 28 Hz, got {:.2} dB",
            got[1]
        );
    }

    #[test]
    fn fir_magnitude_db_resolves_narrow_inter_bin_bass_notch() {
        let freqs = grid();
        let rate = f64::from(SAMPLE_RATE);
        // 42.48 Hz sits halfway between 16,384-point bins (14 * 2.93 = 41.02 Hz and 15 * 2.93 = 43.95 Hz).
        // Use a physical minimum-phase room-mode inverse notch (Q = 12, -14 dB).
        let notch = crate::dsp::biquad::Biquad::peaking(rate, 42.48, -14.0, 12.0);
        let gain_db: Vec<f64> = freqs.iter().map(|&f| notch.magnitude_db(rate, f)).collect();
        let bin_hz = rate / SYNTH_FFT_LEN as f64;
        let bins = SYNTH_FFT_LEN / 2 + 1;
        let mag = linear_magnitude_grid(&freqs, &gain_db, bin_hz, bins);
        let phi = min_phase_rad(&mag);
        let ir = synthesise_ir(&mag, &phi, FIR_TAPS);
        let fir = FirKernel::new(SAMPLE_RATE, [ir.clone(), ir], 0);
        let notch_db = fir.magnitude_db(0, &[42.48])[0];
        assert!(
            (notch_db + 14.0).abs() < 0.5,
            "4x zero-padded DTFT should resolve narrow inter-bin 42.48 Hz -14 dB notch within 0.5 dB, got {notch_db:.2} dB"
        );
    }
}
