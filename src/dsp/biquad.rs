//! RBJ "Audio EQ Cookbook" biquads, matching EasyEffects' `APO (DR)` band mode.

use std::f64::consts::{FRAC_1_SQRT_2, PI, TAU};

use realfft::num_complex::Complex;

/// Normalised biquad coefficients (a0 = 1).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
}

impl Biquad {
    /// Peaking (bell) filter.
    #[must_use]
    pub fn peaking(rate: f64, freq: f64, gain_db: f64, q: f64) -> Self {
        let a = 10f64.powf(gain_db / 40.0);
        let w0 = TAU * freq / rate;
        let alpha = w0.sin() / (2.0 * q);
        let cos = w0.cos();
        Self::normalise(
            1.0 + alpha * a,
            -2.0 * cos,
            1.0 - alpha * a,
            1.0 + alpha / a,
            -2.0 * cos,
            1.0 - alpha / a,
        )
    }

    /// Second-order high-pass filter.
    #[must_use]
    pub fn high_pass(rate: f64, freq: f64, q: f64) -> Self {
        let w0 = TAU * freq / rate;
        let alpha = w0.sin() / (2.0 * q);
        let cos = w0.cos();
        Self::normalise(
            (1.0 + cos) / 2.0,
            -(1.0 + cos),
            (1.0 + cos) / 2.0,
            1.0 + alpha,
            -2.0 * cos,
            1.0 - alpha,
        )
    }

    /// Second-order low-pass filter.
    #[must_use]
    pub fn low_pass(rate: f64, freq: f64, q: f64) -> Self {
        let w0 = TAU * freq / rate;
        let alpha = w0.sin() / (2.0 * q);
        let cos = w0.cos();
        Self::normalise(
            (1.0 - cos) / 2.0,
            1.0 - cos,
            (1.0 - cos) / 2.0,
            1.0 + alpha,
            -2.0 * cos,
            1.0 - alpha,
        )
    }

    /// Band-pass filter with 0 dB at its centre: `(s·ω₀/Q) / (s² + s·ω₀/Q + ω₀²)`, the shape
    /// of one resonance of a room (the simulator sums them, one per standing wave).
    #[must_use]
    pub fn band_pass(rate: f64, freq: f64, q: f64) -> Self {
        let w0 = TAU * freq / rate;
        let alpha = w0.sin() / (2.0 * q);
        let cos = w0.cos();
        Self::normalise(alpha, 0.0, -alpha, 1.0 + alpha, -2.0 * cos, 1.0 - alpha)
    }

    /// High-shelf filter with shelf slope S = 1 (Q = 1/√2).
    #[must_use]
    pub fn high_shelf(rate: f64, freq: f64, gain_db: f64) -> Self {
        Self::high_shelf_q(rate, freq, gain_db, FRAC_1_SQRT_2)
    }

    /// High-shelf filter parameterized by `q` (RBJ Audio EQ Cookbook, matching Equalizer APO `HSC`).
    #[must_use]
    pub fn high_shelf_q(rate: f64, freq: f64, gain_db: f64, q: f64) -> Self {
        let a = 10f64.powf(gain_db / 40.0);
        let w0 = TAU * freq / rate;
        let cos = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let sq = 2.0 * a.sqrt() * alpha;
        Self::normalise(
            a * ((a + 1.0) + (a - 1.0) * cos + sq),
            -2.0 * a * ((a - 1.0) + (a + 1.0) * cos),
            a * ((a + 1.0) + (a - 1.0) * cos - sq),
            (a + 1.0) - (a - 1.0) * cos + sq,
            2.0 * ((a - 1.0) - (a + 1.0) * cos),
            (a + 1.0) - (a - 1.0) * cos - sq,
        )
    }

    /// Low-shelf filter parameterized by `q` (RBJ Audio EQ Cookbook, matching Equalizer APO `LSC`).
    #[must_use]
    pub fn low_shelf(rate: f64, freq: f64, gain_db: f64, q: f64) -> Self {
        let a = 10f64.powf(gain_db / 40.0);
        let w0 = TAU * freq / rate;
        let cos = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let sq = 2.0 * a.sqrt() * alpha;
        Self::normalise(
            a * ((a + 1.0) - (a - 1.0) * cos + sq),
            2.0 * a * ((a - 1.0) - (a + 1.0) * cos),
            a * ((a + 1.0) - (a - 1.0) * cos - sq),
            (a + 1.0) + (a - 1.0) * cos + sq,
            -2.0 * ((a - 1.0) + (a + 1.0) * cos),
            (a + 1.0) + (a - 1.0) * cos - sq,
        )
    }

