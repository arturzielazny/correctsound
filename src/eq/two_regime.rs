//! Two-regime parametric correction:
//!
//! 1. **Shared speaker-tonality stage** (`≥ 450 Hz`): fits one optional high-shelf plus broad
//!    peaking bells to the shared L+R FDW direct-sound target so both speakers receive identical
//!    tonal correction.
//! 2. **Independent modal-bass & lower-mid stage** (`25–800 Hz`): fits sharp cuts (`Q ≤ 20` below
//!    `300 Hz`, `Q ≤ 3` above) and gentle broad boosts (`≤ +3 dB`) per channel using damped
//!    Levenberg-Marquardt with a joint multi-position peak guard, blending seamlessly into the
//!    shared treble stage across `450–800 Hz`.
//! 3. **Zero-latency mono-bass all-pass alignment** (`60–150 Hz`, guarded over `150–450 Hz`): when
//!    Left and Right have a spatially coherent phase mismatch > 35°, optionally places one
//!    2nd-order all-pass biquad to improve L+R summed bass without harming lower-midrange phase
//!    coherence or adding look-ahead latency.

use std::f64::consts::TAU;

use realfft::num_complex::Complex;

use super::fit::{ChannelDesign, Design};
use super::ideal::{
    IDEAL_MAX_BOOST_DB, IDEAL_MAX_CUT_DB, IdealTarget, SHARED_TREBLE_HI_HZ, SHARED_TREBLE_LO_HZ,
    raised_cosine,
};
use super::method::DesignContext;
use super::target::Target;
use super::{EqSet, Filter, FilterKind, response_db};
use crate::dsp::SAMPLE_RATE;
use crate::dsp::phase::wrap_pi;
use crate::dsp::spectrum::Response;
use crate::dsp::sweep::{SweepAnalysis, lr_delay_samples};

/// Maximum filters per channel in automatic mode for two-regime PEQ.
const DEFAULT_MAX_FILTERS: usize = 16;
/// Maximum broad bells in the shared speaker-tonality stage (in addition to 1 optional shelf).
const MAX_SHARED_BELLS: usize = 4;
/// Maximum bass cut Q below 300 Hz.
const BASS_Q_MAX: f64 = 20.0;
/// Maximum mid/upper-bass Q (300–5000 Hz).
const MID_Q_MAX: f64 = 3.0;
/// Maximum treble Q (≥ 5000 Hz).
const TREBLE_Q_MAX: f64 = 2.0;
/// Maximum Q for any positive boost.
const BOOST_Q_MAX: f64 = 2.0;

/// Extra digital headroom (dB) reserved on channels carrying a dispersive 2nd-order [`FilterKind::AllPass`]
/// band (0 dB steady-state magnitude, but ~1 dB transient crest expansion on brickwall-limited audio).
pub const ALLPASS_HEADROOM_DB: f64 = 1.0;

/// Designs a two-regime parametric EQ from `ctx`.
#[must_use]
pub fn design(ctx: &DesignContext<'_>) -> Design {
    let ideal = IdealTarget::build(ctx);
    let freqs = &ideal.freqs;
    let max_total = ctx.options.max_filters.unwrap_or(DEFAULT_MAX_FILTERS);
    // Reserve one slot when budget ≥ 8 so magnitude bands cannot starve the mono-bass all-pass.
    let mag_budget = if max_total >= 8 {
        max_total - 1
    } else {
        max_total
    };

    // Keep full 1/96-oct resolution below 350 Hz so narrow Q ≤ 20 room-mode crests on odd grid
    // indices are never straddled, and subsample every 4th point (1/24 oct) above 350 Hz with a
    // 4× per-point log-frequency interval weight so per-octave energy weighting stays uniform.
    let fit_idx: Vec<usize> = freqs
        .iter()
        .enumerate()
        .filter(|&(i, &f)| (20.0..=20_000.0).contains(&f) && (f < 350.0 || i % 4 == 0))
        .map(|(i, _)| i)
        .collect();
    let fit_freqs: Vec<f64> = fit_idx.iter().map(|&i| freqs[i]).collect();
    let step_scale: Vec<f64> = fit_freqs
        .iter()
        .map(|&f| if f < 350.0 { 1.0 } else { 4.0 })
        .collect();

    // 1. Fit shared speaker tonality (>= 450 Hz, ramping smoothly to full weight at 800 Hz to
    //    match IdealTarget's per-channel -> shared crossover) to the average L+R ideal target.
    let shared_max = max_total.min(MAX_SHARED_BELLS + 1);
    let shared_high_hz = ideal.targets[0].high_hz.min(ideal.targets[1].high_hz);
    let shared_target_hi: Vec<f64> = fit_idx
        .iter()
        .map(|&i| 0.5 * (ideal.gain_db[0][i] + ideal.gain_db[1][i]))
        .collect();
    let shared_weights_hi: Vec<f64> = fit_idx
        .iter()
        .enumerate()
        .map(|(k, &i)| {
            let f = fit_freqs[k];
            if f >= SHARED_TREBLE_LO_HZ && f <= shared_high_hz {
                let w_shared = raised_cosine(f, SHARED_TREBLE_LO_HZ, SHARED_TREBLE_HI_HZ);
                0.5 * (ideal.weight[0][i] + ideal.weight[1][i]) * w_shared
            } else {
                0.0
            }
        })
        .collect();
    let shared_treble = fit_shared_treble(
        &fit_freqs,
        &shared_target_hi,
        &shared_weights_hi,
        shared_high_hz,
        shared_max,
    );

    // 2. Fit each channel's independent bass + joint refinement in parallel.
    let per_channel = crate::background::map(vec![0usize, 1usize], |c| {
        let target_g: Vec<f64> = fit_idx.iter().map(|&i| ideal.gain_db[c][i]).collect();
        let weights: Vec<f64> = fit_idx
            .iter()
            .zip(&step_scale)
            .map(|(&i, &sc)| ideal.weight[c][i] * sc)
            .collect();
        let pos_errs: Vec<Vec<f64>> = {
            let pos = if !ctx.responses[c].positions_two_regime.is_empty() {
                &ctx.responses[c].positions_two_regime
            } else {
                &ctx.responses[c].positions
            };
            pos.iter()
                .filter(|p| p.db.len() == freqs.len())
                .map(|p| {
                    let shift = ideal.targets[c].reference_db - p.mean_between(300.0, 3_000.0);
                    fit_idx
                        .iter()
                        .map(|&i| (p.db[i] + shift) - ideal.targets[c].db_at(freqs[i]))
                        .collect()
                })
                .collect()
        };
        fit_channel_bass_and_refine(
            &fit_freqs,
            &target_g,
            &weights,
            &pos_errs,
            &ideal.targets[c],
            &shared_treble,
            mag_budget,
        )
    });
    let [mut flt_l, mut flt_r]: [Vec<Filter>; 2] = per_channel
        .try_into()
        .unwrap_or_else(|_| panic!("two channels"));

    // 3. Optional zero-latency mono-bass IIR all-pass alignment in 60–150 Hz.
    if let Some((ch, ap)) = fit_mono_bass_allpass(ctx.analyses, [&flt_l, &flt_r], max_total) {
        if ch == 0 {
            flt_l.push(ap);
            flt_l.sort_by(|a, b| a.freq.total_cmp(&b.freq));
        } else {
            flt_r.push(ap);
            flt_r.sort_by(|a, b| a.freq.total_cmp(&b.freq));
        }
    }

    let filters = [flt_l, flt_r];
    let eq_curves: [Vec<f64>; 2] = [0, 1].map(|c| response_db(&filters[c], freqs));
    let max_gain = (0..2)
        .flat_map(|c| {
            let ap_margin = if filters[c].iter().any(|f| f.kind == FilterKind::AllPass) {
                ALLPASS_HEADROOM_DB
            } else {
                0.0
            };
            eq_curves[c]
                .iter()
                .map(move |v| v + ideal.trim_db[c] + ap_margin)
        })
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
            filters: filters[c].clone(),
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
            channels: filters,
            fir: None,
        },
        options: *ctx.options,
        imbalance_db: ideal.imbalance_db,
    }
}

