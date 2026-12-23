//! Frequency-dependent windowing (FDW), minimum-phase / excess-phase decomposition, and
//! non-minimum-phase cancellation detection from a deconvolved impulse response.

use std::f64::consts::{PI, TAU};

use realfft::RealFftPlanner;
use realfft::num_complex::Complex;
use serde::{Deserialize, Serialize};

use super::spectrum::{grid, interpolate_log};
use super::{next_pow2, power_to_db};

/// FFT size for the multi-window FDW bank (`32768 / 48000 ≈ 682.7 ms`, `1.465 Hz` bins, > 2×
/// zero-padding for the widest `64 + 256 = 320 ms` window).
const BANK_FFT_LEN: usize = 1 << 15;
/// Octave-spaced post-peak window lengths (ms) for fast multi-window FDW evaluation.
const BANK_POST_MS: [f64; 8] = [2.0, 4.0, 8.0, 16.0, 32.0, 64.0, 128.0, 256.0];
/// Cycles used for the FDW direct-sound magnitude spectrum above the modal zone.
const FDW_MAG_CYCLES: f64 = 8.0;
/// Cycles used for the FDW phase & excess-group-delay analysis.
const FDW_PHASE_CYCLES: f64 = 6.0;
/// Excess group delay above this many wave cycles marks a non-minimum-phase cancellation.
const NON_MIN_PHASE_CYCLES: f64 = 1.5;
/// Minimum physical excess group delay (ms) required to flag a room/desk reflection cancellation
/// (~12 cm extra path; sub-0.35 ms high-frequency phase jitter belongs to the tweeter/filter edge).
const NON_MIN_PHASE_MIN_MS: f64 = 0.35;
/// Absolute excess group delay (ms) that also marks a non-minimum-phase dip in the bass.
const NON_MIN_PHASE_MS: f64 = 20.0;

/// Complex FDW and excess-phase diagnostics for one sweep impulse response, evaluated on the
/// standard log-frequency [`grid`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PhaseAnalysis {
    /// Uncalibrated FDW (~8-cycle) power `|H(f)|²` on [`grid`] frequencies.
    pub fdw_power: Vec<f64>,
    /// FDW (~6-cycle) wrapped phase (radians, `[-π, π]`), referenced to the direct-sound peak.
    pub fdw_phase_rad: Vec<f64>,
    /// FDW (~6-cycle) wrapped excess phase `arg(H / H_min)` (radians).
    pub excess_phase_rad: Vec<f64>,
    /// FDW (~6-cycle) excess group delay `-d(φ_excess)/dω`, in milliseconds.
    pub excess_gd_ms: Vec<f64>,
    /// True at frequencies showing a provable non-minimum-phase cancellation (large positive
    /// excess group delay spike), where no EQ boost or inversion should be attempted.
    pub non_min_phase: Vec<bool>,
    /// Fractional sample offset of the direct-sound peak relative to the integer peak index.
    pub peak_subsample: f64,
    /// True when the direct-sound impulse peak has negative polarity.
    pub inverted_polarity: bool,
}

