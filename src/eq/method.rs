//! Pluggable room-correction methods and the shared measurement context they consume.
//!
//! Every correction method takes the same [`DesignContext`] — calibrated responses, per-position
//! sweep analyses and user [`DesignOptions`] — and returns a [`Design`]. Keeping the dispatch
//! here lets new algorithms be added, compared side by side and verified with the mic without
//! changing the wizard, UI or platform layers.

use std::fmt;
use std::str::FromStr;

use anyhow::bail;
use serde::{Deserialize, Serialize};

use super::fit::{Design, TIGHT_LIMITS, design_with_limits, design_with_positions};
use super::target::DesignOptions;
use crate::analysis::Responses;
use crate::dsp::sweep::SweepAnalysis;

/// Algorithm used to turn room measurements into an EQ correction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum CorrectionMethod {
    /// Original parametric EQ fitter: 500 ms window, peaking bells, Q ≤ 10, cuts to −12 dB.
    #[default]
    Classic,
    /// Improved peaking-bell PEQ: paired cross-validation, cuts to −24 dB, bass cut Q ≤ 20,
    /// merge-gain guard, and up to 20 automatic bands.
    TightPeq,
    /// Two-regime parametric EQ: 1.05 s bass + FDW direct sound, excess-phase cancellation
    /// mask, shared L+R treble shelf/bells, joint LM fit, and optional bass all-pass alignment.
    TwoRegimePeq,
    /// Minimum-phase 16,384-tap FIR built from the two-regime ideal target (~0 ms latency,
    /// zero pre-ringing, 2.9 Hz bass resolution for active modal damping).
    MinPhaseFir,
    /// Mixed-phase 16,384-tap FIR: same magnitude as [`Self::MinPhaseFir`] plus speaker
    /// crossover linearisation and coherence-weighted 45–260 Hz L/R phase alignment (~43 ms).
    MixedPhaseFir,
}

impl CorrectionMethod {
    /// All selectable correction methods, in cycle order.
    pub const ALL: &'static [Self] = &[
        Self::Classic,
        Self::TightPeq,
        Self::TwoRegimePeq,
        Self::MinPhaseFir,
        Self::MixedPhaseFir,
    ];

    /// Short display name shown in the UI and reports.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Classic => "Gentle PEQ",
            Self::TightPeq => "Tight PEQ",
            Self::TwoRegimePeq => "Two-Regime PEQ",
            Self::MinPhaseFir => "Min-phase FIR",
            Self::MixedPhaseFir => "Mixed-phase FIR",
        }
    }

    /// Lowercase ASCII identifier for CLI flags and file/folder names.
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Classic => "gentle-peq",
            Self::TightPeq => "tight-peq",
            Self::TwoRegimePeq => "two-regime",
            Self::MinPhaseFir => "min-fir",
            Self::MixedPhaseFir => "mixed-fir",
        }
    }

    /// Earlier slug accepted when reloading saved captures from older sessions.
    #[must_use]
    pub const fn legacy_slug(self) -> Option<&'static str> {
        match self {
            Self::Classic => Some("classic"),
            _ => None,
        }
    }

    /// Readable CamelCase identifier used in EQ host preset names (no spaces or slashes).
    #[must_use]
    pub const fn preset_tag(self) -> &'static str {
        match self {
            Self::Classic => "GentlePEQ",
            Self::TightPeq => "TightPEQ",
            Self::TwoRegimePeq => "TwoRegimePEQ",
            Self::MinPhaseFir => "MinPhaseFIR",
            Self::MixedPhaseFir => "MixedPhaseFIR",
        }
    }

    /// One-line plain description of how this method works.
    #[must_use]
    pub const fn summary(self) -> &'static str {
        match self {
            Self::Classic => "Mild peaking-bell PEQ (Q ≤ 10, cuts to −12 dB, up to 16 bands).",
            Self::TightPeq => {
                "Deep peaking-bell PEQ with paired CV (Q ≤ 20, cuts to −24 dB, up to 20 bands)."
            }
            Self::TwoRegimePeq => {
                "1.05 s bass + FDW direct sound, shared treble shelf, min-phase dip mask & bass all-pass."
            }
            Self::MinPhaseFir => {
                "16,384-tap minimum-phase FIR (0 ms latency, zero pre-ringing, modal damping)."
            }
            Self::MixedPhaseFir => {
                "16,384-tap mixed-phase FIR (+ crossover & 45–260 Hz L/R phase alignment, ~43 ms)."
            }
        }
    }

    /// True when this method produces a FIR convolution kernel rather than parametric bands.
    #[must_use]
    pub const fn is_fir(self) -> bool {
        matches!(self, Self::MinPhaseFir | Self::MixedPhaseFir)
    }

    /// Next method in [`Self::ALL`], wrapping around.
    #[must_use]
    pub fn next(self) -> Self {
        let i = Self::ALL.iter().position(|&m| m == self).unwrap_or(0);
        Self::ALL[(i + 1) % Self::ALL.len()]
    }

    /// Previous method in [`Self::ALL`], wrapping around.
    #[must_use]
    pub fn prev(self) -> Self {
        let i = Self::ALL.iter().position(|&m| m == self).unwrap_or(0);
        Self::ALL[(i + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

impl fmt::Display for CorrectionMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.slug())
    }
}