/// Fits 1 optional high-shelf + broad peaking bells to the shared treble target (`≥ 450 Hz`).
fn fit_shared_treble(
    freqs: &[f64],
    target_g: &[f64],
    weights: &[f64],
    high_hz: f64,
    max_bands: usize,
) -> Vec<Filter> {
    if max_bands == 0 || high_hz < SHARED_TREBLE_LO_HZ {
        return Vec::new();
    }
    let mut filters: Vec<Filter> = Vec::new();

    // Seed a HighShelf if the upper treble (> 3.5 kHz) has a sustained offset > 1.5 dB.
    let hi_vals: Vec<f64> = freqs
        .iter()
        .zip(target_g)
        .zip(weights)
        .filter(|&((&f, _), &w)| f >= 3_500.0 && f <= high_hz && w > 0.0)
        .map(|((_, &g), _)| g)
        .collect();
    if !hi_vals.is_empty() {
        let hi_mean = hi_vals.iter().sum::<f64>() / hi_vals.len() as f64;
        if hi_mean.abs() >= 1.5 {
            let corner = (high_hz * 0.35).clamp(2_000.0, 7_500.0);
            filters.push(Filter::high_shelf(
                corner,
                hi_mean.clamp(-IDEAL_MAX_CUT_DB, IDEAL_MAX_BOOST_DB),
                0.71,
            ));
            lm_refine(
                freqs,
                target_g,
                weights,
                &[],
                None,
                &mut filters,
                0,
                SHARED_TREBLE_LO_HZ,
                high_hz,
                18,
            );
        }
    }

    // Add broad bells for any remaining treble features > 1.2 dB.
    while filters.len() < max_bands {
        let cur = response_db(&filters, freqs);
        let best = freqs
            .iter()
            .enumerate()
            .filter(|&(i, &f)| f >= SHARED_TREBLE_LO_HZ && f <= high_hz && weights[i] > 0.0)
            .map(|(i, _)| (i, target_g[i] - cur[i]))
            .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()));
        let Some((idx, resid)) = best else { break };
        if resid.abs() < 1.2 {
            break;
        }
        let f0 = freqs[idx];
        let q0 = if resid > 0.0 {
            1.2
        } else if f0 >= 5_000.0 {
            1.5
        } else {
            2.2
        };
        filters.push(Filter::peaking(
            f0,
            resid.clamp(-IDEAL_MAX_CUT_DB, IDEAL_MAX_BOOST_DB),
            q0,
        ));
        lm_refine(
            freqs,
            target_g,
            weights,
            &[],
            None,
            &mut filters,
            0,
            SHARED_TREBLE_LO_HZ,
            high_hz,
            15,
        );
    }

    merge_bass_duplicates(&mut filters, 0);
    if !filters.is_empty() {
        lm_refine(
            freqs,
            target_g,
            weights,
            &[],
            None,
            &mut filters,
            0,
            SHARED_TREBLE_LO_HZ,
            high_hz,
            15,
        );
    }
    filters.retain(|f| f.gain.abs() >= 0.5);
    for f in &mut filters {
        *f = f.rounded();
        clamp_filter(f, SHARED_TREBLE_LO_HZ, high_hz, None);
        *f = f.rounded();
    }
    filters.retain(|f| f.gain.abs() >= 0.5);
    filters
}

