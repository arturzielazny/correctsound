//! Loudness-matched multi-method comparison and real-microphone verification scoring.
//!
//! [`design_all_loudness_matched`] builds every [`CorrectionMethod`] for the same session and
//! trims each design's preamp so all methods match in 300–3000 Hz in-room loudness while keeping
//! ≥ 1 dB digital headroom. [`evaluate_verified`] scores a live verification sweep through the
//! EQ host, and [`summary_text`] formats a side-by-side table comparing every tested method.

use std::f64::consts::TAU;
use std::fmt::Write as _;

use super::FilterKind;
use super::fit::Design;
use super::method::{CorrectionMethod, DesignContext, design_with_context};
use super::target::DesignOptions;
use super::two_regime::ALLPASS_HEADROOM_DB;
use crate::analysis::Responses;
use crate::dsp::phase::wrap_pi;
use crate::dsp::spectrum::{Response, Smoothing, grid, smooth_power};
use crate::dsp::sweep::{SweepAnalysis, lr_delay_samples};
use crate::dsp::{SAMPLE_RATE, db_to_power};

/// Minimum digital headroom below 0 dBFS enforced across all loudness-matched presets.
const MIN_HEADROOM_DB: f64 = 1.0;

/// Designs every method in [`CorrectionMethod::ALL`] in parallel and adjusts each design's
/// `preamp_db` so all methods produce the exact same pink-weighted 300–3000 Hz in-room level
/// (with ≥ 1 dB digital headroom).
#[must_use]
pub fn design_all_loudness_matched(ctx: &DesignContext<'_>) -> Vec<(CorrectionMethod, Design)> {
    let methods: Vec<CorrectionMethod> = CorrectionMethod::ALL.to_vec();
    let mut designs: Vec<(CorrectionMethod, Design)> = crate::background::map(methods, |m| {
        let opts = DesignOptions {
            method: m,
            ..*ctx.options
        };
        let m_ctx = DesignContext {
            responses: ctx.responses,
            analyses: ctx.analyses,
            options: &opts,
        };
        (m, design_with_context(&m_ctx))
    });
    loudness_match_designs(&mut designs, ctx.responses);
    designs
}

/// Adjusts `eq.preamp_db` on each design in `designs` so all share the same pink-weighted
/// 300–3000 Hz stereo in-room loudness and every preset stays ≥ [`MIN_HEADROOM_DB`] below 0 dBFS.
pub fn loudness_match_designs(
    designs: &mut [(CorrectionMethod, Design)],
    measured: [&Responses; 2],
) {
    if designs.is_empty() {
        return;
    }
    let freqs = grid();
    let mut loudnesses = Vec::with_capacity(designs.len());
    let mut max_gains = Vec::with_capacity(designs.len());

    for (_, d) in designs.iter() {
        let shape_l = d.eq.shape_db(0, &freqs);
        let shape_r = d.eq.shape_db(1, &freqs);
        let tl = d.eq.trim_db[0];
        let tr = d.eq.trim_db[1];
        let ap_l = if d.eq.channels[0]
            .iter()
            .any(|f| f.kind == FilterKind::AllPass)
        {
            ALLPASS_HEADROOM_DB
        } else {
            0.0
        };
        let ap_r = if d.eq.channels[1]
            .iter()
            .any(|f| f.kind == FilterKind::AllPass)
        {
            ALLPASS_HEADROOM_DB
        } else {
            0.0
        };
        // Pink-weighted stereo in-room power in 300–3000 Hz (on log-spaced grid, uniform bin
        // weights already represent equal energy per octave = pink weighting!).
        let mut p_sum = 0.0;
        let mut count = 0usize;
        let mut max_g = f64::NEG_INFINITY;
        for (i, &f) in freqs.iter().enumerate() {
            let gl = shape_l[i] + tl;
            let gr = shape_r[i] + tr;
            max_g = max_g.max(gl + ap_l).max(gr + ap_r);
            if (300.0..=3_000.0).contains(&f) {
                let pl = db_to_power(measured[0].fit.at(f) + gl);
                let pr = db_to_power(measured[1].fit.at(f) + gr);
                p_sum += pl + pr;
                count += 1;
            }
        }
        let mid_db = if count > 0 {
            10.0 * (p_sum / count as f64).max(1e-30).log10()
        } else {
            0.0
        };
        loudnesses.push(mid_db);
        max_gains.push(max_g);
    }

    // Common target loudness: loudest possible such that every preset has ≥ MIN_HEADROOM_DB.
    let target_loud = loudnesses
        .iter()
        .zip(&max_gains)
        .map(|(&l, &mg)| l - mg - MIN_HEADROOM_DB)
        .fold(f64::INFINITY, f64::min);

    for ((_, d), &mid_db) in designs.iter_mut().zip(&loudnesses) {
        let preamp = target_loud - mid_db;
        d.eq.preamp_db = (preamp * 100.0).round() / 100.0;
    }
}

