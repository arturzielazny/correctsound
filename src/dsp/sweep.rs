//! Exponential sine sweeps, deconvolution and impulse-response windowing.

use std::f64::consts::{PI, TAU};

use realfft::RealFftPlanner;
use realfft::num_complex::Complex;

use super::{amplitude_to_db, next_pow2};

/// Parameters of an exponential (Farina) sweep.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SweepParams {
    pub rate: u32,
    pub start_hz: f64,
    pub end_hz: f64,
    pub len: usize,
    /// Peak level in dBFS.
    pub peak_dbfs: f64,
}

impl Default for SweepParams {
    fn default() -> Self {
        Self {
            rate: super::SAMPLE_RATE,
            start_hz: 10.0,
            end_hz: 22_000.0,
            len: 1 << 18,
            peak_dbfs: -12.0,
        }
    }
}

/// A generated exponential sweep.
#[derive(Debug, Clone)]
pub struct Sweep {
    params: SweepParams,
    samples: Vec<f64>,
}

impl Sweep {
    /// Generates the sweep with raised-cosine fades (50 ms in, 5 ms out).
    #[must_use]
    pub fn new(params: SweepParams) -> Self {
        let rate = f64::from(params.rate);
        let duration = params.len as f64 / rate;
        let l = duration / (params.end_hz / params.start_hz).ln();
        let amp = super::db_to_amplitude(params.peak_dbfs);
        let fade_in = (0.05 * rate) as usize;
        let fade_out = (0.005 * rate) as usize;
        let samples = (0..params.len)
            .map(|i| {
                let t = i as f64 / rate;
                let mut v = amp * (TAU * params.start_hz * l * ((t / l).exp() - 1.0)).sin();
                if i < fade_in {
                    v *= 0.5 - 0.5 * (PI * i as f64 / fade_in as f64).cos();
                }
                let from_end = params.len - 1 - i;
                if from_end < fade_out {
                    v *= 0.5 - 0.5 * (PI * from_end as f64 / fade_out as f64).cos();
                }
                v
            })
            .collect();
        Self { params, samples }
    }

    #[must_use]
    pub fn params(&self) -> &SweepParams {
        &self.params
    }

    /// The sweep as playback samples.
    #[must_use]
    pub fn samples_f32(&self) -> Vec<f32> {
        self.samples.iter().map(|&v| v as f32).collect()
    }

    /// Deconvolves a recording into an impulse response of length `next_pow2(rec + sweep)`.
    ///
    /// Frequencies outside the swept band are suppressed by Kirkeby regularisation.
    #[must_use]
    pub fn deconvolve(&self, recording: &[f32]) -> Vec<f64> {
        let n = next_pow2(recording.len() + self.samples.len());
        let mut planner = RealFftPlanner::<f64>::new();
        let fft = planner.plan_fft_forward(n);
        let ifft = planner.plan_fft_inverse(n);

        let mut x = vec![0.0; n];
        x[..self.samples.len()].copy_from_slice(&self.samples);
        let mut xs = fft.make_output_vec();
        fft.process(&mut x, &mut xs)
            .expect("buffer sizes match the plan");

        let mut y = vec![0.0; n];
        for (d, &s) in y.iter_mut().zip(recording) {
            *d = f64::from(s);
        }
        let mut ys = fft.make_output_vec();
        fft.process(&mut y, &mut ys)
            .expect("buffer sizes match the plan");

        let rate = f64::from(self.params.rate);
        let bin_hz = rate / n as f64;
        let max_pow = xs.iter().map(Complex::norm_sqr).fold(0.0, f64::max);
        let lo = self.params.start_hz * 1.2;
        let hi = (self.params.end_hz * 0.985).min(rate * 0.48);
        let last = xs.len() - 1;
        let hi_bin = ((hi / bin_hz).round() as usize).clamp(1, last.saturating_sub(1));
        let hi_pow = xs[hi_bin].norm_sqr().max(max_pow * 1e-6);
        let in_band_eps = hi_pow * 1e-5;
        for (k, (yk, xk)) in ys.iter_mut().zip(&xs).enumerate() {
            if k == 0 || k == last {
                *yk = Complex::new(0.0, 0.0);
                continue;
            }
            let f = k as f64 * bin_hz;
            // Smooth C¹ quadratic regularisation outside [lo..hi], scaled to each band edge's
            // own sweep power (an exponential sweep is ~33 dB quieter at 21 kHz than at 12 Hz).
            let eps = if f < lo {
                let out = ((lo / f).log2() * 3.0).clamp(0.0, 1.0);
                in_band_eps + max_pow * (out * out)
            } else if f > hi {
                let out = ((f / hi).log2() * 6.0).clamp(0.0, 1.0);
                in_band_eps + hi_pow * (out * out * 16.0)
            } else {
                in_band_eps
            };
            *yk = *yk * xk.conj() / (xk.norm_sqr() + eps);
        }
        let mut ir = ifft.make_output_vec();
        ifft.process(&mut ys, &mut ir)
            .expect("buffer sizes match the plan");
        let scale = 1.0 / n as f64;
        ir.iter_mut().for_each(|v| *v *= scale);
        ir
    }
}