impl PhaseAnalysis {
    /// Analyses `ir` around its direct-sound `peak` at sample rate `rate` Hz.
    #[must_use]
    pub fn analyze(ir: &[f64], peak: usize, rate: f64) -> Self {
        let freqs = grid();
        let n_grid = freqs.len();
        if ir.is_empty() || !rate.is_finite() || rate <= 0.0 {
            return Self {
                fdw_power: vec![0.0; n_grid],
                fdw_phase_rad: vec![0.0; n_grid],
                excess_phase_rad: vec![0.0; n_grid],
                excess_gd_ms: vec![0.0; n_grid],
                non_min_phase: vec![false; n_grid],
                peak_subsample: 0.0,
                inverted_polarity: false,
            };
        }

        let peak_subsample = bandlimited_peak_offset(ir, peak);
        let inverted_polarity = ir[peak % ir.len()] < 0.0;
        let pol = if inverted_polarity { -1.0 } else { 1.0 };

        let mut planner = RealFftPlanner::<f64>::new();
        let fft = planner.plan_fft_forward(BANK_FFT_LEN);
        let bin_hz = rate / BANK_FFT_LEN as f64;
        let bins = BANK_FFT_LEN / 2 + 1;

        // Precompute the 8 octave-spaced complex spectra referenced to t = 0 at the sub-sample peak.
        let mut bank: Vec<Vec<Complex<f64>>> = Vec::with_capacity(BANK_POST_MS.len());
        let mut buf = vec![0.0; BANK_FFT_LEN];
        let mut out = fft.make_output_vec();
        for &post_ms in &BANK_POST_MS {
            let pre_ms = (post_ms * 0.25).clamp(0.5, 64.0);
            fill_aligned_window(ir, peak, pre_ms, post_ms, rate, pol, &mut buf);
            fft.process(&mut buf, &mut out)
                .expect("buffer sizes match the plan");
            let spec: Vec<Complex<f64>> = out
                .iter()
                .enumerate()
                .map(|(k, &c)| {
                    let phase = TAU * (k as f64 * bin_hz) * (peak_subsample / rate);
                    c * Complex::from_polar(1.0, phase)
                })
                .collect();
            bank.push(spec);
        }

        // Evaluate FDW 8-cycle power and FDW 6-cycle complex transfer function on `grid()`.
        let mut fdw_power = Vec::with_capacity(n_grid);
        let mut fdw_mag_6 = Vec::with_capacity(n_grid);
        let mut fdw_phase_rad = Vec::with_capacity(n_grid);
        for &f in &freqs {
            let h_mag = eval_bank_complex(&bank, bin_hz, f, FDW_MAG_CYCLES);
            fdw_power.push(h_mag.norm_sqr());
            let h_ph = eval_bank_complex(&bank, bin_hz, f, FDW_PHASE_CYCLES);
            fdw_mag_6.push(h_ph.norm().max(1e-12));
            fdw_phase_rad.push(h_ph.arg());
        }

        // Compute minimum-phase reference for the FDW 6-cycle magnitude via real cepstrum.
        // Extrapolate any monotonic woofer high-pass roll-off below 20 Hz (down to 5 Hz) and
        // tweeter low-pass roll-off above 20 kHz (up to Nyquist) so Bode's gain-phase integral
        // does not see an artificial flat-shelf kink at the 20 Hz / 20 kHz grid boundaries.
        let mut lin_mag = vec![1e-12; bins];
        let log_mag_grid: Vec<f64> = fdw_mag_6.iter().map(|&m| m.ln()).collect();
        let half_oct = ((super::spectrum::POINTS_PER_OCTAVE * 0.5).round() as usize)
            .clamp(1, n_grid.saturating_sub(1));
        let f_lo = freqs[0];
        let f_hi = freqs[n_grid - 1];
        let lo_oct = (freqs[half_oct] / f_lo).log2().max(1e-6);
        let hi_oct = (f_hi / freqs[n_grid - 1 - half_oct]).log2().max(1e-6);
        let slope_lo = ((log_mag_grid[half_oct] - log_mag_grid[0]) / lo_oct).clamp(0.0, 8.0);
        let slope_hi = ((log_mag_grid[n_grid - 1] - log_mag_grid[n_grid - 1 - half_oct]) / hi_oct)
            .clamp(-16.0, 0.0);
        for (k, slot) in lin_mag.iter_mut().enumerate() {
            let f = k as f64 * bin_hz;
            let ln_m = if f < f_lo {
                let f_clamped = f.max(5.0);
                (log_mag_grid[0] + slope_lo * (f_clamped / f_lo).log2()).max(-27.6)
            } else if f > f_hi {
                (log_mag_grid[n_grid - 1] + slope_hi * (f / f_hi).log2()).max(-27.6)
            } else {
                interpolate_log(&freqs, &log_mag_grid, f)
            };
            *slot = ln_m.exp();
        }
        let phi_min_lin = min_phase_rad(&lin_mag);
        let lin_freqs: Vec<f64> = (0..bins).map(|k| k as f64 * bin_hz).collect();
        let phi_min_grid: Vec<f64> = freqs
            .iter()
            .map(|&f| interpolate_log(&lin_freqs, &phi_min_lin, f))
            .collect();

        // Unwrap excess phase cleanly and compute excess group delay `-d(phi_ex)/d(omega)`.
        let mut excess_wrapped = Vec::with_capacity(n_grid);
        for (&pt, &pm) in fdw_phase_rad.iter().zip(&phi_min_grid) {
            excess_wrapped.push(wrap_pi(pt - pm));
        }
        let excess_unwrapped = unwrap_phase(&excess_wrapped);
        let excess_gd_ms = group_delay_ms(&freqs, &excess_unwrapped);

        let non_min_phase: Vec<bool> = freqs
            .iter()
            .zip(&excess_gd_ms)
            .map(|(&f, &gd)| {
                let cycles = gd * f / 1000.0;
                (gd >= NON_MIN_PHASE_MIN_MS && cycles > NON_MIN_PHASE_CYCLES)
                    || (f < 250.0 && gd > NON_MIN_PHASE_MS)
            })
            .collect();

        Self {
            fdw_power,
            fdw_phase_rad,
            excess_phase_rad: excess_wrapped,
            excess_gd_ms,
            non_min_phase,
            peak_subsample,
            inverted_polarity,
        }
    }