/// Computes the flat preamp gain (dB, ≤ 0) that makes uncorrected `measured` audio match the
/// loudness-matched `designs` in pink-weighted 300–3000 Hz stereo in-room power, so live A/B
/// auditioning of `Raw (no EQ)` has no volume jump.
#[must_use]
pub fn raw_loudness_match_preamp_db(
    designs: &[(CorrectionMethod, Design)],
    measured: [&Responses; 2],
) -> f64 {
    let Some((_, first)) = designs.first() else {
        return 0.0;
    };
    let freqs = grid();
    let shape_l = first.eq.shape_db(0, &freqs);
    let shape_r = first.eq.shape_db(1, &freqs);
    let (mut p_eq, mut p_raw, mut n) = (0.0, 0.0, 0usize);
    for (i, &f) in freqs.iter().enumerate() {
        if (300.0..=3_000.0).contains(&f) {
            let ml = measured[0].fit.at(f);
            let mr = measured[1].fit.at(f);
            p_raw += db_to_power(ml) + db_to_power(mr);
            p_eq += db_to_power(ml + shape_l[i] + first.eq.trim_db[0] + first.eq.preamp_db)
                + db_to_power(mr + shape_r[i] + first.eq.trim_db[1] + first.eq.preamp_db);
            n += 1;
        }
    }
    if n == 0 || p_raw <= 1e-30 || p_eq <= 1e-30 {
        return 0.0;
    }
    let delta = 10.0 * (p_eq / p_raw).log10();
    ((delta.min(0.0)) * 100.0).round() / 100.0
}

/// Ranks methods and returns `(best_overall_index, best_zero_latency_index)` into `scores`.
/// When any methods have live mic verification (`measured == true`), only verified methods
/// compete for the winners so unverified predictions cannot outrank measured results.
#[must_use]
pub fn pick_winners(scores: &[MethodScore]) -> (Option<usize>, Option<usize>) {
    let any_verified = scores.iter().any(|s| s.measured);
    let rank = |s: &MethodScore| -> f64 {
        let peak = s.worst_peak_db[0].max(s.worst_peak_db[1]).max(0.0);
        let bass = 0.5 * (s.bass_rms_db[0] + s.bass_rms_db[1]);
        if !s.measured {
            return peak + 0.5 * bass;
        }
        let decay = s.bass_decay_ms[0].max(s.bass_decay_ms[1]);
        let mono_penalty = s
            .mono_lr_db
            .map_or(0.0, |(med, _)| 0.6 * (3.0 - med).max(0.0));
        peak + 0.5 * bass + 0.03 * s.lr_bass_phase_deg + 0.004 * decay + mono_penalty
    };
    let eligible = |s: &MethodScore| !any_verified || s.measured;
    let best_all = scores
        .iter()
        .enumerate()
        .filter(|(_, s)| eligible(s))
        .min_by(|a, b| rank(a.1).total_cmp(&rank(b.1)))
        .map(|(i, _)| i);
    let best_zero = scores
        .iter()
        .enumerate()
        .filter(|(_, s)| eligible(s) && s.latency_ms < 1.0)
        .min_by(|a, b| rank(a.1).total_cmp(&rank(b.1)))
        .map(|(i, _)| i);
    (best_all, best_zero)
}

/// Plain-language starting recommendation: `(method_index_0_based, explanation)`.
///
/// Before mic verification, defaults to the best predicted `0 ms` method so users are never
/// surprised by FIR lip-sync delay before testing; once verified, recommends the best verified
/// method (and mentions the best `0 ms` option if the winner adds delay).
#[must_use]
pub fn recommendation(scores: &[MethodScore]) -> Option<(usize, String)> {
    let (best_all, best_zero) = pick_winners(scores);
    let any_verified = scores.iter().any(|s| s.measured);
    let verified_count = scores.iter().filter(|s| s.measured).count();
    if !any_verified {
        let idx = best_zero.or(best_all)?;
        let s = &scores[idx];
        let text = if s.latency_ms < 1.0 {
            format!(
                "Recommended: {} — lowest predicted bass error with 0 ms delay",
                s.label
            )
        } else {
            format!("Recommended: {} — lowest predicted bass error", s.label)
        };
        return Some((idx, text));
    }
    let idx = best_all?;
    let s = &scores[idx];
    let scope = if verified_count == scores.len() {
        "verified".to_owned()
    } else {
        format!("among {verified_count} verified")
    };
    let text = match best_zero {
        Some(z) if z != idx && s.latency_ms >= 1.0 => format!(
            "Recommended: {} ({scope}, {:.0} ms delay; 0 ms best: {})",
            s.label, s.latency_ms, scores[z].label
        ),
        _ if s.latency_ms < 1.0 => {
            format!("Recommended: {} — best {scope}, 0 ms delay", s.label)
        }
        _ => format!("Recommended: {} — best {scope}", s.label),
    };
    Some((idx, text))
}

