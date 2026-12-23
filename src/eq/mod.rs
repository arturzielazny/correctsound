//! Correction design: target curve, parametric EQ fitting and export.

pub mod compare;
pub mod export;
pub mod fir;
pub mod fit;
pub mod ideal;
pub mod method;
pub mod target;
pub mod two_regime;

pub use method::{CorrectionMethod, DesignContext, design_with_context};

use realfft::RealFftPlanner;
use serde::{Deserialize, Serialize};

use crate::dsp::biquad::Biquad;
use crate::dsp::spectrum::interpolate_log;
use crate::dsp::{SAMPLE_RATE, db_to_amplitude, next_pow2, power_to_db};

/// Filter topology of one parametric biquad band.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum FilterKind {
    /// Peaking (bell) filter.
    #[default]
    Peaking,
    /// Low-shelf filter parameterized by Q.
    LowShelf,
    /// High-shelf filter parameterized by Q.
    HighShelf,
    /// Second-order all-pass filter (flat magnitude, phase rotation only).
    AllPass,
}

impl FilterKind {
    /// Equalizer APO filter token.
    #[must_use]
    pub const fn apo_code(self) -> &'static str {
        match self {
            Self::Peaking => "PK",
            Self::LowShelf => "LSC",
            Self::HighShelf => "HSC",
            Self::AllPass => "AP",
        }
    }

    /// EasyEffects LSP equalizer band type string.
    #[must_use]
    pub const fn easyeffects_type(self) -> &'static str {
        match self {
            Self::Peaking => "Bell",
            Self::LowShelf => "Lo-shelf",
            Self::HighShelf => "Hi-shelf",
            Self::AllPass => "Allpass",
        }
    }

    /// Short tag for UI/report display (empty for the default peaking bell).
    #[must_use]
    pub const fn short_tag(self) -> &'static str {
        match self {
            Self::Peaking => "",
            Self::LowShelf => "LS",
            Self::HighShelf => "HS",
            Self::AllPass => "AP",
        }
    }
}

/// One parametric biquad filter band.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Filter {
    #[serde(default)]
    pub kind: FilterKind,
    pub freq: f64,
    pub gain: f64,
    pub q: f64,
}

impl Filter {
    /// Convenience constructor for a peaking (bell) filter.
    #[must_use]
    pub const fn peaking(freq: f64, gain: f64, q: f64) -> Self {
        Self {
            kind: FilterKind::Peaking,
            freq,
            gain,
            q,
        }
    }

    /// Convenience constructor for a low-shelf filter.
    #[must_use]
    pub const fn low_shelf(freq: f64, gain: f64, q: f64) -> Self {
        Self {
            kind: FilterKind::LowShelf,
            freq,
            gain,
            q,
        }
    }

    /// Convenience constructor for a high-shelf filter.
    #[must_use]
    pub const fn high_shelf(freq: f64, gain: f64, q: f64) -> Self {
        Self {
            kind: FilterKind::HighShelf,
            freq,
            gain,
            q,
        }
    }

    /// Convenience constructor for a second-order all-pass filter.
    #[must_use]
    pub const fn all_pass(freq: f64, q: f64) -> Self {
        Self {
            kind: FilterKind::AllPass,
            freq,
            gain: 0.0,
            q,
        }
    }

    /// Digital biquad matching EasyEffects' `APO (DR)` band mode at [`SAMPLE_RATE`].
    #[must_use]
    pub fn biquad(&self) -> Biquad {
        let rate = f64::from(SAMPLE_RATE);
        match self.kind {
            FilterKind::Peaking => Biquad::peaking(rate, self.freq, self.gain, self.q),
            FilterKind::LowShelf => Biquad::low_shelf(rate, self.freq, self.gain, self.q),
            FilterKind::HighShelf => Biquad::high_shelf_q(rate, self.freq, self.gain, self.q),
            FilterKind::AllPass => Biquad::all_pass(rate, self.freq, self.q),
        }
    }