/// Short high-frequency acoustic timing reference chirp played on the reference speaker (Left)
/// before a sweep, so independent Left and Right captures share an exact acoustic `t = 0`.
#[derive(Debug, Clone)]
pub struct TimingRef {
    rate: u32,
    start_hz: f64,
    end_hz: f64,
    samples: Vec<f64>,
    gap_samples: usize,
}

impl TimingRef {
    /// Default gentle `4–16 kHz`, `80 ms`, `−18 dBFS` timing chirp with a `350 ms` pre-sweep gap.
    #[must_use]
    pub fn new(rate: u32) -> Self {
        let rate_f = f64::from(rate);
        let start_hz = 4_000.0;
        let end_hz = 16_000.0_f64.min(rate_f * 0.42);
        let len = (0.08 * rate_f).round() as usize;
        let duration = len as f64 / rate_f;
        let l = duration / (end_hz / start_hz).ln();
        let amp = super::db_to_amplitude(-18.0);
        let fade = (0.005 * rate_f).round() as usize;
        let samples = (0..len)
            .map(|i| {
                let t = i as f64 / rate_f;
                let mut v = amp * (TAU * start_hz * l * ((t / l).exp() - 1.0)).sin();
                if i < fade {
                    v *= 0.5 - 0.5 * (PI * i as f64 / fade as f64).cos();
                }
                let from_end = len - 1 - i;
                if from_end < fade {
                    v *= 0.5 - 0.5 * (PI * from_end as f64 / fade as f64).cos();
                }
                v
            })
            .collect();
        Self {
            rate,
            start_hz,
            end_hz,
            samples,
            gap_samples: (0.35 * rate_f).round() as usize,
        }
    }

    /// Chirp playback samples.
    #[must_use]
    pub fn samples_f32(&self) -> Vec<f32> {
        self.samples.iter().map(|&v| v as f32).collect()
    }

    /// Quiet gap between the end of the chirp and the start of the main sweep, samples.
    #[must_use]
    pub fn gap_samples(&self) -> usize {
        self.gap_samples
    }

    /// Total offset from the start of the chirp to the start of the main sweep, samples.
    #[must_use]
    pub fn offset_samples(&self) -> usize {
        self.samples.len() + self.gap_samples
    }