/// Measured or predicted effectiveness metrics for one correction method (or the raw room).
#[derive(Debug, Clone, PartialEq)]
pub struct MethodScore {
    /// Human label (`"Raw (no EQ)"` or [`CorrectionMethod::label`]).
    pub label: String,
    /// Optional method enum (`None` for the raw baseline).
    pub method: Option<CorrectionMethod>,
    /// True when backed by a real mic measurement (`Raw` or live verified through the EQ host);
    /// false when computed from the EQ's predicted response before mic verification.
    pub measured: bool,
    /// RMS error vs target across each channel's corrected band, dB.
    pub rms_target_db: [f64; 2],
    /// RMS error vs target in the modal bass band (60–250 Hz), dB.
    pub bass_rms_db: [f64; 2],
    /// Worst positive peak above target in 30–300 Hz, dB.
    pub worst_peak_db: [f64; 2],
    /// Shape RMS between verification measurement and predicted curve (`None` when unverified/raw).
    pub pred_match_db: Option<[f64; 2]>,
    /// Longest bass modal fade time (30–200 Hz, ms to drop 20 dB), per channel (measured only).
    pub bass_decay_ms: [f64; 2],
    /// Median `60–120 Hz` `|L − R|` FDW phase difference (degrees), measured only.
    pub lr_bass_phase_deg: f64,
    /// Real measured acoustic `L+R` mono summation gain (`60–150 Hz`) relative to incoherent
    /// power sum `0.5·(|H_L|² + |H_R|²)`: `(median_db, worst_db)` where `+3.0 dB` is ideal
    /// coherent summation, `0.0 dB` is 90° uncorrelated, and `< 0 dB` is cancellation.
    pub mono_lr_db: Option<(f64, f64)>,
    /// Processing latency in milliseconds.
    pub latency_ms: f64,
    /// Concise filter/kernel summary (e.g. `"14/13 bands"` or `"16384 taps"`).
    pub detail: String,
}

/// Scores the uncorrected baseline from the first mic position's captures (same spot where
/// verification sweeps are recorded).
#[must_use]
pub fn evaluate_raw(
    reference_design: &Design,
    measured: [&Responses; 2],
    raw_analyses: [&SweepAnalysis; 2],
    raw_both: Option<&SweepAnalysis>,
) -> MethodScore {
    let raw_pos: [&Response; 2] =
        [0, 1].map(|c| measured[c].positions.first().unwrap_or(&measured[c].fit));
    let mut rms_target_db = [0.0; 2];
    let mut bass_rms_db = [0.0; 2];
    let mut worst_peak_db = [0.0; 2];
    let mut bass_decay_ms = [0.0; 2];
    for c in 0..2 {
        let t = &reference_design.channels[c].target;
        let offset = level_offset(raw_pos[c], |f| t.db_at(f), |f| t.in_range(f));
        rms_target_db[c] = band_rms(raw_pos[c], offset, |f| t.db_at(f), |f| t.in_range(f));
        bass_rms_db[c] = band_rms(
            raw_pos[c],
            offset,
            |f| t.db_at(f),
            |f| (60.0..=250.0).contains(&f) && t.in_range(f),
        );
        worst_peak_db[c] = worst_peak(
            raw_pos[c],
            offset,
            |f| t.db_at(f),
            |f| (30.0..=300.0).contains(&f) && (t.in_range(f) || t.cut_only(f)),
        );
        bass_decay_ms[c] = worst_decay_ms(raw_analyses[c]);
    }
    MethodScore {
        label: "Raw (no EQ)".into(),
        method: None,
        measured: true,
        rms_target_db,
        bass_rms_db,
        worst_peak_db,
        pred_match_db: None,
        bass_decay_ms,
        lr_bass_phase_deg: lr_bass_phase_deg(raw_analyses[0], raw_analyses[1]),
        mono_lr_db: raw_both
            .and_then(|b| mono_lr_summation_db(raw_analyses[0], raw_analyses[1], b)),
        latency_ms: 0.0,
        detail: "uncorrected".into(),
    }
}