    /// FDW (~6-cycle) wrapped phase at [`grid`] index `idx` with the direct-sound impulse's
    /// physical polarity restored (`+π` when [`Self::inverted_polarity`] is true).
    ///
    /// Use this instead of [`Self::fdw_phase_rad`] whenever comparing Left against Right, so a
    /// polarity inversion on one speaker is preserved rather than masked.
    #[must_use]
    pub fn signed_fdw_phase_rad(&self, idx: usize) -> f64 {
        let p = self.fdw_phase_rad[idx];
        if self.inverted_polarity {
            wrap_pi(p + PI)
        } else {
            p
        }
    }
}

/// Computes the causal minimum-phase phase spectrum (radians) for a one-sided magnitude spectrum
/// `mag` of length `N/2 + 1` (where `N` is a power of two) via the real cepstrum.
#[must_use]
pub fn min_phase_rad(mag: &[f64]) -> Vec<f64> {
    if mag.len() < 2 {
        return vec![0.0; mag.len()];
    }
    let n = (mag.len() - 1) * 2;
    debug_assert_eq!(n, next_pow2(n));
    let mut planner = RealFftPlanner::<f64>::new();
    let ifft = planner.plan_fft_inverse(n);
    let fft = planner.plan_fft_forward(n);

    // Log-magnitude is real and even, so its inverse real FFT gives N * real_cepstrum.
    let mut log_spec: Vec<Complex<f64>> = mag
        .iter()
        .map(|&m| Complex::new(m.max(1e-12).ln(), 0.0))
        .collect();
    let mut cep = ifft.make_output_vec();
    ifft.process(&mut log_spec, &mut cep)
        .expect("buffer sizes match the plan");

    let inv_n = 1.0 / n as f64;
    cep[0] *= inv_n;
    for v in &mut cep[1..n / 2] {
        *v *= 2.0 * inv_n;
    }
    cep[n / 2] *= inv_n;
    cep[n / 2 + 1..].fill(0.0);

    let mut min_spec = fft.make_output_vec();
    fft.process(&mut cep, &mut min_spec)
        .expect("buffer sizes match the plan");
    min_spec.iter().map(|c| c.im).collect()
}