/// Keeps `shared_treble` fixed and fits independent modal-bass & lower-midrange filters up to
/// [`SHARED_TREBLE_HI_HZ`] (`800 Hz`) with joint Levenberg-Marquardt refinement and a
/// multi-position peak guard.
fn fit_channel_bass_and_refine(
    freqs: &[f64],
    target_g: &[f64],
    weights: &[f64],
    pos_errs: &[Vec<f64>],
    target: &Target,
    shared_treble: &[Filter],
    max_total: usize,
) -> Vec<Filter> {
    let mut filters = shared_treble.to_vec();
    let fixed_prefix = filters.len();
    let bass_lo = target.cut_floor_hz();
    let bass_hi = SHARED_TREBLE_HI_HZ.min(target.high_hz);

    // Only keep points in the channel's active range for the bass objective.
    let active_weights: Vec<f64> = freqs
        .iter()
        .zip(weights)
        .map(|(&f, &w)| {
            if target.in_range(f) || target.cut_only(f) {
                w
            } else {
                0.15
            }
        })
        .collect();

    while filters.len() < max_total {
        let cur = response_db(&filters, freqs);
        // Find largest weighted eligible residual in the modal bass band (bias cuts 1.6x over boosts).
        let best = freqs
            .iter()
            .enumerate()
            .filter(|&(_, &f)| f >= bass_lo && f <= bass_hi)
            .filter_map(|(i, &f)| {
                let r = target_g[i] - cur[i];
                if r > 0.0 && f < target.low_hz * 1.5 {
                    return None;
                }
                let threshold = if r < 0.0 { 1.1 } else { 1.6 };
                if r.abs() < threshold {
                    return None;
                }
                let score = if r < 0.0 { -r * 1.6 } else { r } * active_weights[i];
                Some((i, r, score))
            })
            .max_by(|a, b| a.2.total_cmp(&b.2));
        let Some((idx, resid, _)) = best else { break };
        let f0 = freqs[idx];
        // Estimate half-amplitude width around `idx` to seed Q cleanly.
        let half = resid.abs() * 0.5;
        let mut lo = idx;
        while lo > 0
            && (target_g[lo - 1] - cur[lo - 1]).signum() == resid.signum()
            && (target_g[lo - 1] - cur[lo - 1]).abs() >= half
        {
            lo -= 1;
        }
        let mut hi = idx;
        while hi + 1 < freqs.len()
            && (target_g[hi + 1] - cur[hi + 1]).signum() == resid.signum()
            && (target_g[hi + 1] - cur[hi + 1]).abs() >= half
        {
            hi += 1;
        }
        let oct = (freqs[hi] / freqs[lo].max(1.0)).log2().max(1.0 / 32.0);
        let b = 2f64.powf(oct);
        let mut q0 = b.sqrt() / (b - 1.0);
        let mut g0 = resid;
        if g0 > 0.0 {
            q0 = q0.clamp(0.5, BOOST_Q_MAX);
            g0 = g0.min(IDEAL_MAX_BOOST_DB);
        } else {
            q0 = q0.clamp(0.7, if f0 < 300.0 { BASS_Q_MAX } else { MID_Q_MAX });
            g0 = g0.max(-IDEAL_MAX_CUT_DB);
        }
        filters.push(Filter::peaking(f0, g0, q0));
        lm_refine(
            freqs,
            target_g,
            &active_weights,
            pos_errs,
            Some(target),
            &mut filters,
            fixed_prefix,
            bass_lo,
            bass_hi,
            14,
        );
    }

    // Merge any bass peaking filters that converged onto the same spot before final polish.
    merge_bass_duplicates(&mut filters, fixed_prefix);

    // Final polish of the bass filters (keeping the shared treble prefix locked).
    if filters.len() > fixed_prefix {
        lm_refine(
            freqs,
            target_g,
            &active_weights,
            pos_errs,
            Some(target),
            &mut filters,
            fixed_prefix,
            bass_lo,
            bass_hi,
            25,
        );
    }

    // Drop negligible bands, round, clamp, and sort by frequency.
    filters.retain(|f| f.gain.abs() >= 0.5);
    for (idx, f) in filters.iter_mut().enumerate() {
        *f = f.rounded();
        if idx >= fixed_prefix {
            clamp_filter(f, bass_lo, bass_hi, Some(target));
            *f = f.rounded();
        }
    }
    filters.retain(|f| f.gain.abs() >= 0.5);
    filters.sort_by(|a, b| a.freq.total_cmp(&b.freq));
    filters
}

/// Merges adjacent same-sign bass peaking filters that converged onto the same frequency and Q,
/// provided their combined gain fits within `[-IDEAL_MAX_CUT_DB, IDEAL_MAX_BOOST_DB]`.
fn merge_bass_duplicates(filters: &mut Vec<Filter>, fixed_prefix: usize) {
    let mut i = fixed_prefix;
    while i < filters.len() {
        let mut j = i + 1;
        while j < filters.len() {
            let (a, b) = (filters[i], filters[j]);
            let summed = a.gain + b.gain;
            if a.kind == FilterKind::Peaking
                && b.kind == FilterKind::Peaking
                && a.gain.signum() == b.gain.signum()
                && (-IDEAL_MAX_CUT_DB..=IDEAL_MAX_BOOST_DB).contains(&summed)
                && (a.freq / b.freq).log2().abs() < 1.0 / 24.0
                && (a.q / b.q - 1.0).abs() < 0.15
            {
                filters[i].gain = summed;
                filters[i].freq = (a.freq * b.freq).sqrt();
                filters[i].q = 0.5 * (a.q + b.q);
                filters.remove(j);
            } else {
                j += 1;
            }
        }
        i += 1;
    }
}