    /// Detects the pre-sweep timing chirp in `recording` and returns the main sweep's arrival
    /// offset relative to the timing chirp, in fractional samples.
    ///
    /// Positive values mean the main sweep arrived **later** than the reference speaker's timing
    /// chirp (`t_sweep − t_chirp − offset > 0`). Returns `None` when no clear timing chirp is
    /// present (e.g. older recordings captured without one).
    #[must_use]
    pub fn detect(
        &self,
        recording: &[f32],
        sweep_peak: usize,
        sweep_subsample: f64,
    ) -> Option<f64> {
        let rate = f64::from(self.rate);
        let offset = self.offset_samples();
        let chirp_len = self.samples.len();
        let search_half = (0.04 * rate).round() as usize; // ±40 ms (±13.7 m)
        let expected = sweep_peak as isize - offset as isize;
        let max_valid = (sweep_peak as isize - (0.10 * rate).round() as isize).max(0) as usize;
        let search_lo = (expected - search_half as isize).max(0) as usize;
        let search_hi = ((expected + search_half as isize).max(0) as usize).min(max_valid);
        if search_hi <= search_lo || search_lo >= recording.len() {
            return None;
        }
        // Include full chirp length plus a short tail after search_hi so every candidate start
        // inside [search_lo..=search_hi] has its complete chirp in the slice.
        let win_start = search_lo;
        let win_end = (search_hi + chirp_len + 256).min(recording.len());
        if win_end - win_start < chirp_len {
            return None;
        }
        let slice = &recording[win_start..win_end];
        let ir = self.deconvolve_slice(slice);

        let local_hi = (search_hi - win_start).min(ir.len().saturating_sub(1));
        if local_hi == 0 {
            return None;
        }
        let mut best_idx = 0usize;
        let mut best_abs = 0.0f64;
        for (i, &v) in ir[..=local_hi].iter().enumerate() {
            if v.abs() > best_abs {
                best_abs = v.abs();
                best_idx = i;
            }
        }
        if best_abs < 1e-6 {
            return None;
        }

        // Measure local IR noise floor excluding [-1 ms .. +20 ms] around the peak (direct sound
        // + early reflections) so a real room reflection never masks a real chirp, while pure
        // noise/silence in chirp-free recordings never reaches the 18 dB peak-to-RMS gate.
        let excl_pre = (0.001 * rate).round() as usize;
        let excl_post = (0.020 * rate).round() as usize;
        let excl_lo = best_idx.saturating_sub(excl_pre);
        let excl_hi = (best_idx + excl_post).min(local_hi);
        let (mut noise_sum, mut noise_n) = (0.0f64, 0usize);
        for (i, &v) in ir[..=local_hi].iter().enumerate() {
            if i < excl_lo || i > excl_hi {
                noise_sum += v * v;
                noise_n += 1;
            }
        }
        if noise_n < 64 {
            return None;
        }
        let noise_pow = noise_sum / noise_n as f64;
        let snr_db = amplitude_to_db(best_abs) - 10.0 * noise_pow.max(1e-30).log10();
        if snr_db < 18.0 {
            return None;
        }

        let chirp_sub = if best_idx >= 24 && best_idx + 24 < ir.len() {
            super::phase::bandlimited_peak_offset(&ir, best_idx)
        } else if best_idx > 0 && best_idx + 1 < ir.len() {
            let (ym, y0, yp) = (ir[best_idx - 1], ir[best_idx], ir[best_idx + 1]);
            let denom = ym - 2.0 * y0 + yp;
            if denom.abs() > 1e-18 {
                (0.5 * (ym - yp) / denom).clamp(-0.5, 0.5)
            } else {
                0.0
            }
        } else {
            0.0
        };
        let t_chirp = (win_start + best_idx) as f64 + chirp_sub;
        let t_sweep = sweep_peak as f64 + sweep_subsample;
        Some((t_sweep - t_chirp) - offset as f64)
    }

    fn deconvolve_slice(&self, slice: &[f32]) -> Vec<f64> {
        let n = next_pow2(slice.len() + self.samples.len());
        let mut planner = RealFftPlanner::<f64>::new();
        let fft = planner.plan_fft_forward(n);
        let ifft = planner.plan_fft_inverse(n);

        let mut x = vec![0.0; n];
        x[..self.samples.len()].copy_from_slice(&self.samples);
        let mut xs = fft.make_output_vec();
        fft.process(&mut x, &mut xs)
            .expect("buffer sizes match the plan");

        let mut y = vec![0.0; n];
        for (d, &s) in y.iter_mut().zip(slice) {
            *d = f64::from(s);
        }
        let mut ys = fft.make_output_vec();
        fft.process(&mut y, &mut ys)
            .expect("buffer sizes match the plan");

        let rate = f64::from(self.rate);
        let bin_hz = rate / n as f64;
        let max_pow = xs.iter().map(Complex::norm_sqr).fold(0.0, f64::max);
        let lo = self.start_hz * 1.1;
        let hi = self.end_hz.min(rate / 2.0) / 1.05;
        let last = xs.len() - 1;
        for (k, (yk, xk)) in ys.iter_mut().zip(&xs).enumerate() {
            if k == 0 || k == last {
                *yk = Complex::new(0.0, 0.0);
                continue;
            }
            let f = k as f64 * bin_hz;
            let out = (((lo / f).log2().max((f / hi).log2())) * 4.0).clamp(0.0, 1.0);
            let eps = max_pow * (1e-5 + out * 1.0);
            *yk = *yk * xk.conj() / (xk.norm_sqr() + eps);
        }
        let mut ir = ifft.make_output_vec();
        ifft.process(&mut ys, &mut ir)
            .expect("buffer sizes match the plan");
        let scale = 1.0 / n as f64;
        ir.iter_mut().for_each(|v| *v *= scale);
        ir
    }
}