impl FromStr for CorrectionMethod {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let norm = s.trim().to_ascii_lowercase().replace('_', "-");
        if matches!(norm.as_str(), "classic" | "gentle") {
            return Ok(Self::Classic);
        }
        for &m in Self::ALL {
            if m.slug() == norm {
                return Ok(m);
            }
        }
        let valid: Vec<&str> = Self::ALL.iter().map(|m| m.slug()).collect();
        bail!(
            "unknown correction method {s:?}; expected one of: {}",
            valid.join(", ")
        )
    }
}

/// Everything a correction method may read from the measurements.
pub struct DesignContext<'a> {
    /// Calibrated position-averaged (and per-position) responses, `[left, right]`.
    pub responses: [&'a Responses; 2],
    /// Raw per-position sweep analyses (decay, modes, complex phase data), `[left, right]`.
    pub analyses: [&'a [SweepAnalysis]; 2],
    /// User-selected design options, including [`DesignOptions::method`].
    pub options: &'a DesignOptions,
}

/// Designs a stereo correction using the method selected in `ctx.options.method`.
#[must_use]
pub fn design_with_context(ctx: &DesignContext<'_>) -> Design {
    match ctx.options.method {
        CorrectionMethod::Classic => design_with_positions(
            [&ctx.responses[0].fit, &ctx.responses[1].fit],
            [&ctx.responses[0].positions, &ctx.responses[1].positions],
            ctx.options,
        ),
        CorrectionMethod::TightPeq => design_with_limits(
            [&ctx.responses[0].fit, &ctx.responses[1].fit],
            [&ctx.responses[0].positions, &ctx.responses[1].positions],
            ctx.options,
            TIGHT_LIMITS,
        ),
        CorrectionMethod::TwoRegimePeq => super::two_regime::design(ctx),
        CorrectionMethod::MinPhaseFir => super::fir::design_min_phase(ctx),
        CorrectionMethod::MixedPhaseFir => super::fir::design_mixed_phase(ctx),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn method_round_trips_through_slug() {
        for &m in CorrectionMethod::ALL {
            assert_eq!(m.slug().parse::<CorrectionMethod>().expect("parse"), m);
            assert_eq!(m.to_string(), m.slug());
            assert!(
                !m.preset_tag().is_empty()
                    && m.preset_tag().bytes().all(|b| b.is_ascii_alphanumeric()),
                "preset tag {:?} should be alphanumeric",
                m.preset_tag()
            );
        }
        assert_eq!(
            "classic".parse::<CorrectionMethod>().expect("legacy alias"),
            CorrectionMethod::Classic
        );
        assert_eq!(
            "gentle".parse::<CorrectionMethod>().expect("short alias"),
            CorrectionMethod::Classic
        );
        assert!("does-not-exist".parse::<CorrectionMethod>().is_err());
    }

    #[test]
    fn next_and_prev_are_inverses() {
        for &m in CorrectionMethod::ALL {
            assert_eq!(m.next().prev(), m);
            assert_eq!(m.prev().next(), m);
        }
    }
}