/// Damped Levenberg-Marquardt joint optimization over `(log2 f, gain, log2 Q)` for
/// `filters[fixed_prefix..]`.
#[expect(clippy::too_many_arguments)]
fn lm_refine(
    freqs: &[f64],
    target_g: &[f64],
    weights: &[f64],
    pos_errs: &[Vec<f64>],
    target_bounds: Option<&Target>,
    filters: &mut [Filter],
    fixed_prefix: usize,
    lo_hz: f64,
    hi_hz: f64,
    max_iters: usize,
) {
    let active = filters.len().saturating_sub(fixed_prefix);
    if active == 0 {
        return;
    }
    let n_params = active * 3;
    let mut lambda = 1e-2_f64;

    let mut cur_eq = response_db(filters, freqs);
    let mut cur_res = residuals(&cur_eq, target_g, weights, pos_errs);
    let n_res = cur_res.len();
    let mut cur_cost: f64 = cur_res.iter().map(|r| r * r).sum();

    let mut jac = vec![0.0_f64; n_res * n_params];
    let mut jtj = vec![0.0_f64; n_params * n_params];
    let mut jtr = vec![0.0_f64; n_params];
    let mut trial = filters.to_vec();

    for _ in 0..max_iters {
        // Compute per-filter contribution for fast single-filter Jacobian columns.
        let mut base_curves: Vec<Vec<f64>> = filters[fixed_prefix..]
            .iter()
            .map(|f| response_db(std::slice::from_ref(f), freqs))
            .collect();

        for a in 0..active {
            let f_orig = filters[fixed_prefix + a];
            let eps = [0.005_f64, 0.05_f64, 0.01_f64]; // log2(f), dB, log2(Q)
            for p in 0..3 {
                let mut f_plus = f_orig;
                let mut f_minus = f_orig;
                match p {
                    0 => {
                        f_plus.freq *= 2f64.powf(eps[0]);
                        f_minus.freq *= 2f64.powf(-eps[0]);
                    }
                    1 => {
                        f_plus.gain += eps[1];
                        f_minus.gain -= eps[1];
                    }
                    _ => {
                        f_plus.q *= 2f64.powf(eps[2]);
                        f_minus.q *= 2f64.powf(-eps[2]);
                    }
                }
                clamp_filter(&mut f_plus, lo_hz, hi_hz, target_bounds);
                clamp_filter(&mut f_minus, lo_hz, hi_hz, target_bounds);
                let actual_step = match p {
                    0 => (f_plus.freq / f_minus.freq).log2(),
                    1 => f_plus.gain - f_minus.gain,
                    _ => (f_plus.q / f_minus.q).log2(),
                };
                let col = a * 3 + p;
                if actual_step.abs() < 1e-6 {
                    for i in 0..n_res {
                        jac[i * n_params + col] = 0.0;
                    }
                    continue;
                }
                let res_plus = if f_plus == f_orig {
                    None
                } else {
                    let plus_curve = response_db(std::slice::from_ref(&f_plus), freqs);
                    let plus_eq: Vec<f64> = cur_eq
                        .iter()
                        .zip(&base_curves[a])
                        .zip(&plus_curve)
                        .map(|((&tot, &old), &new)| tot - old + new)
                        .collect();
                    Some(residuals(&plus_eq, target_g, weights, pos_errs))
                };
                let res_minus = if f_minus == f_orig {
                    None
                } else {
                    let minus_curve = response_db(std::slice::from_ref(&f_minus), freqs);
                    let minus_eq: Vec<f64> = cur_eq
                        .iter()
                        .zip(&base_curves[a])
                        .zip(&minus_curve)
                        .map(|((&tot, &old), &new)| tot - old + new)
                        .collect();
                    Some(residuals(&minus_eq, target_g, weights, pos_errs))
                };
                let rp = res_plus.as_deref().unwrap_or(&cur_res);
                let rm = res_minus.as_deref().unwrap_or(&cur_res);
                let inv = 1.0 / actual_step;
                for i in 0..n_res {
                    jac[i * n_params + col] = (rp[i] - rm[i]) * inv;
                }
            }
        }
        // Release base_curves before solving.
        base_curves.clear();

        // Assemble J^T J and -J^T r.
        jtj.fill(0.0);
        jtr.fill(0.0);
        for i in 0..n_res {
            let row = &jac[i * n_params..(i + 1) * n_params];
            let ri = cur_res[i];
            for c1 in 0..n_params {
                let v1 = row[c1];
                if v1 == 0.0 {
                    continue;
                }
                jtr[c1] -= v1 * ri;
                for c2 in c1..n_params {
                    jtj[c1 * n_params + c2] += v1 * row[c2];
                }
            }
        }
        for c1 in 0..n_params {
            for c2 in 0..c1 {
                jtj[c1 * n_params + c2] = jtj[c2 * n_params + c1];
            }
            let diag = jtj[c1 * n_params + c1];
            jtj[c1 * n_params + c1] = diag + lambda * (diag.max(1e-3));
        }

        let Some(delta) = solve_linear(&jtj, &jtr, n_params) else {
            lambda *= 10.0;
            continue;
        };

        trial.copy_from_slice(filters);
        for a in 0..active {
            let f = &mut trial[fixed_prefix + a];
            let df = delta[a * 3].clamp(-0.35, 0.35);
            let dg = delta[a * 3 + 1].clamp(-6.0, 6.0);
            let dq = delta[a * 3 + 2].clamp(-0.5, 0.5);
            f.freq *= 2f64.powf(df);
            f.gain += dg;
            f.q *= 2f64.powf(dq);
            clamp_filter(f, lo_hz, hi_hz, target_bounds);
        }

        let trial_eq = response_db(&trial, freqs);
        let trial_res = residuals(&trial_eq, target_g, weights, pos_errs);
        let trial_cost: f64 = trial_res.iter().map(|r| r * r).sum();
        if trial_cost < cur_cost {
            let rel = (cur_cost - trial_cost) / cur_cost.max(1e-12);
            filters.copy_from_slice(&trial);
            cur_eq = trial_eq;
            cur_res = trial_res;
            cur_cost = trial_cost;
            lambda = (lambda * 0.35).max(1e-5);
            if rel < 1e-4 {
                break;
            }
        } else {
            lambda *= 4.0;
            if lambda > 1e6 {
                break;
            }
        }
    }
}