/// Measured inter-speaker arrival delay `t_right − t_left` in samples (positive = Right arrives
/// later than Left), when both captures contain the acoustic timing reference chirp.
#[must_use]
pub fn lr_delay_samples(left: &SweepAnalysis, right: &SweepAnalysis) -> Option<f64> {
    Some(right.timing_rel_samples? - left.timing_rel_samples?)
}

/// Median inter-speaker arrival delay `t_right − t_left` across paired positions, in samples.
#[must_use]
pub fn median_lr_delay_samples(left: &[SweepAnalysis], right: &[SweepAnalysis]) -> Option<f64> {
    let mut vals: Vec<f64> = left
        .iter()
        .zip(right)
        .filter_map(|(l, r)| lr_delay_samples(l, r))
        .collect();
    if vals.is_empty() {
        return None;
    }
    vals.sort_by(f64::total_cmp);
    Some(vals[vals.len() / 2])
}

/// Window applied around the impulse-response peak before taking its spectrum.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IrWindow {
    /// Rising half-Hann before the peak; long enough to keep the pre-ringing of the
    /// regularised low band edge (≈10 Hz), as REW does with its 125 ms default.
    pub pre_ms: f64,
    pub flat_ms: f64,
    pub total_ms: f64,
}

impl Default for IrWindow {
    fn default() -> Self {
        Self {
            pre_ms: 125.0,
            flat_ms: 250.0,
            total_ms: 500.0,
        }
    }
}

/// FFT length used for the windowed impulse response (0.73 Hz bins at 48 kHz).
pub const SPECTRUM_FFT_LEN: usize = 1 << 16;

/// Where the noise in the bass octaves is measured in the impulse response, ms after the
/// direct sound: late enough that the room has stopped ringing, so the margin is the
/// background noise's and not the room's own decay.
const NOISE_AFTER_MS: f64 = 2000.0;
/// Octaves centred below this use that late noise window, Hz. For the default sweep its
/// stretch of recording ends 2 s before the recording does (250 Hz octave: at 5.6 s of
/// 7.5 s).
const LATE_NOISE_BELOW_HZ: f64 = 300.0;

/// Result of analysing one sweep recording.
#[derive(Debug, Clone)]
pub struct SweepAnalysis {
    /// Power spectrum `|H(f)|²` of the windowed IR, one value per FFT bin.
    pub power: Vec<f64>,
    /// Power spectrum `|H(f)|²` using a longer 1.05 s post-peak window so slowly decaying bass
    /// modes are captured at their true height and Q.
    pub long_power: Vec<f64>,
    pub bin_hz: f64,
    /// Sample index in the recording where the sweep arrives.
    pub delay_samples: usize,
    pub capture_peak_dbfs: f64,
    /// IR peak to IR noise ratio, dB.
    pub ir_snr_db: f64,
    /// Signal-to-noise ratio of the response per octave band: `(centre Hz, dB)`.
    pub octave_snr_db: Vec<(f64, f64)>,
    /// The strongest reflection shortly after the direct sound (informational).
    pub reflection: Option<super::room::Reflection>,
    /// Reverberation time per octave band, `(centre Hz, s)` (informational).
    pub decay: Vec<(f64, f64)>,
    /// How the bass fades after the direct sound (informational).
    pub waterfall: super::decay::Waterfall,
    /// The room's lowest resonances and how long each rings (informational).
    pub modes: Vec<super::modes::Mode>,
    /// The bass at high resolution, complex, for comparing speakers and fitting a model of
    /// the room (none for a recording too short).
    pub bass: Option<super::modes::BassSpectrum>,
    /// Frequency-dependent windowed magnitude, phase and excess-group-delay diagnostics.
    pub phase: super::phase::PhaseAnalysis,
    /// Arrival time of this sweep relative to the pre-sweep Left-channel acoustic timing
    /// reference chirp, in samples (positive = arrived later than the Left reference).
    /// `None` for recordings captured without a timing chirp.
    pub timing_rel_samples: Option<f64>,
}

/// Octave bands whose signal-to-noise ratio gates a measurement.
pub const SNR_BANDS_HZ: [f64; 8] = [63.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0];
/// Lowest acceptable per-octave SNR, dB (noise then moves the response by under ±1 dB).
pub const MIN_OCTAVE_SNR_DB: f64 = 20.0;