/// Predicts a method's Position-1 500 ms room metrics before live mic verification, using the
/// exact same yardstick as [`evaluate_raw`] and [`evaluate_verified`]. Post-EQ decay and
/// acoustic `L+R` summation stay unmeasured until verified with the mic.
#[must_use]
pub fn evaluate_predicted(
    method: CorrectionMethod,
    design: &Design,
    measured: [&Responses; 2],
) -> MethodScore {
    let mut rms_target_db = [0.0; 2];
    let mut bass_rms_db = [0.0; 2];
    let mut worst_peak_db = [0.0; 2];
    for c in 0..2 {
        let t = &design.channels[c].target;
        let first = measured[c].positions.first().unwrap_or(&measured[c].fit);
        let eq_shape = design.eq.shape_db(c, &first.freqs);
        let pred = Response {
            freqs: first.freqs.clone(),
            db: first
                .db
                .iter()
                .zip(&eq_shape)
                .map(|(m, e)| m + e + design.eq.trim_db[c])
                .collect(),
        };
        let offset = level_offset(&pred, |f| t.db_at(f), |f| t.in_range(f));
        rms_target_db[c] = band_rms(&pred, offset, |f| t.db_at(f), |f| t.in_range(f));
        bass_rms_db[c] = band_rms(
            &pred,
            offset,
            |f| t.db_at(f),
            |f| (60.0..=250.0).contains(&f) && t.in_range(f),
        );
        worst_peak_db[c] = worst_peak(
            &pred,
            offset,
            |f| t.db_at(f),
            |f| (30.0..=300.0).contains(&f) && (t.in_range(f) || t.cut_only(f)),
        );
    }
    MethodScore {
        label: method.label().to_owned(),
        method: Some(method),
        measured: false,
        rms_target_db,
        bass_rms_db,
        worst_peak_db,
        pred_match_db: None,
        bass_decay_ms: [0.0, 0.0],
        lr_bass_phase_deg: 0.0,
        mono_lr_db: None,
        latency_ms: design.eq.latency_ms(),
        detail: design_detail(design),
    }
}

fn design_detail(design: &Design) -> String {
    if let Some(fir) = &design.eq.fir {
        format!("{} taps", fir.taps())
    } else {
        format!(
            "{}/{} bands",
            design.eq.channels[0].len(),
            design.eq.channels[1].len()
        )
    }
}

/// Scores a live verification measurement recorded through the EQ host for `method`.
///
/// All methods are scored on the same 500 ms room response (`verified_resp[c].fit`) as a common
/// yardstick; methods targeting FDW direct sound above 350 Hz (Deep-Mode PEQ and High-Res FIR) intentionally
/// leave late room reflections above 350 Hz uncorrected.
#[must_use]
pub fn evaluate_verified(
    method: CorrectionMethod,
    design: &Design,
    measured: [&Responses; 2],
    verified_analyses: [&SweepAnalysis; 2],
    verified_resp: [&Responses; 2],
    verified_both: Option<&SweepAnalysis>,
) -> MethodScore {
    let mut rms_target_db = [0.0; 2];
    let mut bass_rms_db = [0.0; 2];
    let mut worst_peak_db = [0.0; 2];
    let mut pred_match_db = [0.0; 2];
    let mut bass_decay_ms = [0.0; 2];

    for c in 0..2 {
        let ch = &design.channels[c];
        let t = &ch.target;
        let v = &verified_resp[c].fit;
        let offset = level_offset(v, |f| t.db_at(f), |f| t.in_range(f));
        rms_target_db[c] = band_rms(v, offset, |f| t.db_at(f), |f| t.in_range(f));
        bass_rms_db[c] = band_rms(
            v,
            offset,
            |f| t.db_at(f),
            |f| (60.0..=250.0).contains(&f) && t.in_range(f),
        );
        worst_peak_db[c] = worst_peak(
            v,
            offset,
            |f| t.db_at(f),
            |f| (30.0..=300.0).contains(&f) && (t.in_range(f) || t.cut_only(f)),
        );
        // Expected at first mic position: pos1 + EQ shape.
        let first = measured[c].positions.first().unwrap_or(&measured[c].fit);
        let eq_shape = design.eq.shape_db(c, &first.freqs);
        let expected: Vec<f64> = first
            .db
            .iter()
            .zip(&eq_shape)
            .map(|(m, e)| m + e + design.eq.trim_db[c])
            .collect();
        let diffs: Vec<f64> = v
            .freqs
            .iter()
            .zip(&expected)
            .zip(&v.db)
            .filter(|&((&f, _), _)| t.in_range(f))
            .map(|((_, &p), &m)| m - p)
            .collect();
        if !diffs.is_empty() {
            let mean = diffs.iter().sum::<f64>() / diffs.len() as f64;
            pred_match_db[c] =
                (diffs.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / diffs.len() as f64).sqrt();
        }
        bass_decay_ms[c] = worst_decay_ms(verified_analyses[c]);
    }

    MethodScore {
        label: method.label().to_owned(),
        method: Some(method),
        measured: true,
        rms_target_db,
        bass_rms_db,
        worst_peak_db,
        pred_match_db: Some(pred_match_db),
        bass_decay_ms,
        lr_bass_phase_deg: lr_bass_phase_deg(verified_analyses[0], verified_analyses[1]),
        mono_lr_db: verified_both
            .and_then(|b| mono_lr_summation_db(verified_analyses[0], verified_analyses[1], b)),
        latency_ms: design.eq.latency_ms(),
        detail: design_detail(design),
    }
}

