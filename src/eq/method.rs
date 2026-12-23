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

use super::fit::{Design, design_with_positions};
use super::target::DesignOptions;
use crate::analysis::Responses;
use crate::dsp::sweep::SweepAnalysis;

/// Algorithm used to turn room measurements into an EQ correction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum CorrectionMethod {
    /// Conservative peaking-bell parametric EQ: 500 ms window, Q ≤ 10, cuts to −12 dB, up to 16
    /// bands chosen by paired cross-validation.
    #[default]
    Classic,
    /// Two-regime parametric EQ: 1.05 s bass + FDW direct sound, excess-phase cancellation
    /// mask, shared L+R treble shelf/bells, joint LM fit, and optional bass all-pass alignment.
    #[serde(alias = "TightPeq")]
    TwoRegimePeq,
    /// Minimum-phase 16,384-tap FIR built from the two-regime ideal target (~0 ms latency,
    /// zero pre-ringing, 2.9 Hz bass resolution for active modal damping).
    #[serde(alias = "MixedPhaseFir")]
    MinPhaseFir,
}

impl CorrectionMethod {
    /// All selectable correction methods, in cycle order.
    pub const ALL: &'static [Self] = &[Self::Classic, Self::TwoRegimePeq, Self::MinPhaseFir];

    /// Short display name shown in the UI and reports.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Classic => "Balanced PEQ",
            Self::TwoRegimePeq => "Deep-Mode PEQ",
            Self::MinPhaseFir => "High-Res FIR",
        }
    }

    /// Lowercase ASCII identifier for CLI flags and file/folder names.
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Classic => "balanced-peq",
            Self::TwoRegimePeq => "deep-mode-peq",
            Self::MinPhaseFir => "high-res-fir",
        }
    }

    /// Earlier slugs accepted when reloading saved captures from older sessions.
    #[must_use]
    pub const fn legacy_slugs(self) -> &'static [&'static str] {
        match self {
            Self::Classic => &["gentle-peq", "classic"],
            Self::TwoRegimePeq => &["two-regime", "tight-peq"],
            Self::MinPhaseFir => &["min-fir", "mixed-fir"],
        }
    }

    /// Readable CamelCase identifier used in EQ host preset names (no spaces or slashes).
    #[must_use]
    pub const fn preset_tag(self) -> &'static str {
        match self {
            Self::Classic => "BalancedPEQ",
            Self::TwoRegimePeq => "DeepModePEQ",
            Self::MinPhaseFir => "HighResFIR",
        }
    }

    /// One-line plain description of how this method works.
    #[must_use]
    pub const fn summary(self) -> &'static str {
        match self {
            Self::Classic => {
                "Cross-validated peaking-bell PEQ (Q ≤ 10, cuts to −12 dB, up to 16 bands)."
            }
            Self::TwoRegimePeq => {
                "Deep bass-mode cuts (to −28 dB, Q ≤ 20) + direct-sound treble, dip guard & bass all-pass."
            }
            Self::MinPhaseFir => {
                "16,384-tap zero-delay FIR convolution filter (2.9 Hz bass resolution, zero pre-ringing)."
            }
        }
    }

    /// True when this method produces a FIR convolution kernel rather than parametric bands.
    #[must_use]
    pub const fn is_fir(self) -> bool {
        matches!(self, Self::MinPhaseFir)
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
        match norm.as_str() {
            "balanced" | "gentle-peq" | "gentle" | "classic" => return Ok(Self::Classic),
            "deep-mode" | "two-regime" | "two-regime-peq" | "tight-peq" => {
                return Ok(Self::TwoRegimePeq);
            }
            "high-res" | "min-fir" | "min-phase-fir" | "mixed-fir" => {
                return Ok(Self::MinPhaseFir);
            }
            _ => {}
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
        CorrectionMethod::TwoRegimePeq => super::two_regime::design(ctx),
        CorrectionMethod::MinPhaseFir => super::fir::design_min_phase(ctx),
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
        for alias in ["balanced", "gentle-peq", "gentle", "classic"] {
            assert_eq!(
                alias.parse::<CorrectionMethod>().expect(alias),
                CorrectionMethod::Classic
            );
        }
        for alias in ["deep-mode", "two-regime", "two-regime-peq", "tight-peq"] {
            assert_eq!(
                alias.parse::<CorrectionMethod>().expect(alias),
                CorrectionMethod::TwoRegimePeq
            );
        }
        for alias in ["high-res", "min-fir", "min-phase-fir", "mixed-fir"] {
            assert_eq!(
                alias.parse::<CorrectionMethod>().expect(alias),
                CorrectionMethod::MinPhaseFir
            );
        }
        assert!("does-not-exist".parse::<CorrectionMethod>().is_err());
    }

    #[test]
    fn next_and_prev_are_inverses() {
        for &m in CorrectionMethod::ALL {
            assert_eq!(m.next().prev(), m);
            assert_eq!(m.prev().next(), m);
        }
    }

    #[test]
    fn dropped_methods_deserialize_cleanly_from_saved_sessions() {
        #[derive(Deserialize)]
        struct Wrap {
            method: CorrectionMethod,
        }
        let tight: Wrap = toml::from_str("method = \"TightPeq\"").expect("TightPeq alias");
        assert_eq!(tight.method, CorrectionMethod::TwoRegimePeq);
        let mixed: Wrap =
            toml::from_str("method = \"MixedPhaseFir\"").expect("MixedPhaseFir alias");
        assert_eq!(mixed.method, CorrectionMethod::MinPhaseFir);
    }
}