    /// Second-order all-pass filter (0 dB magnitude everywhere; rotates phase by −180° at `freq`).
    #[must_use]
    pub fn all_pass(rate: f64, freq: f64, q: f64) -> Self {
        let w0 = TAU * freq / rate;
        let cos = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        Self::normalise(
            1.0 - alpha,
            -2.0 * cos,
            1.0 + alpha,
            1.0 + alpha,
            -2.0 * cos,
            1.0 - alpha,
        )
    }

    /// Normalised coefficients `(b0, b1, b2, a1, a2)`.
    #[must_use]
    pub fn coeffs(&self) -> (f64, f64, f64, f64, f64) {
        (self.b0, self.b1, self.b2, self.a1, self.a2)
    }

    fn normalise(b0: f64, b1: f64, b2: f64, a0: f64, a1: f64, a2: f64) -> Self {
        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
        }
    }

    /// Complex frequency response `H(e^{jω})` at `freq`, evaluated in half-angle form
    /// (`cos ω = 1 − 2 sin²(ω/2)`, `cos 2ω = 1 − 2 sin²ω`) so low-frequency poles/zeros never
    /// suffer `1 − 2 + 1` floating-point cancellation.
    #[must_use]
    pub fn response(&self, rate: f64, freq: f64) -> Complex<f64> {
        let w = 2.0 * PI * freq / rate;
        let sh = (0.5 * w).sin();
        let sh2 = 2.0 * sh * sh;
        let s1 = w.sin();
        let s1_2 = 2.0 * s1 * s1;
        let num = Complex::new(
            (self.b0 + self.b1 + self.b2) - self.b1 * sh2 - self.b2 * s1_2,
            -s1 * ((self.b1 + 2.0 * self.b2) - 2.0 * self.b2 * sh2),
        );
        let den = Complex::new(
            (1.0 + self.a1 + self.a2) - self.a1 * sh2 - self.a2 * s1_2,
            -s1 * ((self.a1 + 2.0 * self.a2) - 2.0 * self.a2 * sh2),
        );
        num / den
    }

    /// Phase response in radians at `freq`.
    #[must_use]
    pub fn phase_rad(&self, rate: f64, freq: f64) -> f64 {
        self.response(rate, freq).arg()
    }

    /// Magnitude response in dB at `freq` (cancellation-free half-angle form).
    #[must_use]
    pub fn magnitude_db(&self, rate: f64, freq: f64) -> f64 {
        let w = 2.0 * PI * freq / rate;
        let sh = (0.5 * w).sin();
        let sh2 = 2.0 * sh * sh;
        let s1 = w.sin();
        let s1_2 = 2.0 * s1 * s1;
        let num_re = (self.b0 + self.b1 + self.b2) - self.b1 * sh2 - self.b2 * s1_2;
        let num_im = -s1 * ((self.b1 + 2.0 * self.b2) - 2.0 * self.b2 * sh2);
        let den_re = (1.0 + self.a1 + self.a2) - self.a1 * sh2 - self.a2 * s1_2;
        let den_im = -s1 * ((self.a1 + 2.0 * self.a2) - 2.0 * self.a2 * sh2);
        let num = num_re * num_re + num_im * num_im;
        let den = den_re * den_re + den_im * den_im;
        10.0 * (num / den).max(1e-30).log10()
    }

    /// Filters `samples` in place (direct form II transposed, zero initial state).
    pub fn process(&self, samples: &mut [f64]) {
        let mut state = BiquadState::default();
        for x in samples.iter_mut() {
            *x = self.tick(&mut state, *x);
        }
    }

    /// Filters one sample, carrying `state` between calls.
    pub fn tick(&self, state: &mut BiquadState, x: f64) -> f64 {
        let y = self.b0 * x + state.z1;
        state.z1 = self.b1 * x - self.a1 * y + state.z2;
        state.z2 = self.b2 * x - self.a2 * y;
        y
    }
}