/// Formats a `[left, right]` worst bass-ringing fade time pair, rendering `0 ms` (no ringing
/// mode above threshold) cleanly as `clean` instead of `0ms`.
#[must_use]
pub fn format_decay_pair(decay_ms: [f64; 2]) -> String {
    let clean = |ms: f64| ms <= 0.5;
    match (clean(decay_ms[0]), clean(decay_ms[1])) {
        (true, true) => "clean".to_owned(),
        (true, false) => format!("clean/{:.0}ms", decay_ms[1]),
        (false, true) => format!("{:.0}ms/clean", decay_ms[0]),
        (false, false) => format!("{:.0}/{:.0}ms", decay_ms[0], decay_ms[1]),
    }
}

/// Formats a plain-text / Markdown comparison summary table for `benchmark-summary.txt`.
#[must_use]
pub fn summary_text(raw: &MethodScore, scores: &[MethodScore]) -> String {
    let any_verified = scores.iter().any(|r| r.measured);
    let mut s = String::new();
    let heading = if any_verified {
        "CorrectSound Multi-Method Verification Summary"
    } else {
        "CorrectSound Multi-Method Comparison Summary (Predicted)"
    };
    let _ = writeln!(s, "{heading}");
    let _ = writeln!(s, "{}", "=".repeat(heading.len()));
    let _ = writeln!(
        s,
        "{:<16} | {:>11} | {:>11} | {:>11} | {:>9} | {:>11} | {:>11} | {:>7} | {:>7} | Filter",
        "Method",
        "RMS L/R",
        "Bass L/R",
        "Peak L/R",
        "Pred L/R",
        "Decay L/R",
        "Mono L+R",
        "L-R ph",
        "Latency",
    );
    let _ = writeln!(s, "{}", "-".repeat(128));
    for row in std::iter::once(raw).chain(scores.iter()) {
        let pred = match row.pred_match_db {
            Some([l, r]) => format!("{l:4.1}/{r:4.1}"),
            None if !row.measured => "  (pred) ".to_owned(),
            None => "   —     ".to_owned(),
        };
        let mono = match row.mono_lr_db {
            Some((med, min)) => format!("{med:+4.1}/{min:+5.1}"),
            None => "     —     ".to_owned(),
        };
        let decay = if row.measured {
            format_decay_pair(row.bass_decay_ms)
        } else {
            "—".to_owned()
        };
        let phase = if row.measured {
            format!("{:>5.0}° ", row.lr_bass_phase_deg)
        } else {
            "   —   ".to_owned()
        };
        let _ = writeln!(
            s,
            "{:<16} | {:>4.1}/{:<4.1}dB | {:>4.1}/{:<4.1}dB | {:>+4.1}/{:<+4.1} | {:>9} | {:>11} | {:>11} | {:>7} | {:>5.1}ms | {}",
            row.label,
            row.rms_target_db[0],
            row.rms_target_db[1],
            row.bass_rms_db[0],
            row.bass_rms_db[1],
            row.worst_peak_db[0],
            row.worst_peak_db[1],
            pred,
            decay,
            mono,
            phase,
            row.latency_ms,
            row.detail,
        );
    }
    let _ = writeln!(
        s,
        "\nColumns: RMS L/R = full-band RMS vs target (all methods scored on the same 500 ms room\n\
         response as a common yardstick; Deep-Mode PEQ and High-Res FIR intentionally target FDW direct sound\n\
         above 350 Hz); Bass L/R = 60–250 Hz RMS; Peak L/R = worst positive peak in 30–300 Hz;\n\
         Pred L/R = measured vs predicted shape RMS; Decay L/R = worst 30–200 Hz fade time (20 dB\n\
         drop); Mono L+R = measured 60–150 Hz simultaneous L+R summation gain (median/min dB vs\n\
         incoherent sum; +3.0 dB ideal coherent, 0 dB uncorrelated, < 0 dB cancellation); L-R ph =\n\
         median 60–120 Hz |L−R| FDW phase difference (including measured L/R timing offset when an\n\
         acoustic timing chirp was present)."
    );
    s
}

