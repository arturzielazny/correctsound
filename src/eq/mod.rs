//! Correction design: target curve, parametric EQ fitting and export.

pub mod export;
pub mod fit;
pub mod method;
pub mod target;

pub use method::{CorrectionMethod, DesignContext, design_with_context};

use serde::{Deserialize, Serialize};

use crate::dsp::SAMPLE_RATE;
use crate::dsp::biquad::Biquad;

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

/// A complete stereo correction.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EqSet {
    /// Shared negative gain that keeps the EQ from clipping, dB.
    pub preamp_db: f64,
    /// Per-channel level trim (≤ 0 dB) that evens out left/right loudness.
    pub trim_db: [f64; 2],
    /// Filters per channel, sorted by frequency.
    pub channels: [Vec<Filter>; 2],
}