    /// Magnitude in dB at `freq`, as EasyEffects' `APO (DR)` mode renders it.
    #[must_use]
    pub fn db_at(&self, freq: f64) -> f64 {
        self.biquad().magnitude_db(f64::from(SAMPLE_RATE), freq)
    }

    /// Rounds to the precision the output formats carry.
    #[must_use]
    pub fn rounded(&self) -> Self {
        Self {
            kind: self.kind,
            freq: (self.freq * 10.0).round() / 10.0,
            gain: if self.kind == FilterKind::AllPass {
                0.0
            } else {
                (self.gain * 10.0).round() / 10.0
            },
            q: (self.q * 100.0).round() / 100.0,
        }
    }
}

/// Sum of the filters' responses in dB at each frequency.
#[must_use]
pub fn response_db(filters: &[Filter], freqs: &[f64]) -> Vec<f64> {
    let rate = f64::from(SAMPLE_RATE);
    let mut out = vec![0.0; freqs.len()];
    for f in filters {
        let bq = f.biquad();
        for (o, &x) in out.iter_mut().zip(freqs) {
            *o += bq.magnitude_db(rate, x);
        }
    }
    out
}

/// Stereo finite-impulse-response correction kernel (un-preamped, un-trimmed).
///
/// [`EqSet::preamp_db`] and [`EqSet::trim_db`] are applied on export and simulation via
/// [`EqSet::exported_fir_samples`], so adjusting preamp or loudness-matching presets works
/// identically for IIR and FIR corrections.
#[derive(Clone, Serialize, Deserialize)]
pub struct FirKernel {
    pub sample_rate: u32,
    /// `[left, right]` impulse samples at [`Self::sample_rate`], equal length.
    pub channels: [Vec<f32>; 2],
    /// Main-impulse offset in samples (0 for minimum-phase; > 0 for mixed-phase).
    pub pre_delay_samples: usize,
    /// Cached magnitude response on [`crate::dsp::spectrum::grid`] so UI redraws avoid running
    /// two 32k-point FFTs per frame.
    #[serde(skip)]
    grid_mag_db: Option<[Vec<f64>; 2]>,
}

impl PartialEq for FirKernel {
    fn eq(&self, other: &Self) -> bool {
        self.sample_rate == other.sample_rate
            && self.channels == other.channels
            && self.pre_delay_samples == other.pre_delay_samples
    }
}

impl std::fmt::Debug for FirKernel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FirKernel")
            .field("sample_rate", &self.sample_rate)
            .field("taps", &self.taps())
            .field("pre_delay_samples", &self.pre_delay_samples)
            .finish()
    }
}

impl FirKernel {
    /// Builds a [`FirKernel`] and precomputes its magnitude response on the standard log grid.
    #[must_use]
    pub fn new(sample_rate: u32, channels: [Vec<f32>; 2], pre_delay_samples: usize) -> Self {
        let mut fir = Self {
            sample_rate,
            channels,
            pre_delay_samples,
            grid_mag_db: None,
        };
        let freqs = crate::dsp::spectrum::grid();
        let cached = [
            fir.compute_magnitude_db(0, &freqs),
            fir.compute_magnitude_db(1, &freqs),
        ];
        fir.grid_mag_db = Some(cached);
        fir
    }

    /// Length of each channel's impulse response in samples.
    #[must_use]
    pub fn taps(&self) -> usize {
        self.channels[0].len()
    }

    /// Processing latency introduced by [`Self::pre_delay_samples`], in milliseconds.
    #[must_use]
    pub fn latency_ms(&self) -> f64 {
        if self.sample_rate == 0 {
            0.0
        } else {
            self.pre_delay_samples as f64 * 1000.0 / f64::from(self.sample_rate)
        }
    }

    /// Magnitude response of `channel` in dB evaluated at `freqs` (without preamp or trim).
    #[must_use]
    pub fn magnitude_db(&self, channel: usize, freqs: &[f64]) -> Vec<f64> {
        if let Some(cached) = &self.grid_mag_db
            && cached[channel].len() == freqs.len()
            && freqs == crate::dsp::spectrum::grid().as_slice()
        {
            return cached[channel].clone();
        }
        self.compute_magnitude_db(channel, freqs)
    }