/// Evaluates the multi-window FDW complex spectrum at `freq` Hz for a target window of `cycles`.
fn eval_bank_complex(
    bank: &[Vec<Complex<f64>>],
    bin_hz: f64,
    freq: f64,
    cycles: f64,
) -> Complex<f64> {
    let target_ms = (cycles / freq.max(1.0) * 1000.0)
        .clamp(BANK_POST_MS[0], BANK_POST_MS[BANK_POST_MS.len() - 1]);
    // Find adjacent octave windows spanning `target_ms`.
    let pos = (target_ms / BANK_POST_MS[0]).log2();
    let lo = (pos.floor() as usize).min(bank.len() - 1);
    let hi = (lo + 1).min(bank.len() - 1);
    let t = (pos - lo as f64).clamp(0.0, 1.0);

    let s0 = interp_spec_complex(&bank[lo], bin_hz, freq);
    if lo == hi {
        return s0;
    }
    let s1 = interp_spec_complex(&bank[hi], bin_hz, freq);
    // Interpolate log-magnitude and circular phase smoothly between adjacent windows.
    let m0 = s0.norm().max(1e-12);
    let m1 = s1.norm().max(1e-12);
    let mag = (m0.ln() * (1.0 - t) + m1.ln() * t).exp();
    let dphi = wrap_pi(s1.arg() - s0.arg());
    let phase = wrap_pi(s0.arg() + t * dphi);
    Complex::from_polar(mag, phase)
}

fn interp_spec_complex(spec: &[Complex<f64>], bin_hz: f64, freq: f64) -> Complex<f64> {
    let last = (spec.len() - 1) as f64;
    let x = (freq / bin_hz).clamp(0.0, last);
    let i = (x.floor() as usize).min(spec.len() - 2);
    let t = x - i as f64;
    spec[i] * (1.0 - t) + spec[i + 1] * t
}

/// Fills `buf` circularly so the direct-sound `peak` lands at index 0, applying half-Hann
/// pre-peak and post-peak windows.
fn fill_aligned_window(
    ir: &[f64],
    peak: usize,
    pre_ms: f64,
    post_ms: f64,
    rate: f64,
    pol: f64,
    buf: &mut [f64],
) {
    buf.fill(0.0);
    let n = ir.len();
    let m = buf.len();
    let pre = ((pre_ms * rate / 1000.0).round() as usize).clamp(1, m / 2 - 1);
    let post = ((post_ms * rate / 1000.0).round() as usize).clamp(1, m / 2);
    let n_isize = n as isize;
    // Post-peak [0..post]: half-Hann decay from 1.0 at peak down to 0.0.
    for (i, slot) in buf.iter_mut().enumerate().take(post) {
        let w = 0.5 + 0.5 * (PI * i as f64 / post as f64).cos();
        *slot = ir[(peak + i) % n] * w * pol;
    }
    // Pre-peak [m - pre..m]: half-Hann rise from 0.0 up to 1.0 just before peak.
    for i in 1..=pre {
        let w = 0.5 + 0.5 * (PI * i as f64 / pre as f64).cos();
        let src = (peak as isize - i as isize).rem_euclid(n_isize) as usize;
        buf[m - i] = ir[src] * w * pol;
    }
}