/// Removes the broadband level offset between `resp` and `target` over `300–3000 Hz` (falling back
/// to `in_band` if `300–3000 Hz` is empty).
fn level_offset(
    resp: &Response,
    target: impl Fn(f64) -> f64,
    in_band: impl Fn(f64) -> bool,
) -> f64 {
    let mean_over = |pred: &dyn Fn(f64) -> bool| -> Option<f64> {
        let (sum, n) = resp
            .freqs
            .iter()
            .zip(&resp.db)
            .filter(|&(&f, _)| pred(f))
            .fold((0.0, 0usize), |(s, n), (&f, &d)| {
                (s + (d - target(f)), n + 1)
            });
        (n > 0).then(|| sum / n as f64)
    };
    mean_over(&|f| (300.0..=3_000.0).contains(&f))
        .or_else(|| mean_over(&in_band))
        .unwrap_or(0.0)
}

fn band_rms(
    resp: &Response,
    offset: f64,
    target: impl Fn(f64) -> f64,
    in_band: impl Fn(f64) -> bool,
) -> f64 {
    let (sum, n) = resp
        .freqs
        .iter()
        .zip(&resp.db)
        .filter(|&(&f, _)| in_band(f))
        .fold((0.0, 0usize), |(s, n), (&f, &d)| {
            (s + (d - offset - target(f)).powi(2), n + 1)
        });
    if n == 0 { 0.0 } else { (sum / n as f64).sqrt() }
}

fn worst_peak(
    resp: &Response,
    offset: f64,
    target: impl Fn(f64) -> f64,
    in_band: impl Fn(f64) -> bool,
) -> f64 {
    resp.freqs
        .iter()
        .zip(&resp.db)
        .filter(|&(&f, _)| in_band(f))
        .map(|(&f, &d)| d - offset - target(f))
        .fold(f64::NEG_INFINITY, f64::max)
        .max(-99.0)
}

fn worst_decay_ms(a: &SweepAnalysis) -> f64 {
    a.waterfall
        .ringing(30.0)
        .into_iter()
        .filter(|r| r.hz <= 200.0)
        .map(|r| r.fade_ms)
        .fold(0.0_f64, f64::max)
}

/// Median `60–120 Hz` `|L − R|` FDW phase difference (degrees), preserving impulse polarity via
/// [`crate::dsp::phase::PhaseAnalysis::signed_fdw_phase_rad`] and including the measured
/// inter-speaker arrival offset from the pre-sweep acoustic timing chirp when present.
fn lr_bass_phase_deg(left: &SweepAnalysis, right: &SweepAnalysis) -> f64 {
    let freqs = grid();
    if left.phase.fdw_phase_rad.len() != freqs.len()
        || right.phase.fdw_phase_rad.len() != freqs.len()
    {
        return 0.0;
    }
    let dt = lr_delay_samples(left, right).unwrap_or(0.0);
    let rate = f64::from(SAMPLE_RATE);
    let mut diffs: Vec<f64> = freqs
        .iter()
        .enumerate()
        .filter(|&(_, &f)| (60.0..=120.0).contains(&f))
        .map(|(i, &f)| {
            let pl = left.phase.signed_fdw_phase_rad(i);
            let pr = right.phase.signed_fdw_phase_rad(i);
            let d = pl - pr + TAU * f * dt / rate;
            wrap_pi(d).abs().to_degrees()
        })
        .collect();
    if diffs.is_empty() {
        return 0.0;
    }
    diffs.sort_by(f64::total_cmp);
    diffs[diffs.len() / 2]
}