/// Weighted residuals separated into independent squared terms:
/// 1. target-matching error (1 row per frequency),
/// 2. continuous multi-position excess-peak guard when `pos_errs` is non-empty (1 row per frequency),
/// 3. combined boost-cap penalty above [`IDEAL_MAX_BOOST_DB`] (1 row per frequency).
///
/// Keeping guard and cap penalties in their own rows ensures they always add non-negative cost
/// and never cancel a negative target-matching residual.
fn residuals(eq: &[f64], target_g: &[f64], weights: &[f64], pos_errs: &[Vec<f64>]) -> Vec<f64> {
    let n = eq.len();
    let rows = n * if pos_errs.is_empty() { 2 } else { 3 };
    let mut out = Vec::with_capacity(rows);

    // 1. Target-matching residuals.
    for i in 0..n {
        let mut r = (eq[i] - target_g[i]) * weights[i].sqrt();
        // Penalise under-cutting peaks slightly more than small dips.
        if eq[i] > target_g[i] && target_g[i] < 0.0 {
            r *= 1.35;
        }
        out.push(r);
    }

    // 2. Continuous multi-position peak guard: penalise only the *additional* excursion above
    //    +2.0 dB created by positive EQ boost, so the term is 0 at eq <= 0 and continuous at 0.
    if !pos_errs.is_empty() {
        for (i, &g) in eq.iter().enumerate() {
            let worst_raw = pos_errs
                .iter()
                .map(|pe| pe[i] - 2.0)
                .fold(0.0_f64, f64::max);
            let worst_new = pos_errs
                .iter()
                .map(|pe| pe[i] + g - 2.0)
                .fold(0.0_f64, f64::max);
            out.push((worst_new - worst_raw).max(0.0) * 1.5);
        }
    }

    // 3. Combined boost-cap penalty above IDEAL_MAX_BOOST_DB.
    for &g in eq {
        out.push((g - IDEAL_MAX_BOOST_DB).max(0.0) * 15.0);
    }

    out
}

fn clamp_filter(f: &mut Filter, lo_hz: f64, hi_hz: f64, target: Option<&Target>) {
    f.freq = f.freq.clamp(lo_hz, hi_hz.max(lo_hz));
    f.gain = f.gain.clamp(-IDEAL_MAX_CUT_DB, IDEAL_MAX_BOOST_DB);
    match f.kind {
        FilterKind::HighShelf | FilterKind::LowShelf => {
            if f.kind == FilterKind::HighShelf && hi_hz >= SHARED_TREBLE_HI_HZ {
                let shelf_lo = lo_hz.max(SHARED_TREBLE_HI_HZ);
                f.freq = f.freq.clamp(shelf_lo, hi_hz.max(shelf_lo));
            }
            f.q = f.q.clamp(0.45, 1.1);
        }
        FilterKind::AllPass => {
            f.gain = 0.0;
            f.q = f.q.clamp(0.4, 2.5);
        }
        FilterKind::Peaking => {
            let mut q_max = if f.freq < 300.0 {
                BASS_Q_MAX
            } else if f.freq < 5_000.0 {
                MID_Q_MAX
            } else {
                TREBLE_Q_MAX
            };
            if f.gain > 0.0 {
                q_max = q_max.min(BOOST_Q_MAX);
                if let Some(t) = target {
                    let boost_lo = t.low_hz * 1.5;
                    if boost_lo > hi_hz {
                        f.gain = 0.0;
                    } else {
                        f.freq = f.freq.clamp(boost_lo, hi_hz);
                    }
                }
            }
            f.q = f.q.clamp(0.5, q_max);
        }
    }
}

/// Solves a small symmetric positive-definite system `A x = b` via Gaussian elimination with
/// partial pivoting.
fn solve_linear(a: &[f64], b: &[f64], n: usize) -> Option<Vec<f64>> {
    let mut m = vec![0.0; n * (n + 1)];
    for r in 0..n {
        m[r * (n + 1)..r * (n + 1) + n].copy_from_slice(&a[r * n..(r + 1) * n]);
        m[r * (n + 1) + n] = b[r];
    }
    for col in 0..n {
        let mut pivot = col;
        let mut best = m[col * (n + 1) + col].abs();
        for r in (col + 1)..n {
            let v = m[r * (n + 1) + col].abs();
            if v > best {
                best = v;
                pivot = r;
            }
        }
        if best < 1e-12 || !best.is_finite() {
            return None;
        }
        if pivot != col {
            for c in col..=n {
                m.swap(col * (n + 1) + c, pivot * (n + 1) + c);
            }
        }
        let diag = m[col * (n + 1) + col];
        for r in (col + 1)..n {
            let factor = m[r * (n + 1) + col] / diag;
            if factor == 0.0 {
                continue;
            }
            for c in col..=n {
                let top = m[col * (n + 1) + c];
                m[r * (n + 1) + c] -= factor * top;
            }
        }
    }
    let mut x = vec![0.0; n];
    for r in (0..n).rev() {
        let mut s = m[r * (n + 1) + n];
        for c in (r + 1)..n {
            s -= m[r * (n + 1) + c] * x[c];
        }
        x[r] = s / m[r * (n + 1) + r];
        if !x[r].is_finite() {
            return None;
        }
    }
    Some(x)
}