/// Sub-sample offset (`[-0.5, 0.5]` samples) of the bandlimited impulse peak around `peak` via
/// golden-section maximization of a 16-tap Kaiser-windowed (`β = 8`) Whittaker-Shannon `sinc`
/// interpolator.
///
/// Unlike a 3-point `abs()` parabola (which flips the negative first `sinc` sidelobe and errs by
/// up to `0.22` samples = `33°` at `20 kHz`), windowed-sinc interpolation recovers fractional
/// arrival times of bandlimited sweeps and timing chirps to `< 0.001` samples.
#[must_use]
pub fn bandlimited_peak_offset(ir: &[f64], peak: usize) -> f64 {
    const HALF_TAPS: isize = 24;
    const KAISER_BETA: f64 = 5.5;
    let n = ir.len();
    if n < (2 * HALF_TAPS as usize + 1) {
        return 0.0;
    }
    let pol = if ir[peak % n] < 0.0 { -1.0 } else { 1.0 };
    if ir[peak % n].abs() < 1e-30 {
        return 0.0;
    }
    let n_isize = n as isize;
    let mut local = [0.0_f64; (2 * HALF_TAPS + 1) as usize];
    for (idx, m) in (-HALF_TAPS..=HALF_TAPS).enumerate() {
        let src = (peak as isize + m).rem_euclid(n_isize) as usize;
        local[idx] = ir[src] * pol;
    }
    let inv_i0_beta = 1.0 / bessel_i0(KAISER_BETA);
    let eval = |delta: f64| -> f64 {
        let mut sum = 0.0;
        for (idx, m) in (-HALF_TAPS..=HALF_TAPS).enumerate() {
            let x = delta - m as f64;
            if x.abs() < 1e-12 {
                sum += local[idx];
                continue;
            }
            let r = x / (HALF_TAPS as f64 + 0.5);
            if r.abs() >= 1.0 {
                continue;
            }
            let pix = PI * x;
            let sinc = pix.sin() / pix;
            let win = bessel_i0(KAISER_BETA * (1.0 - r * r).sqrt()) * inv_i0_beta;
            sum += local[idx] * sinc * win;
        }
        sum
    };

    // Golden-section search on [-0.5, 0.5] (28 steps -> interval < 1e-6 samples).
    let phi = 0.5 * (5.0_f64.sqrt() - 1.0);
    let (mut a, mut b) = (-0.5_f64, 0.5_f64);
    let mut c = b - phi * (b - a);
    let mut d = a + phi * (b - a);
    let mut fc = eval(c);
    let mut fd = eval(d);
    for _ in 0..28 {
        if fc >= fd {
            b = d;
            d = c;
            fd = fc;
            c = b - phi * (b - a);
            fc = eval(c);
        } else {
            a = c;
            c = d;
            fc = fd;
            d = a + phi * (b - a);
            fd = eval(d);
        }
    }
    (0.5 * (a + b)).clamp(-0.5, 0.5)
}

/// Zeroth-order modified Bessel function of the first kind `I₀(x)` (series accurate to `< 1e-15`).
fn bessel_i0(x: f64) -> f64 {
    let half_x = 0.5 * x;
    let t = half_x * half_x;
    let mut sum = 1.0;
    let mut term = 1.0;
    for k in 1..=20 {
        term *= t / f64::from(k * k);
        sum += term;
        if term < sum * 1e-16 {
            break;
        }
    }
    sum
}

/// Wraps an angle in radians into `[-π, π]` in O(1), returning `0.0` for non-finite inputs.
#[must_use]
pub fn wrap_pi(a: f64) -> f64 {
    if !a.is_finite() {
        return 0.0;
    }
    (a + PI).rem_euclid(TAU) - PI
}

fn unwrap_phase(wrapped: &[f64]) -> Vec<f64> {
    let mut out = Vec::with_capacity(wrapped.len());
    let mut acc = 0.0;
    for (i, &p) in wrapped.iter().enumerate() {
        if i == 0 {
            acc = p;
        } else {
            acc += wrap_pi(p - wrapped[i - 1]);
        }
        out.push(acc);
    }
    out
}

fn group_delay_ms(freqs: &[f64], unwrapped_phase: &[f64]) -> Vec<f64> {
    let n = freqs.len();
    if n < 2 {
        return vec![0.0; n];
    }
    let mut gd = vec![0.0; n];
    for (i, slot) in gd.iter_mut().enumerate().take(n) {
        let (lo, hi) = if i == 0 {
            (0, 1)
        } else if i + 1 == n {
            (n - 2, n - 1)
        } else {
            (i - 1, i + 1)
        };
        let dw = TAU * (freqs[hi] - freqs[lo]);
        let dphi = unwrapped_phase[hi] - unwrapped_phase[lo];
        *slot = if dw.abs() > 1e-12 {
            -dphi / dw * 1000.0
        } else {
            0.0
        };
    }
    gd
}

/// Evaluates the calibrated two-regime power in dB (long-window bass below 200 Hz smoothly
/// blended into FDW direct sound above 350 Hz), returning power values on the standard [`grid`].
#[must_use]
pub fn blend_two_regime_power(
    long_grid_db: &[f64],
    fdw_grid_db: &[f64],
    freqs: &[f64],
) -> Vec<f64> {
    freqs
        .iter()
        .zip(long_grid_db)
        .zip(fdw_grid_db)
        .map(|((&f, &lo_db), &hi_db)| {
            let w_hi = if f <= 200.0 {
                0.0
            } else if f >= 350.0 {
                1.0
            } else {
                let t = (f / 200.0).log2() / (350.0 / 200.0_f64).log2();
                0.5 - 0.5 * (PI * t).cos()
            };
            // Blend in dB (geometric mean in power) for a seamless crossover without ripples.
            lo_db * (1.0 - w_hi) + hi_db * w_hi
        })
        .collect()
}