/// Problems that make a sweep unusable.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum SweepIssue {
    #[error(
        "the mic signal clipped (peak {peak_dbfs:.1} dBFS); turn the amplifier down a little and measure again"
    )]
    Clipped { peak_dbfs: f64 },
    #[error(
        "around {freq_hz:.0} Hz the sweep was only {margin_db:.0} dB above the background noise; turn the amplifier up, or make the room quieter"
    )]
    TooQuiet { margin_db: f64, freq_hz: f64 },
    #[error(
        "no sweep was detected in the recording; check the selected output, amplifier power and mute, and that the mic points at the speakers"
    )]
    NoSignal,
}

impl SweepAnalysis {
    /// Analyses a recording of `sweep`.
    ///
    /// # Errors
    ///
    /// Returns a [`SweepIssue`] when the recording clipped, was too quiet, or held no sweep.
    pub fn analyze(sweep: &Sweep, recording: &[f32], window: IrWindow) -> Result<Self, SweepIssue> {
        let capture_peak_dbfs = super::level::peak_dbfs(recording);
        if capture_peak_dbfs > -1.0 {
            return Err(SweepIssue::Clipped {
                peak_dbfs: capture_peak_dbfs,
            });
        }
        let rate = f64::from(sweep.params.rate);
        let ir = sweep.deconvolve(recording);
        let n = ir.len();
        let peak = ir
            .iter()
            .enumerate()
            .fold(
                (0, 0.0),
                |(bi, bv), (i, &v)| if v.abs() > bv { (i, v.abs()) } else { (bi, bv) },
            )
            .0;

        let ms = |m: f64| (m * rate / 1000.0) as usize;
        // IR noise: RMS of a stretch well after the window, before any wrap-around.
        let noise_start = peak + ms(window.total_ms + 100.0);
        let noise_len = ms(400.0);
        let ir_noise = (0..noise_len)
            .map(|i| ir[(noise_start + i) % n].powi(2))
            .sum::<f64>()
            / noise_len as f64;
        let ir_snr_db = amplitude_to_db(ir[peak]) - 10.0 * ir_noise.max(1e-30).log10();
        if ir_snr_db < 25.0 || ir[peak].abs() < 1e-7 {
            return Err(SweepIssue::NoSignal);
        }

        let power = windowed_power(&ir, peak, window, rate);
        // The same window placed on a stretch of IR that holds only noise: this is exactly
        // the noise that ends up in `power`. Just after the window for the treble, where
        // the room is quiet again within a few hundred ms; for the bass, NOISE_AFTER_MS
        // after the direct sound, when even a boomy room has stopped ringing (in real rooms
        // a 50 Hz mode is still 40 dB up at 0.6 s). Both are well before the distortion
        // products, which wrap around to the last 1.5 s of the IR. The late window cannot
        // serve the treble: the IR at a given time is made from the recording later on by
        // the time the sweep took to reach that frequency, and for the treble that is past
        // the end of the recording, where there is no noise to measure.
        let early = peak + ms(window.pre_ms + window.total_ms + 100.0);
        let late = peak + ms(NOISE_AFTER_MS);
        let noise_early = windowed_power(&ir, early % n, window, rate);
        let noise_late = windowed_power(&ir, late % n, window, rate);
        let bin_hz = rate / SPECTRUM_FFT_LEN as f64;
        let octave_snr_db: Vec<(f64, f64)> = SNR_BANDS_HZ
            .iter()
            .map(|&c| {
                let noise = if c < LATE_NOISE_BELOW_HZ {
                    &noise_late
                } else {
                    &noise_early
                };
                (c, band_snr_db(&power, noise, bin_hz, c))
            })
            .collect();
        if let Some(&(freq_hz, margin_db)) = octave_snr_db
            .iter()
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .filter(|(_, snr)| *snr < MIN_OCTAVE_SNR_DB)
        {
            return Err(SweepIssue::TooQuiet { margin_db, freq_hz });
        }

        let delay = if peak < recording.len() { peak } else { 0 };
        let long_window = IrWindow {
            pre_ms: window.pre_ms,
            flat_ms: 800.0,
            total_ms: 1050.0,
        };
        let long_power = windowed_power(&ir, peak, long_window, rate);
        let phase = super::phase::PhaseAnalysis::analyze(&ir, peak, rate);
        let timing_rel_samples =
            TimingRef::new(sweep.params.rate).detect(recording, peak, phase.peak_subsample);
        let (modes, bass) = super::modes::analyse(&ir, peak, rate);
        Ok(Self {
            power,
            long_power,
            bin_hz,
            delay_samples: delay,
            capture_peak_dbfs,
            ir_snr_db,
            octave_snr_db,
            reflection: super::room::early_reflection(&ir, peak, rate),
            decay: super::room::decay_times(&ir, peak, rate),
            waterfall: super::decay::Waterfall::new(&ir, peak, rate),
            modes,
            bass,
            phase,
            timing_rel_samples,
        })
    }
}