/// Checks post-EQ Left vs Right FDW phase mismatch in `60–150 Hz` and, if spatially coherent
/// and large (> 35° median), fits one zero-latency 2nd-order all-pass biquad on whichever
/// channel improves mono bass summation the most.
///
/// Single-channel sweeps reference each speaker to its own direct-sound peak (assuming equal
/// direct-sound arrival time at a centred seat); paired per-position differences preserve
/// physical polarity via [`crate::dsp::phase::PhaseAnalysis::signed_fdw_phase_rad`].
fn fit_mono_bass_allpass(
    analyses: [&[SweepAnalysis]; 2],
    filters: [&[Filter]; 2],
    max_total: usize,
) -> Option<(usize, Filter)> {
    let pairs = analyses[0].len().min(analyses[1].len());
    if pairs == 0 {
        return None;
    }
    let freqs = crate::dsp::spectrum::grid();
    let n = freqs.len();
    if analyses[0][..pairs]
        .iter()
        .any(|a| a.phase.fdw_phase_rad.len() != n)
        || analyses[1][..pairs]
            .iter()
            .any(|a| a.phase.fdw_phase_rad.len() != n)
    {
        return None;
    }
    let rate = f64::from(SAMPLE_RATE);

    // Evaluate post-PEQ phase shift of each channel's fitted biquads.
    let eq_phase = |c: usize, f: f64| -> f64 {
        let mut h = Complex::new(1.0, 0.0);
        for flt in filters[c] {
            h *= flt.biquad().response(rate, f);
        }
        h.arg()
    };

    // Collect frequencies in 60..150 Hz where the paired L−R phase difference is spatially
    // coherent, plus a 150..450 Hz lower-midrange guard band so a one-sided 2nd-order all-pass
    // never trades bass alignment for destructive vocal/upper-bass mono cancellation or stereo
    // phantom-center shift above 150 Hz.
    let mut band_f = Vec::new();
    let mut band_diff = Vec::new();
    let mut guard_f = Vec::new();
    let mut guard_diff = Vec::new();
    for (i, &f) in freqs.iter().enumerate() {
        if !(60.0..=450.0).contains(&f) {
            continue;
        }
        let (mean_diff, coh) =
            circular_mean_lr_diff(&analyses[0][..pairs], &analyses[1][..pairs], i, f, rate);
        let eq_diff = eq_phase(0, f) - eq_phase(1, f);
        let post_diff = wrap_pi(mean_diff + eq_diff);
        if f <= 150.0 {
            if coh >= 0.80 {
                band_f.push(f);
                band_diff.push(post_diff);
            }
        } else if coh >= 0.70 {
            guard_f.push(f);
            guard_diff.push(post_diff);
        }
    }
    if band_f.len() < 8 {
        return None;
    }

    let baseline = median_abs_deg(&band_diff);
    if baseline < 35.0 {
        return None;
    }
    let guard_baseline = (!guard_diff.is_empty()).then(|| median_abs_deg(&guard_diff));

    let mut best: Option<(f64, f64, usize, Filter)> = None;
    for (ch, ch_filters) in filters.iter().enumerate() {
        if ch_filters.len() >= max_total {
            continue;
        }
        let sign = if ch == 0 { 1.0 } else { -1.0 };
        for fc_step in 0..20 {
            let fc = 50.0 * (135.0 / 50.0_f64).powf(f64::from(fc_step) / 19.0);
            for &q in &[0.75, 1.0, 1.4, 2.0] {
                let ap = Filter::all_pass(fc, q).rounded();
                let bq = ap.biquad();
                if let Some(g_base) = guard_baseline {
                    let mut guard_after = Vec::with_capacity(guard_f.len());
                    let mut creates_cancellation = false;
                    for (&gf, &gd) in guard_f.iter().zip(&guard_diff) {
                        let nd = wrap_pi(gd + sign * bq.phase_rad(rate, gf));
                        let before_deg = gd.abs().to_degrees();
                        let after_deg = nd.abs().to_degrees();
                        // Never turn coherent L+R summation (<= 85°) into destructive mono
                        // cancellation (> 85°) in 150..450 Hz.
                        if after_deg > 85.0 && after_deg > before_deg + 10.0 {
                            creates_cancellation = true;
                            break;
                        }
                        guard_after.push(nd);
                    }
                    if creates_cancellation {
                        continue;
                    }
                    let g_med = median_abs_deg(&guard_after);
                    if g_med > g_base + 20.0 && g_med > 35.0 {
                        continue;
                    }
                    let new_diffs: Vec<f64> = band_f
                        .iter()
                        .zip(&band_diff)
                        .map(|(&f, &d)| wrap_pi(d + sign * bq.phase_rad(rate, f)))
                        .collect();
                    let bass_med = median_abs_deg(&new_diffs);
                    let objective = bass_med + 0.35 * g_med;
                    if best.is_none_or(|b| objective < b.0) {
                        best = Some((objective, bass_med, ch, ap));
                    }
                } else {
                    // Fallback when 150..450 Hz has no spatially coherent phase across seats:
                    // cap the filter's own phase injection at 250 Hz to <= 45°.
                    if bq.phase_rad(rate, 250.0).abs().to_degrees() > 45.0 {
                        continue;
                    }
                    let new_diffs: Vec<f64> = band_f
                        .iter()
                        .zip(&band_diff)
                        .map(|(&f, &d)| wrap_pi(d + sign * bq.phase_rad(rate, f)))
                        .collect();
                    let bass_med = median_abs_deg(&new_diffs);
                    if best.is_none_or(|b| bass_med < b.0) {
                        best = Some((bass_med, bass_med, ch, ap));
                    }
                }
            }
        }
    }

    best.filter(|&(_, bass_med, _, _)| baseline - bass_med >= 20.0)
        .map(|(_, _, ch, ap)| (ch, ap))
}

fn circular_mean_lr_diff(
    left: &[SweepAnalysis],
    right: &[SweepAnalysis],
    idx: usize,
    freq: f64,
    rate: f64,
) -> (f64, f64) {
    let pairs = left.len().min(right.len());
    let sum = left[..pairs]
        .iter()
        .zip(&right[..pairs])
        .map(|(l, r)| {
            let dt = lr_delay_samples(l, r).unwrap_or(0.0);
            let d = wrap_pi(
                l.phase.signed_fdw_phase_rad(idx) - r.phase.signed_fdw_phase_rad(idx)
                    + TAU * freq * dt / rate,
            );
            Complex::from_polar(1.0, d)
        })
        .sum::<Complex<f64>>();
    let mean = sum / pairs as f64;
    (mean.arg(), mean.norm())
}