/// Helper converting FDW power to dB on the grid.
#[must_use]
pub fn fdw_power_to_db(power: &[f64]) -> Vec<f64> {
    power.iter().map(|&p| power_to_db(p)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::SAMPLE_RATE;
    use crate::dsp::biquad::Biquad;

    #[test]
    fn min_phase_rad_matches_minimum_phase_biquad() {
        let n = 1 << 13;
        let rate = f64::from(SAMPLE_RATE);
        let bq = Biquad::peaking(rate, 400.0, -9.0, 4.0);
        let bin_hz = rate / n as f64;
        let mag: Vec<f64> = (0..=n / 2)
            .map(|k| bq.response(rate, k as f64 * bin_hz).norm())
            .collect();
        let phi_min = min_phase_rad(&mag);
        for &f in &[50.0, 200.0, 350.0, 400.0, 450.0, 1000.0, 5000.0] {
            let k = (f / bin_hz).round() as usize;
            let expected = bq.phase_rad(rate, k as f64 * bin_hz);
            let err = wrap_pi(phi_min[k] - expected).abs();
            assert!(
                err < 0.02,
                "{f} Hz: min_phase={:.4}, biquad={:.4}, err={err:.4}",
                phi_min[k],
                expected
            );
        }
    }

    #[test]
    fn unit_impulse_has_zero_excess_group_delay_and_no_cancellations() {
        let mut ir = vec![0.0; 1 << 16];
        let peak = 2000;
        ir[peak] = 1.0;
        let pa = PhaseAnalysis::analyze(&ir, peak, f64::from(SAMPLE_RATE));
        assert!(!pa.inverted_polarity);
        assert!(pa.peak_subsample.abs() < 1e-6);
        assert!(pa.non_min_phase.iter().all(|&b| !b));
        let freqs = grid();
        for (&f, &gd) in freqs.iter().zip(&pa.excess_gd_ms) {
            if (40.0..=15_000.0).contains(&f) {
                assert!(gd.abs() < 0.1, "{f:.1} Hz excess GD {gd:.3} ms");
            }
        }
    }

    #[test]
    fn non_minimum_phase_allpass_produces_positive_excess_group_delay() {
        let rate = f64::from(SAMPLE_RATE);
        let ap = Biquad::all_pass(rate, 100.0, 3.0);
        let mut ir = vec![0.0; 1 << 16];
        let peak = 1000;
        ir[peak] = 1.0;
        ap.process(&mut ir[peak..]);
        let actual_peak = ir
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
            .map_or(peak, |(i, _)| i);
        let pa = PhaseAnalysis::analyze(&ir, actual_peak, rate);
        let freqs = grid();
        let i100 = freqs
            .iter()
            .enumerate()
            .min_by(|a, b| (a.1 - 100.0).abs().total_cmp(&(b.1 - 100.0).abs()))
            .map_or(0, |(i, _)| i);
        // 2nd-order allpass at 100 Hz Q=3 has peak group delay ≈ 2*Q / (pi*f0) ≈ 19 ms.
        assert!(
            pa.excess_gd_ms[i100] > 8.0,
            "expected large excess GD at 100 Hz, got {:.2} ms",
            pa.excess_gd_ms[i100]
        );
    }

    #[test]
    fn wrap_pi_handles_large_and_non_finite_angles() {
        assert_eq!(wrap_pi(f64::NAN), 0.0);
        assert_eq!(wrap_pi(f64::INFINITY), 0.0);
        assert_eq!(wrap_pi(f64::NEG_INFINITY), 0.0);
        assert!((wrap_pi(0.0)).abs() < 1e-12);
        assert!((wrap_pi(1e9 * TAU + 0.5) - 0.5).abs() < 1e-6);
        assert!((wrap_pi(-1e9 * TAU - 0.5) + 0.5).abs() < 1e-6);
    }

    #[test]
    fn signed_fdw_phase_preserves_inverted_polarity() {
        let rate = f64::from(SAMPLE_RATE);
        let peak = 2000;
        let mut ir_pos = vec![0.0; 1 << 16];
        ir_pos[peak] = 1.0;
        let mut ir_neg = vec![0.0; 1 << 16];
        ir_neg[peak] = -1.0;

        let pos = PhaseAnalysis::analyze(&ir_pos, peak, rate);
        let neg = PhaseAnalysis::analyze(&ir_neg, peak, rate);
        assert!(!pos.inverted_polarity);
        assert!(neg.inverted_polarity);

        let freqs = grid();
        for (i, &f) in freqs.iter().enumerate() {
            if (60.0..=5_000.0).contains(&f) {
                let diff = wrap_pi(pos.signed_fdw_phase_rad(i) - neg.signed_fdw_phase_rad(i)).abs();
                assert!(
                    (diff - PI).abs() < 0.05,
                    "{f:.1} Hz: expected ~180° polarity difference, got {:.1}°",
                    diff.to_degrees()
                );
            }
        }
    }

    #[test]
    fn deconvolved_sweep_through_rolled_off_min_phase_speaker_has_no_false_cancellations() {
        let rate = f64::from(SAMPLE_RATE);
        let sweep = crate::dsp::sweep::Sweep::new(crate::dsp::sweep::SweepParams::default());
        let mut sig: Vec<f64> = vec![0.0; 12_000];
        sig.extend(sweep.samples_f32().iter().map(|&s| f64::from(s)));
        sig.resize(sig.len() + 24_000, 0.0);
        // Purely minimum-phase 4th-order woofer roll-off at 55 Hz + 4th-order tweeter roll-off at 13 kHz.
        let hp = Biquad::high_pass(rate, 55.0, std::f64::consts::FRAC_1_SQRT_2);
        let lp = Biquad::low_pass(rate, 13_000.0, std::f64::consts::FRAC_1_SQRT_2);
        for f in [hp, hp, lp, lp] {
            f.process(&mut sig);
        }
        let rec: Vec<f32> = sig.into_iter().map(|v| v as f32).collect();
        let ir = sweep.deconvolve(&rec);
        let peak = ir
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
            .map_or(0, |(i, _)| i);
        let pa = PhaseAnalysis::analyze(&ir, peak, rate);
        let freqs = grid();
        for (&f, &nmp) in freqs.iter().zip(&pa.non_min_phase) {
            assert!(
                !nmp,
                "false non_min_phase flag at {f:.1} Hz on purely minimum-phase speaker"
            );
        }
    }

    #[test]
    fn bandlimited_peak_offset_recovers_true_fractional_sinc_arrival() {
        let n = 256usize;
        let base = 100usize;
        for &true_offset in &[-0.43, -0.27, -0.11, 0.0, 0.14, 0.31, 0.46] {
            for &sign in &[1.0_f64, -1.0_f64] {
                // 0.917 * Nyquist (22 kHz at 48 kHz = the actual sweep passband) must be
                // reconstructed to sub-thousandth-sample (< 1e-3) precision.
                let bw = 22_000.0 / 24_000.0;
                let ir: Vec<f64> = (0..n)
                    .map(|i| {
                        let x = (i as f64 - (base as f64 + true_offset)) * bw;
                        let s = if x.abs() < 1e-12 {
                            1.0
                        } else {
                            (PI * x).sin() / (PI * x)
                        };
                        sign * s
                    })
                    .collect();
                let peak = ir
                    .iter()
                    .enumerate()
                    .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
                    .map_or(base, |(i, _)| i);
                let got = (peak as f64 + bandlimited_peak_offset(&ir, peak)) - base as f64;
                assert!(
                    (got - true_offset).abs() < 1e-3,
                    "sign={sign} expected {true_offset:.4}, got {got:.4}"
                );
            }
        }
    }
}