/// A quick look at one recording, for the live placement loop.
#[derive(Debug, Clone)]
pub struct QuickAnalysis {
    /// Windowed power spectrum per FFT bin ([`SPECTRUM_FFT_LEN`] long).
    pub power: Vec<f64>,
    /// Width of one bin, Hz.
    pub bin_hz: f64,
    /// How the bass decays after the sweep.
    pub waterfall: super::decay::Waterfall,
}

/// Analyses one recording for the live placement loop: the windowed power spectrum and the
/// bass waterfall. Only clipping and a missing sweep are rejected; the per-octave checks of
/// a full measurement are skipped.
///
/// # Errors
///
/// Returns [`SweepIssue::Clipped`] or [`SweepIssue::NoSignal`].
pub fn quick_analysis(sweep: &Sweep, recording: &[f32]) -> Result<QuickAnalysis, SweepIssue> {
    check_clipping(recording)?;
    quick_ir_analysis(&sweep.deconvolve(recording), f64::from(sweep.params.rate))
}

/// Rejects a recording that clipped.
///
/// # Errors
///
/// Returns [`SweepIssue::Clipped`].
pub fn check_clipping(recording: &[f32]) -> Result<(), SweepIssue> {
    let capture_peak_dbfs = super::level::peak_dbfs(recording);
    if capture_peak_dbfs > -1.0 {
        return Err(SweepIssue::Clipped {
            peak_dbfs: capture_peak_dbfs,
        });
    }
    Ok(())
}

/// [`quick_analysis`] of an impulse response that is already known, such as the circular
/// one of a looped sweep ([`crate::dsp::periodic::Periodic::impulse_response`]). It must be
/// at least a second long; its direct sound is its largest sample.
///
/// # Errors
///
/// Returns [`SweepIssue::NoSignal`] when the direct sound does not stand out.
pub fn quick_ir_analysis(ir: &[f64], rate: f64) -> Result<QuickAnalysis, SweepIssue> {
    if ir.is_empty() || !rate.is_finite() || rate <= 0.0 {
        return Err(SweepIssue::NoSignal);
    }
    let peak = ir
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
        .map_or(0, |(i, _)| i);
    let window = IrWindow::default();
    let ms = |m: f64| (m * rate / 1000.0) as usize;
    let noise_start = peak + ms(window.total_ms + 100.0);
    let noise_len = ms(200.0);
    if noise_len == 0 {
        return Err(SweepIssue::NoSignal);
    }
    let n = ir.len();
    let noise = (0..noise_len)
        .map(|i| ir[(noise_start + i) % n].powi(2))
        .sum::<f64>()
        / noise_len as f64;
    if amplitude_to_db(ir[peak]) - 10.0 * noise.max(1e-30).log10() < 25.0 {
        return Err(SweepIssue::NoSignal);
    }
    Ok(QuickAnalysis {
        power: windowed_power(ir, peak, window, rate),
        bin_hz: rate / SPECTRUM_FFT_LEN as f64,
        waterfall: super::decay::Waterfall::new(ir, peak, rate),
    })
}

/// Ratio of signal to noise power in the octave band centred on `centre`, dB.
fn band_snr_db(signal: &[f64], noise: &[f64], bin_hz: f64, centre: f64) -> f64 {
    let lo = (centre / std::f64::consts::SQRT_2 / bin_hz).ceil() as usize;
    let hi = ((centre * std::f64::consts::SQRT_2 / bin_hz).floor() as usize).min(signal.len() - 1);
    let sum = |v: &[f64]| v[lo..=hi].iter().sum::<f64>();
    10.0 * (sum(signal) / sum(noise).max(1e-30)).log10()
}