    fn compute_magnitude_db(&self, channel: usize, freqs: &[f64]) -> Vec<f64> {
        let ir = &self.channels[channel];
        if ir.is_empty() || self.sample_rate == 0 {
            return vec![0.0; freqs.len()];
        }
        // Zero-pad 4× (to at least 65,536 points, 0.73 Hz bins at 48 kHz) so narrow Q ≤ 20 bass
        // notches sitting between 2.93 Hz taps are evaluated on the true continuous DTFT.
        let n = next_pow2((ir.len() * 4).max(1 << 16));
        let mut planner = RealFftPlanner::<f64>::new();
        let fft = planner.plan_fft_forward(n);
        let mut buf = vec![0.0; n];
        for (d, &s) in buf.iter_mut().zip(ir) {
            *d = f64::from(s);
        }
        let mut spec = fft.make_output_vec();
        fft.process(&mut buf, &mut spec)
            .expect("buffer sizes match the plan");
        let bin_hz = f64::from(self.sample_rate) / n as f64;
        let xs: Vec<f64> = (1..spec.len()).map(|k| k as f64 * bin_hz).collect();
        let ys: Vec<f64> = spec[1..]
            .iter()
            .map(|c| power_to_db(c.norm_sqr()))
            .collect();
        freqs
            .iter()
            .map(|&f| interpolate_log(&xs, &ys, f))
            .collect()
    }
}

/// A complete stereo correction: either parametric biquad bands or a stereo FIR kernel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EqSet {
    /// Shared negative gain that keeps the EQ from clipping, dB.
    pub preamp_db: f64,
    /// Per-channel level trim (≤ 0 dB) that evens out left/right loudness.
    pub trim_db: [f64; 2],
    /// Parametric filters per channel, sorted by frequency (empty when [`Self::fir`] is set).
    pub channels: [Vec<Filter>; 2],
    /// Optional stereo FIR kernel; when `Some`, convolution replaces parametric bands.
    #[serde(default)]
    pub fir: Option<FirKernel>,
}

impl EqSet {
    /// True when this correction is realized as a FIR convolution kernel.
    #[must_use]
    pub fn is_fir(&self) -> bool {
        self.fir.is_some()
    }

    /// Processing latency in milliseconds (0 for parametric IIR and minimum-phase FIR).
    #[must_use]
    pub fn latency_ms(&self) -> f64 {
        self.fir.as_ref().map_or(0.0, FirKernel::latency_ms)
    }

    /// EQ shape of `channel` in dB at `freqs` (excluding [`Self::preamp_db`] and [`Self::trim_db`]).
    #[must_use]
    pub fn shape_db(&self, channel: usize, freqs: &[f64]) -> Vec<f64> {
        match &self.fir {
            Some(fir) => fir.magnitude_db(channel, freqs),
            None => response_db(&self.channels[channel], freqs),
        }
    }

    /// Total digital transfer magnitude of `channel` in dB (including preamp and channel trim).
    #[must_use]
    pub fn total_response_db(&self, channel: usize, freqs: &[f64]) -> Vec<f64> {
        let offset = self.preamp_db + self.trim_db[channel];
        self.shape_db(channel, freqs)
            .into_iter()
            .map(|d| d + offset)
            .collect()
    }

    /// Stereo FIR samples with [`Self::preamp_db`] and [`Self::trim_db`] baked in, ready for a
    /// convolver running at 0 dB input/output gain with autogain disabled.
    #[must_use]
    pub fn exported_fir_samples(&self) -> Option<[Vec<f32>; 2]> {
        let fir = self.fir.as_ref()?;
        let scale = |c: usize| db_to_amplitude(self.preamp_db + self.trim_db[c]) as f32;
        let sl = scale(0);
        let sr = scale(1);
        Some([
            fir.channels[0].iter().map(|&v| v * sl).collect(),
            fir.channels[1].iter().map(|&v| v * sr).collect(),
        ])
    }
}