fn median_abs_deg(rad: &[f64]) -> f64 {
    let mut v: Vec<f64> = rad.iter().map(|&r| r.abs().to_degrees()).collect();
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::biquad::Biquad;

    #[test]
    fn shared_treble_uses_high_shelf_for_bright_tweeter() {
        let freqs = crate::dsp::spectrum::grid();
        let rate = f64::from(SAMPLE_RATE);
        let bright = Biquad::high_shelf(rate, 4000.0, 8.0);
        let target_g: Vec<f64> = freqs
            .iter()
            .map(|&f| {
                if f >= SHARED_TREBLE_LO_HZ {
                    -bright.magnitude_db(rate, f)
                } else {
                    0.0
                }
            })
            .collect();
        let weights: Vec<f64> = freqs
            .iter()
            .map(|&f| if f >= SHARED_TREBLE_LO_HZ { 1.0 } else { 0.0 })
            .collect();
        let flt = fit_shared_treble(&freqs, &target_g, &weights, 20_000.0, 5);
        assert!(
            flt.iter()
                .any(|f| f.kind == FilterKind::HighShelf && f.gain < -5.0),
            "expected a negative HighShelf, got {flt:?}"
        );
        let got = response_db(&flt, &freqs);
        let err_rms = (freqs
            .iter()
            .zip(&target_g)
            .zip(&got)
            .filter(|&((&f, _), _)| (500.0..=18_000.0).contains(&f))
            .map(|((_, &t), &g)| (g - t).powi(2))
            .sum::<f64>()
            / 400.0)
            .sqrt();
        assert!(err_rms < 0.6, "treble fit RMS too high: {err_rms:.2} dB");
    }

    #[test]
    fn multi_position_guard_is_continuous_and_never_cancels_target_error() {
        let cost = |eq: f64, target_g: f64, pos_errs: &[Vec<f64>]| -> f64 {
            residuals(&[eq], &[target_g], &[1.0], pos_errs)
                .iter()
                .map(|r| r * r)
                .sum()
        };
        // Position already at +2.0 dB over target while mean wants +3.0 dB boost.
        // At eq = +1.0 dB, target error is -2.0 dB and guard adds +1.5; separate rows MUST
        // strictly increase total cost rather than cancelling the negative target error.
        let pos_2 = vec![vec![2.0]];
        let without_guard = cost(1.0, 3.0, &[]);
        let with_guard = cost(1.0, 3.0, &pos_2);
        assert!(
            with_guard > without_guard + 2.0,
            "guard must strictly increase cost: with={with_guard:.3}, without={without_guard:.3}"
        );

        // Position already +5.0 dB above target: cost must be continuous across eq = 0
        // (no jump when crossing from 0 to +eps).
        let pos_5 = vec![vec![5.0]];
        let at_zero = cost(0.0, 0.0, &pos_5);
        let at_eps = cost(1e-3, 0.0, &pos_5);
        assert!(at_zero.abs() < 1e-12, "cost at zero should be 0: {at_zero}");
        assert!(
            at_eps < 1e-4 && at_eps > 0.0,
            "guard jumped discontinuously at eq = 0: {at_eps}"
        );
    }

    #[test]
    fn ineligible_low_end_dip_does_not_block_higher_bass_cut() {
        let freqs = crate::dsp::spectrum::grid();
        let target = Target {
            reference_db: 75.0,
            tilt_db_per_oct: -0.5,
            low_hz: 60.0,
            high_hz: 20_000.0,
            ..Target::default()
        };
        // Large ineligible positive residual at 75 Hz (< 1.5 * 60 = 90 Hz) plus a real -6 dB
        // modal peak needing a cut at 140 Hz.
        let target_g: Vec<f64> = freqs
            .iter()
            .map(|&f| {
                let dip = 8.0 * (-((f / 75.0).log2() / 0.12).powi(2)).exp();
                let peak = -6.0 * (-((f / 140.0).log2() / 0.10).powi(2)).exp();
                dip + peak
            })
            .collect();
        let weights = vec![1.0; freqs.len()];
        let flt = fit_channel_bass_and_refine(&freqs, &target_g, &weights, &[], &target, &[], 8);
        assert!(
            flt.iter()
                .any(|f| f.gain < -3.0 && (f.freq / 140.0).log2().abs() < 0.2),
            "expected a cut near 140 Hz despite ineligible 75 Hz dip, got {flt:?}"
        );
        assert!(
            flt.iter()
                .all(|f| !(f.gain > 0.0 && f.freq < target.low_hz * 1.5 - 1e-6)),
            "must not place positive boost below 1.5 * low_hz, got {flt:?}"
        );
    }

    #[test]
    fn reserved_slot_allows_mono_bass_allpass_when_magnitude_bands_fill_budget() {
        let rate = f64::from(SAMPLE_RATE);
        let sweep = crate::dsp::sweep::Sweep::new(crate::dsp::sweep::SweepParams::default());
        let mut rec_l: Vec<f64> = vec![0.0; 12_000];
        rec_l.extend(sweep.samples_f32().iter().map(|&s| f64::from(s)));
        rec_l.resize(rec_l.len() + 24_000, 0.0);
        let mut rec_r = rec_l.clone();
        // Inject a 90 Hz all-pass phase mismatch on Right so L-R phase differs across 60-150 Hz.
        Biquad::all_pass(rate, 90.0, 1.0).process(&mut rec_r);

        let rec_l_f32: Vec<f32> = rec_l.into_iter().map(|v| v as f32).collect();
        let rec_r_f32: Vec<f32> = rec_r.into_iter().map(|v| v as f32).collect();
        let a_l =
            SweepAnalysis::analyze(&sweep, &rec_l_f32, crate::dsp::sweep::IrWindow::default())
                .expect("left");
        let a_r =
            SweepAnalysis::analyze(&sweep, &rec_r_f32, crate::dsp::sweep::IrWindow::default())
                .expect("right");

        let max_total = 16usize;
        let mag_budget = max_total - 1;
        let dummy: Vec<Filter> = (0..mag_budget)
            .map(|i| Filter::peaking(200.0 + i as f64 * 20.0, -0.5, 4.0))
            .collect();
        let chosen = fit_mono_bass_allpass([&[a_l], &[a_r]], [&dummy, &dummy], max_total);
        assert!(
            chosen.is_some(),
            "expected mono-bass all-pass to fit in the reserved slot"
        );
        let (_, ap) = chosen.expect("all-pass");
        assert_eq!(ap.kind, FilterKind::AllPass);
    }

    #[test]
    fn mono_bass_allpass_never_injects_destructive_cancellation_above_150hz() {
        let rate = f64::from(SAMPLE_RATE);
        let sweep = crate::dsp::sweep::Sweep::new(crate::dsp::sweep::SweepParams::default());
        let mut rec_l: Vec<f64> = vec![0.0; 12_000];
        rec_l.extend(sweep.samples_f32().iter().map(|&s| f64::from(s)));
        rec_l.resize(rec_l.len() + 24_000, 0.0);
        let mut rec_r = rec_l.clone();
        // Localised asymmetric room-mode phase twist near 130 Hz while >= 170 Hz stays aligned:
        // applying a sharp peaking resonance + inverse magnitude or high-Q allpass at 140 Hz.
        Biquad::all_pass(rate, 145.0, 0.45).process(&mut rec_r);

        let rec_l_f32: Vec<f32> = rec_l.into_iter().map(|v| v as f32).collect();
        let rec_r_f32: Vec<f32> = rec_r.into_iter().map(|v| v as f32).collect();
        let a_l =
            SweepAnalysis::analyze(&sweep, &rec_l_f32, crate::dsp::sweep::IrWindow::default())
                .expect("left");
        let a_r =
            SweepAnalysis::analyze(&sweep, &rec_r_f32, crate::dsp::sweep::IrWindow::default())
                .expect("right");

        if let Some((ch, ap)) = fit_mono_bass_allpass(
            [std::slice::from_ref(&a_l), std::slice::from_ref(&a_r)],
            [&[], &[]],
            16,
        ) {
            assert!(
                ap.freq <= 135.0 && ap.q >= 0.75,
                "all-pass must stay inside safe bass bounds, got {ap:?}"
            );
            let sign = if ch == 0 { 1.0 } else { -1.0 };
            let bq = ap.biquad();
            let freqs = crate::dsp::spectrum::grid();
            for (i, &f) in freqs.iter().enumerate() {
                if (160.0..=450.0).contains(&f) {
                    let before = wrap_pi(
                        a_l.phase.signed_fdw_phase_rad(i) - a_r.phase.signed_fdw_phase_rad(i),
                    )
                    .abs()
                    .to_degrees();
                    let after = wrap_pi(
                        a_l.phase.signed_fdw_phase_rad(i) - a_r.phase.signed_fdw_phase_rad(i)
                            + sign * bq.phase_rad(rate, f),
                    )
                    .abs()
                    .to_degrees();
                    assert!(
                        !(after > 85.0 && after > before + 10.0),
                        "all-pass injected destructive cancellation at {f:.1} Hz: {before:.1}° -> {after:.1}°"
                    );
                }
            }
        }
    }

    #[test]
    fn asymmetric_lower_mid_bounce_is_corrected_per_channel_across_450_to_800hz() {
        let freqs = crate::dsp::spectrum::grid();
        let target = Target {
            reference_db: 75.0,
            tilt_db_per_oct: 0.0,
            low_hz: 40.0,
            high_hz: 20_000.0,
            ..Target::default()
        };
        // Left has a +6 dB desk reflection peak at 560 Hz (inside 450..800 Hz); Right is flat.
        let left_g: Vec<f64> = freqs
            .iter()
            .map(|&f| -6.0 * (-((f / 560.0).log2() / 0.14).powi(2)).exp())
            .collect();
        let right_g = vec![0.0; freqs.len()];
        let shared_g: Vec<f64> = left_g.iter().map(|&l| 0.5 * l).collect();
        let shared_w: Vec<f64> = freqs
            .iter()
            .map(|&f| {
                if f >= SHARED_TREBLE_LO_HZ {
                    raised_cosine(f, SHARED_TREBLE_LO_HZ, SHARED_TREBLE_HI_HZ)
                } else {
                    0.0
                }
            })
            .collect();
        let shared = fit_shared_treble(&freqs, &shared_g, &shared_w, 20_000.0, 5);
        let weights = vec![1.0; freqs.len()];
        let flt_l =
            fit_channel_bass_and_refine(&freqs, &left_g, &weights, &[], &target, &shared, 10);
        let flt_r =
            fit_channel_bass_and_refine(&freqs, &right_g, &weights, &[], &target, &shared, 10);
        let got_l = response_db(&flt_l, &[560.0])[0];
        let got_r = response_db(&flt_r, &[560.0])[0];
        assert!(
            got_l < -4.2,
            "expected Left 560 Hz peak cut (< -4.2 dB), got {got_l:.2} dB"
        );
        assert!(
            got_r.abs() < 1.2,
            "expected flat Right at 560 Hz not to be over-cut, got {got_r:.2} dB"
        );
    }

    #[test]
    fn lm_refine_pulls_filters_down_from_upper_gain_and_q_bounds() {
        let freqs = crate::dsp::spectrum::grid();
        let rate = f64::from(SAMPLE_RATE);
        // True needed boost is gentle (+1.4 dB, Q = 0.8 at 180 Hz), but seed starts pinned
        // directly on BOTH upper walls (`gain = +3.0 dB`, `Q = 2.0`).
        let want = Biquad::peaking(rate, 180.0, 1.4, 0.8);
        let target_g: Vec<f64> = freqs.iter().map(|&f| want.magnitude_db(rate, f)).collect();
        let weights = vec![1.0; freqs.len()];
        let target = Target {
            reference_db: 80.0,
            low_hz: 40.0,
            high_hz: 20_000.0,
            ..Target::default()
        };
        let mut flt = vec![Filter::peaking(180.0, IDEAL_MAX_BOOST_DB, BOOST_Q_MAX)];
        lm_refine(
            &freqs,
            &target_g,
            &weights,
            &[],
            Some(&target),
            &mut flt,
            0,
            25.0,
            800.0,
            25,
        );
        assert!(
            (flt[0].gain - 1.4).abs() < 0.1 && (flt[0].q - 0.8).abs() < 0.08,
            "filter stayed stuck on upper bound instead of converging to (1.4 dB, Q 0.8): {:?}",
            flt[0]
        );
    }
}