/// Windows the circular IR around `peak` and returns its power spectrum.
fn windowed_power(ir: &[f64], peak: usize, window: IrWindow, rate: f64) -> Vec<f64> {
    if ir.is_empty() || !rate.is_finite() || rate <= 0.0 {
        return vec![0.0; SPECTRUM_FFT_LEN / 2 + 1];
    }
    let n = ir.len();
    let ms = |m: f64| ((m * rate / 1000.0) as usize).max(1);
    let pre = ms(window.pre_ms).min(SPECTRUM_FFT_LEN - 1);
    let total = ms(window.total_ms).min(SPECTRUM_FFT_LEN - pre);
    let flat = ms(window.flat_ms).min(total);
    let mut buf = vec![0.0; SPECTRUM_FFT_LEN];
    let n_isize = n as isize;
    for (i, slot) in buf.iter_mut().enumerate().take(pre) {
        let w = 0.5 - 0.5 * (PI * i as f64 / pre as f64).cos();
        let idx = (peak as isize - pre as isize + i as isize).rem_euclid(n_isize) as usize;
        *slot = ir[idx] * w;
    }
    for i in 0..total {
        let w = if i < flat {
            1.0
        } else {
            0.5 + 0.5 * (PI * (i - flat) as f64 / (total - flat) as f64).cos()
        };
        buf[pre + i] = ir[(peak + i) % n] * w;
    }
    let mut planner = RealFftPlanner::<f64>::new();
    let fft = planner.plan_fft_forward(SPECTRUM_FFT_LEN);
    let mut out = fft.make_output_vec();
    fft.process(&mut buf, &mut out)
        .expect("buffer sizes match the plan");
    out.iter().map(Complex::norm_sqr).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_system_is_flat() {
        let sweep = Sweep::new(SweepParams::default());
        let delay = 30_000;
        let mut rec = vec![0f32; delay];
        rec.extend(sweep.samples_f32());
        rec.extend(vec![0f32; 72_000]);
        // A tiny noise floor so the SNR checks have something finite to compare against.
        let mut rng = crate::dsp::Rng::new(1);
        for v in &mut rec {
            *v += (rng.next_gaussian() * 1e-6) as f32;
        }
        let a = SweepAnalysis::analyze(&sweep, &rec, IrWindow::default()).expect("clean sweep");
        assert_eq!(a.delay_samples, delay);
        for (k, &p) in a.power.iter().enumerate() {
            let f = k as f64 * a.bin_hz;
            if (20.0..=20_000.0).contains(&f) {
                let db = crate::dsp::power_to_db(p);
                assert!(db.abs() < 0.05, "{f:.1} Hz: {db:.3} dB");
            }
        }
    }

    #[test]
    fn silence_is_rejected() {
        let sweep = Sweep::new(SweepParams::default());
        let mut rng = crate::dsp::Rng::new(2);
        let rec: Vec<f32> = (0..400_000)
            .map(|_| (rng.next_gaussian() * 1e-3) as f32)
            .collect();
        assert!(SweepAnalysis::analyze(&sweep, &rec, IrWindow::default()).is_err());
    }

    #[test]
    fn clipping_is_rejected() {
        let sweep = Sweep::new(SweepParams::default());
        let rec: Vec<f32> = sweep
            .samples_f32()
            .iter()
            .map(|v| (v * 8.0).clamp(-1.0, 1.0))
            .collect();
        assert!(matches!(
            SweepAnalysis::analyze(&sweep, &rec, IrWindow::default()),
            Err(SweepIssue::Clipped { .. })
        ));
    }

    /// Recording of `sweep` through a unity system with Gaussian noise of `noise_rms` added.
    fn noisy_recording(sweep: &Sweep, noise_rms: f64, rumble: f64) -> Vec<f32> {
        let mut rec = vec![0f32; 24_000];
        rec.extend(sweep.samples_f32());
        rec.extend(vec![0f32; 72_000]);
        let mut rng = crate::dsp::Rng::new(7);
        for (i, v) in rec.iter_mut().enumerate() {
            let t = i as f64 / 48_000.0;
            *v += (rng.next_gaussian() * noise_rms + rumble * (TAU * 4.0 * t).sin()) as f32;
        }
        rec
    }

    #[test]
    fn infrasonic_rumble_is_not_noise() {
        // Rumble louder than the sweep itself, but below the measured band.
        let sweep = Sweep::new(SweepParams::default());
        let rec = noisy_recording(&sweep, 1e-5, 0.3);
        let a = SweepAnalysis::analyze(&sweep, &rec, IrWindow::default()).expect("usable");
        assert!(
            a.octave_snr_db.iter().all(|(_, snr)| *snr > 40.0),
            "{:?}",
            a.octave_snr_db
        );
    }

    #[test]
    fn broadband_noise_is_too_quiet() {
        let sweep = Sweep::new(SweepParams::default());
        let rec = noisy_recording(&sweep, 0.05, 0.0);
        assert!(matches!(
            SweepAnalysis::analyze(&sweep, &rec, IrWindow::default()),
            Err(SweepIssue::TooQuiet { .. })
        ));
    }

    #[test]
    fn quick_ir_analysis_and_windowed_power_guard_degenerate_inputs() {
        assert_eq!(
            quick_ir_analysis(&[], 48_000.0).err(),
            Some(SweepIssue::NoSignal)
        );
        assert_eq!(
            quick_ir_analysis(&[1.0], 0.0).err(),
            Some(SweepIssue::NoSignal)
        );
        let p = windowed_power(
            &[1.0, 0.0],
            0,
            IrWindow {
                pre_ms: 125.0,
                flat_ms: 600.0,
                total_ms: 500.0,
            },
            48_000.0,
        );
        assert_eq!(p.len(), SPECTRUM_FFT_LEN / 2 + 1);
        assert!(p.iter().all(|v| v.is_finite()));
    }

    #[test]
    fn timing_ref_recovers_exact_delay_and_does_not_leak_into_sweep_response() {
        let sweep = Sweep::new(SweepParams::default());
        let timing = TimingRef::new(sweep.params.rate);
        let chirp = timing.samples_f32();
        let main = sweep.samples_f32();
        let pre = 24_000usize;
        let offset = timing.offset_samples();

        // Recording without timing chirp -> timing_rel_samples must be None.
        let mut bare = vec![0f32; pre + offset];
        bare.extend_from_slice(&main);
        bare.extend(vec![0f32; 72_000]);
        let mut rng = crate::dsp::Rng::new(11);
        for v in &mut bare {
            *v += (rng.next_gaussian() * 1e-5) as f32;
        }
        let a_bare = SweepAnalysis::analyze(&sweep, &bare, IrWindow::default()).expect("bare");
        assert!(
            a_bare.timing_rel_samples.is_none(),
            "chirp-free recording should return None, got {:?}",
            a_bare.timing_rel_samples
        );

        // Recording with timing chirp at known offsets: 0, +30, -18 samples.
        for &delta in &[0isize, 30, -18] {
            let mut rec = vec![0f32; pre + offset + main.len() + 72_000 + 64];
            let chirp_pos = pre;
            let sweep_pos = (pre as isize + offset as isize + delta) as usize;
            for (i, &v) in chirp.iter().enumerate() {
                rec[chirp_pos + i] += v;
            }
            for (i, &v) in main.iter().enumerate() {
                rec[sweep_pos + i] += v;
            }
            let mut rng = crate::dsp::Rng::new(17);
            for v in &mut rec {
                *v += (rng.next_gaussian() * 1e-5) as f32;
            }
            let a = SweepAnalysis::analyze(&sweep, &rec, IrWindow::default()).expect("with chirp");
            let got = a
                .timing_rel_samples
                .expect("timing chirp should be detected");
            assert!(
                (got - delta as f64).abs() < 0.15,
                "delta={delta}: got {got:.3} samples"
            );
            // Zero leakage into sweep magnitude & SNR.
            assert!(
                a.octave_snr_db.iter().all(|(_, snr)| *snr > 40.0),
                "timing chirp leaked into octave SNR: {:?}",
                a.octave_snr_db
            );
            for (k, (&p_chirp, &p_bare)) in a.power.iter().zip(&a_bare.power).enumerate() {
                let f = k as f64 * a.bin_hz;
                if (20.0..=20_000.0).contains(&f) {
                    let diff_db =
                        (crate::dsp::power_to_db(p_chirp) - crate::dsp::power_to_db(p_bare)).abs();
                    assert!(
                        diff_db < 0.02,
                        "delta={delta} @ {f:.1} Hz: chirp changed magnitude by {diff_db:.4} dB"
                    );
                }
            }
        }
    }
}