/// Computes the real acoustic `60–150 Hz` mono `L+R` summation gain `(median_db, worst_db)` from
/// a simultaneous `L+R` sweep played at `−3 dB` (`1/√2`) per channel, relative to the incoherent
/// power sum `0.5 · (|H_L|² + |H_R|²)`.
///
/// Ideal coherent summation (`0°` between speakers) yields `+3.01 dB`; `90°` yields `0.0 dB`;
/// negative values indicate real acoustic bass cancellation between left and right.
#[must_use]
pub fn mono_lr_summation_db(
    left: &SweepAnalysis,
    right: &SweepAnalysis,
    both: &SweepAnalysis,
) -> Option<(f64, f64)> {
    let smooth = Smoothing::Fixed(1.0 / 12.0);
    let rl = smooth_power(&left.power, left.bin_hz, smooth);
    let rr = smooth_power(&right.power, right.bin_hz, smooth);
    let rb = smooth_power(&both.power, both.bin_hz, smooth);
    let mut gains = Vec::new();
    for i in 0..rb.freqs.len() {
        let f = rb.freqs[i];
        if !(60.0..=150.0).contains(&f) {
            continue;
        }
        let pl = db_to_power(rl.db[i]);
        let pr = db_to_power(rr.db[i]);
        let pb = db_to_power(rb.db[i]);
        let incoh = 0.5 * (pl + pr);
        if incoh > 1e-30 && pb.is_finite() {
            let db = (10.0 * (pb / incoh).max(1e-30).log10()).clamp(-30.0, 6.0);
            gains.push(db);
        }
    }
    if gains.is_empty() {
        return None;
    }
    gains.sort_by(f64::total_cmp);
    let worst = gains[0];
    let median = gains[gains.len() / 2];
    Some((median, worst))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::sim::{SimBackend, SimConfig, SimState};
    use crate::audio::{Channel, Route};
    use crate::dsp::level::SplScale;
    use crate::dsp::sweep::{IrWindow, Sweep, SweepParams};
    use std::sync::{Arc, Mutex};

    #[test]
    fn loudness_matching_aligns_all_methods_within_0_05_db_and_preserves_headroom() {
        let config = SimConfig::default();
        let state = Arc::new(Mutex::new(SimState::default()));
        let backend = SimBackend::new(config.clone(), state);
        let sweep = Sweep::new(SweepParams::default());
        let cal = config.calibration();
        let scale = SplScale::from_sens_factor(config.sens_factor);
        let sig: Arc<[f32]> = sweep.samples_f32().into();
        let make_src = |ch| {
            crate::audio::Source::new(
                crate::audio::Program::Once {
                    signal: Arc::clone(&sig),
                    pre: 24_000,
                    post: 72_000,
                },
                ch,
            )
        };
        let analyses = [
            vec![
                SweepAnalysis::analyze(
                    &sweep,
                    &backend.render_offline(make_src(Channel::Left), Route::Hardware),
                    IrWindow::default(),
                )
                .expect("left"),
            ],
            vec![
                SweepAnalysis::analyze(
                    &sweep,
                    &backend.render_offline(make_src(Channel::Right), Route::Hardware),
                    IrWindow::default(),
                )
                .expect("right"),
            ],
        ];
        let resp = [
            crate::analysis::responses(&analyses[0], &cal, scale, sweep.params().peak_dbfs),
            crate::analysis::responses(&analyses[1], &cal, scale, sweep.params().peak_dbfs),
        ];
        let opts = DesignOptions::default();
        let all = design_all_loudness_matched(&DesignContext {
            responses: [&resp[0], &resp[1]],
            analyses: [&analyses[0], &analyses[1]],
            options: &opts,
        });
        assert_eq!(all.len(), CorrectionMethod::ALL.len());

        let freqs = grid();
        let mut mids = Vec::new();
        for (m, d) in &all {
            let tl = d.eq.total_response_db(0, &freqs);
            let tr = d.eq.total_response_db(1, &freqs);
            let peak = tl
                .iter()
                .chain(&tr)
                .copied()
                .fold(f64::NEG_INFINITY, f64::max);
            assert!(
                peak <= -0.95,
                "{m}: digital peak {peak:.2} dBFS exceeds -1 dBFS headroom"
            );
            let mut sum = 0.0;
            let mut n = 0usize;
            for (i, &f) in freqs.iter().enumerate() {
                if (300.0..=3_000.0).contains(&f) {
                    sum += db_to_power(resp[0].fit.at(f) + tl[i])
                        + db_to_power(resp[1].fit.at(f) + tr[i]);
                    n += 1;
                }
            }
            mids.push(10.0 * (sum / n as f64).log10());
        }
        let spread = mids.iter().copied().fold(f64::NEG_INFINITY, f64::max)
            - mids.iter().copied().fold(f64::INFINITY, f64::min);
        assert!(
            spread < 0.05,
            "loudness spread across methods was {spread:.3} dB: {mids:?}"
        );
    }

    #[test]
    fn format_decay_pair_replaces_zero_with_clean() {
        assert_eq!(format_decay_pair([0.0, 0.0]), "clean");
        assert_eq!(format_decay_pair([400.0, 0.0]), "400ms/clean");
        assert_eq!(format_decay_pair([0.0, 400.0]), "clean/400ms");
        assert_eq!(format_decay_pair([400.0, 169.0]), "400/169ms");
    }

    #[test]
    fn pick_winners_selects_best_overall_and_best_zero_latency() {
        let make =
            |label: &str, measured: bool, peak: f64, bass: f64, ph: f64, lat: f64| MethodScore {
                label: label.into(),
                method: None,
                measured,
                rms_target_db: [2.0, 2.0],
                bass_rms_db: [bass, bass],
                worst_peak_db: [peak, peak],
                pred_match_db: measured.then_some([0.8, 0.8]),
                bass_decay_ms: [0.0, 0.0],
                lr_bass_phase_deg: ph,
                mono_lr_db: None,
                latency_ms: lat,
                detail: String::new(),
            };
        let scores = vec![
            make("Balanced PEQ", true, 6.0, 4.5, 50.0, 0.0),
            make("High-Res FIR", true, 2.0, 3.0, 35.0, 0.0),
            make("Mixed-phase FIR", true, 2.0, 3.0, 18.0, 42.7),
        ];
        assert_eq!(pick_winners(&scores), (Some(2), Some(1)));
        // Before verification, recommendation prefers the best 0 ms method over 43 ms FIR.
        let predicted = vec![
            make("Balanced PEQ", false, 6.0, 4.5, 0.0, 0.0),
            make("High-Res FIR", false, 2.0, 3.0, 0.0, 0.0),
            make("Mixed-phase FIR", false, 1.8, 2.8, 0.0, 42.7),
        ];
        let (rec_idx, rec_text) = recommendation(&predicted).expect("recommendation");
        assert_eq!(rec_idx, 1, "{rec_text}");
        assert!(rec_text.contains("0 ms"), "{rec_text}");
    }

    #[test]
    fn mono_lr_summation_measures_3db_coherent_gain_and_detects_cancellation() {
        let mut config = SimConfig::default();
        // Identical symmetric speakers with identical arrival time -> coherent +3.01 dB sum.
        config.rooms[1] = config.rooms[0].clone();
        let state = Arc::new(Mutex::new(SimState::default()));
        let backend = SimBackend::new(config, Arc::clone(&state));
        let sweep = Sweep::new(SweepParams::default());
        let sig: Arc<[f32]> = sweep.samples_f32().into();
        let make = |src| {
            let rec = backend.render_offline(src, Route::Hardware);
            SweepAnalysis::analyze(&sweep, &rec, IrWindow::default()).expect("sweep")
        };
        let prog = || crate::audio::Program::Once {
            signal: Arc::clone(&sig),
            pre: 12_000,
            post: 72_000,
        };
        let al = make(crate::audio::Source::new(prog(), Channel::Left));
        let ar = make(crate::audio::Source::new(prog(), Channel::Right));
        let ab = make(crate::audio::Source::both(prog()));
        let (med, worst) = mono_lr_summation_db(&al, &ar, &ab).expect("mono L+R");
        assert!(
            (med - 3.01).abs() < 0.25 && worst > 2.0,
            "identical in-phase speakers should sum to ~+3.0 dB, got med={med:+.2}, min={worst:+.2}"
        );

        // Now add a 90 Hz 2nd-order all-pass on Right via EQ -> 180° cancellation around 90 Hz!
        state.lock().expect("lock").eq = Some(crate::eq::EqSet {
            preamp_db: 0.0,
            trim_db: [0.0, 0.0],
            channels: [Vec::new(), vec![crate::eq::Filter::all_pass(90.0, 1.0)]],
            fir: None,
        });
        let make_eq = |src| {
            let rec = backend.render_offline(src, Route::ThroughEq);
            SweepAnalysis::analyze(&sweep, &rec, IrWindow::default()).expect("eq sweep")
        };
        let vl = make_eq(crate::audio::Source::new(prog(), Channel::Left));
        let vr = make_eq(crate::audio::Source::new(prog(), Channel::Right));
        let vb = make_eq(crate::audio::Source::both(prog()));
        let (med_c, worst_c) = mono_lr_summation_db(&vl, &vr, &vb).expect("cancelled L+R");
        assert!(
            worst_c < -6.0 && med_c < med - 1.5,
            "180° bass phase mismatch must show real cancellation, got med={med_c:+.2}, min={worst_c:+.2}"
        );
    }
}