/// Delay-line state for [`Biquad::tick`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct BiquadState {
    z1: f64,
    z2: f64,
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: f64 = 48_000.0;

    #[test]
    fn peaking_has_full_gain_at_centre() {
        for (f, g, q) in [(100.0, -6.0, 4.0), (1000.0, 3.0, 1.0), (8000.0, -12.0, 0.7)] {
            let bq = Biquad::peaking(RATE, f, g, q);
            let got = bq.magnitude_db(RATE, f);
            assert!((got - g).abs() < 1e-9, "f={f} g={g}: got {got}");
        }
    }

    #[test]
    fn band_pass_peaks_at_0_db_and_its_width_follows_q() {
        let (f, q) = (45.0, 10.0);
        let bq = Biquad::band_pass(RATE, f, q);
        assert!(bq.magnitude_db(RATE, f).abs() < 1e-6);
        // Half power at the band edges, f·(√(1 + 1/4Q²) ± 1/2Q).
        let half = (1.0 + 1.0 / (4.0 * q * q)).sqrt();
        for edge in [f * (half - 0.5 / q), f * (half + 0.5 / q)] {
            let got = bq.magnitude_db(RATE, edge);
            assert!((got + 3.01).abs() < 0.05, "{edge} Hz: {got}");
        }
        assert!(bq.magnitude_db(RATE, 4.5) < -25.0);
    }

    #[test]
    fn peaking_is_unity_far_away_and_at_dc() {
        let bq = Biquad::peaking(RATE, 1000.0, -10.0, 2.0);
        assert!(bq.magnitude_db(RATE, 1e-3).abs() < 1e-6);
        assert!(bq.magnitude_db(RATE, 20.0).abs() < 0.01);
    }

    #[test]
    fn peaking_matches_hand_computed_coefficients() {
        // f0 = 1 kHz, +6 dB, Q = 1 at 48 kHz, computed independently from the cookbook formulas.
        let bq = Biquad::peaking(RATE, 1000.0, 6.0, 1.0);
        let a = 10f64.powf(6.0 / 40.0);
        let w0 = TAU * 1000.0 / RATE;
        let alpha = w0.sin() / 2.0;
        let a0 = 1.0 + alpha / a;
        assert!((bq.b0 - (1.0 + alpha * a) / a0).abs() < 1e-12);
        assert!((bq.a2 - (1.0 - alpha / a) / a0).abs() < 1e-12);
        // Half-gain bandwidth: for Q=1 the -3 dB-of-6 points sit near f0 * 2^(±0.69).
        let edge = bq.magnitude_db(RATE, 1000.0 * 2f64.powf(0.6943));
        assert!((edge - 3.0).abs() < 0.15, "edge gain {edge}");
    }

    #[test]
    fn processing_matches_magnitude() {
        let bq = Biquad::peaking(RATE, 500.0, -9.0, 3.0);
        let n = 48_000;
        let mut x: Vec<f64> = (0..n)
            .map(|i| (TAU * 500.0 * i as f64 / RATE).sin())
            .collect();
        bq.process(&mut x);
        let rms = (x[n / 2..].iter().map(|v| v * v).sum::<f64>() / (n / 2) as f64).sqrt();
        let got = 20.0 * (rms * 2f64.sqrt()).log10();
        assert!((got + 9.0).abs() < 0.01, "got {got}");
    }

    #[test]
    fn shelves_reach_full_gain_in_their_passbands_and_half_gain_at_corner() {
        let ls = Biquad::low_shelf(RATE, 150.0, -6.0, FRAC_1_SQRT_2);
        assert!((ls.magnitude_db(RATE, 5.0) + 6.0).abs() < 0.02);
        assert!((ls.magnitude_db(RATE, 150.0) + 3.0).abs() < 0.05);
        assert!(ls.magnitude_db(RATE, 5000.0).abs() < 0.02);

        let hs = Biquad::high_shelf_q(RATE, 4000.0, -8.0, FRAC_1_SQRT_2);
        assert!(hs.magnitude_db(RATE, 100.0).abs() < 0.02);
        assert!((hs.magnitude_db(RATE, 4000.0) + 4.0).abs() < 0.1);
        assert!((hs.magnitude_db(RATE, 18_000.0) + 8.0).abs() < 0.25);
        assert_eq!(hs, Biquad::high_shelf(RATE, 4000.0, -8.0));
    }

    #[test]
    fn all_pass_has_flat_magnitude_and_180_degree_shift_at_centre() {
        let ap = Biquad::all_pass(RATE, 100.0, 1.0);
        for f in [20.0, 50.0, 100.0, 250.0, 1000.0, 10_000.0] {
            assert!(
                ap.magnitude_db(RATE, f).abs() < 1e-9,
                "{f} Hz magnitude was {}",
                ap.magnitude_db(RATE, f)
            );
        }
        let ph = ap.phase_rad(RATE, 100.0);
        assert!((ph.abs() - PI).abs() < 1e-3, "phase at centre {ph}");
    }
}
