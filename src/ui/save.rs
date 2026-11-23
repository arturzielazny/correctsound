//! Step 5's screen: writing the EQ files, applying them, verifying, and the interactive
//! multi-method Compare & Audition view.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};

use super::graphics::Graphics;
use super::plot::{self, Curve, Series};
use super::result::{both_channels_range, channel_curves, mean_diff};
use super::{ACCENT, bad, ok, panel, warn};
use crate::app::{App, BenchmarkEntry, BenchmarkState, CompareChart, InstallState, VerifyResult};
use crate::eq::compare::{MethodScore, format_decay_pair, pick_winners};

pub(super) fn save(frame: &mut Frame<'_>, area: Rect, app: &App, gfx: &mut Graphics) {
    if app.save.benchmark.is_done() {
        compare(frame, area, app, gfx);
        return;
    }
    let [info, plots] = Layout::vertical([Constraint::Length(17), Constraint::Min(6)]).areas(area);
    let s = &app.save;
    let mut lines = Vec::new();
    if let Some(e) = &s.error {
        lines.push(Line::from(bad(e)));
    }
    if let (false, Some(dir)) = (s.written.is_empty(), app.session_dir()) {
        let names: Vec<String> = s
            .written
            .iter()
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        let is_fir = app.design.as_ref().is_some_and(|d| d.eq.is_fir());
        lines.push(Line::from(ok(&format!("Saved {}", names.join(", ")))));
        lines.push(Line::from(format!("    in {}", crate::paths::tilde(&dir))));
        lines.push(Line::from(if is_fir {
            "    CorrectSound.irs is a stereo impulse response; CorrectSound.json is an EasyEffects \
             convolver preset (for manual loading, copy CorrectSound.irs into EasyEffects' irs/ \
             folder — a/p/b copy it automatically); report.txt describes the filter."
        } else {
            "    left.txt / right.txt are Equalizer APO files; CorrectSound.json is an EasyEffects \
             preset; report.txt lists the filters."
        }));
    }
    lines.push(Line::from(""));
    let host = app.eq_host_name();
    if app.can_apply() || s.applied().is_some() {
        steps(app, host, &mut lines);
    } else {
        let is_fir = app.design.as_ref().is_some_and(|d| d.eq.is_fir());
        lines.push(Line::from(
            match app.devices.as_ref().and_then(|d| d.eq_host.as_ref()) {
                Some(h) if is_fir => format!(
                    "{} is not running: copy CorrectSound.irs into its irs/ folder and load \
                     CorrectSound.json by hand.",
                    h.name
                ),
                Some(h) => format!(
                    "{} is not running: load left.txt / right.txt into its equalizer by hand, one per channel.",
                    h.name
                ),
                None if is_fir => "No EQ program to load it into here: load CorrectSound.irs into \
                                   your stereo convolver by hand."
                    .to_owned(),
                None => "No EQ program to load it into here: load left.txt / right.txt into your \
                         equalizer by hand, one per channel."
                    .to_owned(),
            },
        ));
    }
    if let Some(issue) = &app.measure.issue {
        lines.push(Line::from(bad(issue)));
    }
    frame.render_widget(
        Paragraph::new(lines)
            .block(panel("Save, try and keep"))
            .wrap(Wrap { trim: true }),
        info,
    );
    // The channels shown (Tab) side by side, on one scale.
    let shown = app.shown.channels();
    let columns = Layout::horizontal(vec![Constraint::Fill(1); shown.len()]).split(plots);
    let range = both_channels_range(app, true);
    for (&c, &area) in shown.iter().zip(columns.iter()) {
        let name = if c == 0 { "Left" } else { "Right" };
        let curves = channel_curves(app, c, true);
        plot::draw_with_range(frame, area, name, &curves, &[], range, gfx);
    }
}

/// Interactive Compare & Audition screen shown once multi-method benchmark results exist
/// (either measured live with `b` or reloaded automatically on `correctsound review`).
fn compare(frame: &mut Frame<'_>, area: Rect, app: &App, gfx: &mut Graphics) {
    let BenchmarkState::Done {
        raw,
        entries,
        cursor,
        selected,
        auditioning,
        chart,
        mono_lr_view,
        ..
    } = &app.save.benchmark
    else {
        return;
    };

    // 1 border top + 1 header + 1 raw + N methods + 1 detail + 1 status + 1 border bottom.
    let board_rows = (entries.len() as u16 + 7).min(area.height.saturating_sub(8).max(8));
    let [board_area, charts_area] =
        Layout::vertical([Constraint::Length(board_rows), Constraint::Min(8)]).areas(area);

    let scores: Vec<MethodScore> = entries.iter().map(|e| e.score.clone()).collect();
    let (best_all, best_zero) = pick_winners(&scores);
    let has_mono_lr =
        raw.mono_lr_db.is_some() || entries.iter().any(|e| e.score.mono_lr_db.is_some());

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(entries.len() + 5);
    let phase_col = if has_mono_lr {
        format!("{:<12}", "Mono L+R")
    } else {
        format!("{:<10}", "L-R ph")
    };
    lines.push(Line::from(Span::styled(
        format!(
            "      {:<15}  {:<12}  {:<12}  {:>11}  {phase_col}  {:>4}",
            "Method", "Bass flat", "Boom peak", "Decay L/R", "Lat"
        ),
        Style::default().fg(Color::Gray).bold(),
    )));

    // Row 0: Raw (no EQ) baseline.
    lines.push(leaderboard_row(
        raw,
        *cursor == 0,
        None,
        *auditioning == Some(0),
        None,
        has_mono_lr,
    ));

    // Rows 1..=N: measured correction methods.
    for (i, entry) in entries.iter().enumerate() {
        let badge = if best_all == Some(i) {
            Some(("★ best", Color::Green))
        } else if best_zero == Some(i) && best_zero != best_all {
            Some(("★ 0ms", Color::Cyan))
        } else {
            None
        };
        lines.push(leaderboard_row(
            &entry.score,
            *cursor == i + 1,
            Some(selected.get(i).copied().unwrap_or(false)),
            *auditioning == Some(i + 1),
            badge,
            has_mono_lr,
        ));
    }

    // Detail line for the highlighted row.
    let active_score = if *cursor == 0 {
        raw
    } else {
        entries.get(*cursor - 1).map_or(raw, |e| &e.score)
    };
    let pred_note = match active_score.pred_match_db {
        Some([l, r]) => format!(" · Pred {l:.1}/{r:.1} dB"),
        None => String::new(),
    };
    let mono_note = match active_score.mono_lr_db {
        Some((med, worst)) => {
            format!(
                " · Mono L+R {med:+.1} dB (min {worst:+.1}) · L-R ph {:.0}°",
                active_score.lr_bass_phase_deg
            )
        }
        None => String::new(),
    };
    lines.push(Line::from(vec![
        Span::styled(
            format!("  {}: ", active_score.label),
            Style::default().fg(ACCENT).bold(),
        ),
        Span::raw(format!(
            "RMS {:.1}/{:.1} dB · Bass {:.1}/{:.1} dB · Peak {:+.1}/{:+.1} dB{pred_note}{mono_note} · {}",
            active_score.rms_target_db[0],
            active_score.rms_target_db[1],
            active_score.bass_rms_db[0],
            active_score.bass_rms_db[1],
            active_score.worst_peak_db[0],
            active_score.worst_peak_db[1],
            active_score.detail,
        )),
    ]));

    // Status / action line.
    lines.push(compare_status_line(
        app,
        entries,
        *cursor,
        selected,
        *auditioning,
    ));

    let view_note = if *mono_lr_view {
        match chart {
            CompareChart::Response => "L+R summed mono; Tab channels, d decay",
            CompareChart::Decay => "L+R bass decay; Tab channels, d curve",
        }
    } else {
        match chart {
            CompareChart::Response => "frequency curve; d for decay",
            CompareChart::Decay => "bass decay; d for curve",
        }
    };
    let title = format!("Benchmark complete — Compare & pick ({view_note})");
    frame.render_widget(Paragraph::new(lines).block(panel(&title)), board_area);

    // Bottom pane: synced live Frequency Response OR Measured Post-EQ Decay Waterfall.
    let active_entry = (*cursor >= 1).then(|| entries.get(*cursor - 1)).flatten();
    let active_label = active_entry.map_or("Raw (no EQ)", |e| e.method.label());

    if *mono_lr_view {
        draw_compare_mono_lr(
            frame,
            charts_area,
            app,
            active_entry,
            active_label,
            *chart,
            gfx,
        );
        return;
    }

    let shown = app.shown.channels();
    let columns = Layout::horizontal(vec![Constraint::Fill(1); shown.len()]).split(charts_area);

    match chart {
        CompareChart::Response => {
            let all_curves: [Vec<Curve>; 2] =
                [0, 1].map(|c| compare_response_curves(app, c, active_entry));
            let range = plot::y_range(
                &all_curves[0]
                    .iter()
                    .chain(&all_curves[1])
                    .cloned()
                    .collect::<Vec<_>>(),
                plot::FULL,
            );
            for (&c, &col) in shown.iter().zip(columns.iter()) {
                let ch_name = if c == 0 { "Left" } else { "Right" };
                let suffix = if active_entry.is_some() {
                    " (measured)"
                } else {
                    ""
                };
                plot::draw_with_range(
                    frame,
                    col,
                    &format!("{ch_name} — {active_label}{suffix}"),
                    &all_curves[c],
                    &[],
                    range,
                    gfx,
                );
            }
        }
        CompareChart::Decay => {
            // Normalise to the currently inspected method's own L/R peak so post-EQ
            // waterfalls fill the 0..-35 dB scale cleanly rather than sitting at the floor.
            let wfs: [Option<&crate::dsp::decay::Waterfall>; 2] =
                [0, 1].map(|c| match active_entry {
                    Some(e) => Some(&e.analyses[c].waterfall),
                    None => app.measure.positions[c].first().map(|a| &a.waterfall),
                });
            let top = wfs.iter().flatten().map(|w| w.peak()).fold(0.0, f64::max);
            for (&c, &col) in shown.iter().zip(columns.iter()) {
                let ch_name = if c == 0 { "Left" } else { "Right" };
                if let Some(w) = wfs[c] {
                    let slices: Vec<Vec<f64>> = (0..w.power.len())
                        .map(|k| w.slice_db_from(k, top).db)
                        .collect();
                    let marks: Vec<f64> = w.ringing(30.0).iter().take(4).map(|r| r.hz).collect();
                    plot::draw_decay(
                        frame,
                        col,
                        &format!("{ch_name} — {active_label}: bass decay"),
                        plot::Decay {
                            times_ms: &w.times_ms,
                            freqs: &w.freqs,
                            slices: &slices,
                            marks: &marks,
                        },
                        gfx,
                    );
                }
            }
        }
    }
}

/// One color-coded row in the Compare leaderboard with 5-block quality bars (more green = better).
fn leaderboard_row(
    score: &MethodScore,
    focused: bool,
    checked: Option<bool>,
    is_live: bool,
    badge: Option<(&'static str, Color)>,
    show_mono_lr: bool,
) -> Line<'static> {
    let mut spans = Vec::with_capacity(14);
    spans.push(Span::styled(
        if focused { "▸ " } else { "  " },
        Style::default().fg(ACCENT).bold(),
    ));
    match checked {
        Some(true) => spans.push(Span::styled(
            "[x] ",
            Style::default().fg(Color::Green).bold(),
        )),
        Some(false) => spans.push(Span::styled("[ ] ", Style::default().fg(Color::DarkGray))),
        None => spans.push(Span::raw("    ")),
    }
    let name_style = if focused {
        Style::default()
            .fg(ACCENT)
            .bold()
            .add_modifier(Modifier::UNDERLINED)
    } else {
        Style::default()
    };
    spans.push(Span::styled(format!("{:<15}  ", score.label), name_style));

    // Bass flatness bar (avg L/R 60–250 Hz RMS; lower dB = fuller green bar).
    let bass = 0.5 * (score.bass_rms_db[0] + score.bass_rms_db[1]);
    let (bass_fill, bass_col) = quality_scale(bass, &[2.8, 3.8, 5.2, 6.8]);
    spans.push(bar_span(bass_fill, bass_col));
    spans.push(Span::styled(
        format!(" {bass:4.1}dB  "),
        Style::default().fg(bass_col),
    ));

    // Boom control bar (max L/R 30–300 Hz peak; lower dB = fuller green bar).
    let peak = score.worst_peak_db[0].max(score.worst_peak_db[1]);
    let (peak_fill, peak_col) = if peak > 14.0 {
        (0, Color::LightRed)
    } else {
        quality_scale(peak, &[2.5, 4.0, 6.5, 10.0])
    };
    spans.push(bar_span(peak_fill, peak_col));
    spans.push(Span::styled(
        format!(" {peak:+5.1}  "),
        Style::default().fg(peak_col),
    ));

    // Bass decay badge.
    let decay_str = format_decay_pair(score.bass_decay_ms);
    let decay_col = if score.bass_decay_ms[0] <= 0.5 && score.bass_decay_ms[1] <= 0.5 {
        Color::Green
    } else if score.bass_decay_ms[0] <= 0.5 || score.bass_decay_ms[1] <= 0.5 {
        Color::Cyan
    } else if score.bass_decay_ms[0].max(score.bass_decay_ms[1]) < 260.0 {
        Color::Yellow
    } else {
        Color::LightRed
    };
    spans.push(Span::styled(
        format!("{decay_str:>11}  "),
        Style::default().fg(decay_col),
    ));

    // Real acoustic Mono L+R summation bar (when measured), else L-R phase bar.
    if show_mono_lr {
        if let Some((med, _)) = score.mono_lr_db {
            // Higher summation gain (toward ideal +3.0 dB) is better.
            let (mono_fill, mono_col) = quality_scale(3.0 - med, &[0.8, 1.4, 2.2, 3.0]);
            spans.push(bar_span(mono_fill, mono_col));
            spans.push(Span::styled(
                format!(" {med:+4.1}dB  "),
                Style::default().fg(mono_col),
            ));
        } else {
            spans.push(Span::styled(
                format!("{:<12}  ", "—"),
                Style::default().fg(Color::DarkGray),
            ));
        }
    } else {
        let ph = score.lr_bass_phase_deg;
        let (ph_fill, ph_col) = quality_scale(ph, &[25.0, 38.0, 55.0, 75.0]);
        spans.push(bar_span(ph_fill, ph_col));
        spans.push(Span::styled(
            format!(" {ph:3.0}°  "),
            Style::default().fg(ph_col),
        ));
    }

    // Latency badge.
    let lat_col = if score.latency_ms < 1.0 {
        Color::Green
    } else {
        Color::Cyan
    };
    spans.push(Span::styled(
        format!("{:>3.0}ms", score.latency_ms),
        Style::default().fg(lat_col),
    ));

    if let Some((text, col)) = badge {
        spans.push(Span::styled(
            format!("  {text}"),
            Style::default().fg(col).bold(),
        ));
    }
    if is_live {
        spans.push(Span::styled(
            "  ♪ live",
            Style::default().fg(Color::Yellow).bold(),
        ));
    }
    Line::from(spans)
}

/// Maps a "lower is better" metric to `(filled_blocks_0_to_5, color)` using 4 ascending thresholds.
fn quality_scale(val: f64, cutoffs: &[f64; 4]) -> (usize, Color) {
    if val <= cutoffs[0] {
        (5, Color::Green)
    } else if val <= cutoffs[1] {
        (4, Color::Green)
    } else if val <= cutoffs[2] {
        (3, Color::Yellow)
    } else if val <= cutoffs[3] {
        (2, Color::Yellow)
    } else {
        (1, Color::LightRed)
    }
}

fn bar_span(filled: usize, color: Color) -> Span<'static> {
    let filled = filled.min(5);
    let mut s = String::with_capacity(15);
    for _ in 0..filled {
        s.push('█');
    }
    for _ in filled..5 {
        s.push('░');
    }
    Span::styled(s, Style::default().fg(color))
}

fn compare_status_line(
    app: &App,
    entries: &[BenchmarkEntry],
    cursor: usize,
    selected: &[bool],
    auditioning: Option<usize>,
) -> Line<'static> {
    let s = &app.save;
    let host = app.eq_host_name();
    if let Some(e) = &s.error {
        return Line::from(bad(e));
    }
    if let Some(a) = s.applied() {
        let extra = if s.extra_installed.is_empty() {
            String::new()
        } else {
            format!(" (+ {})", s.extra_installed.join(", "))
        };
        let auto = a
            .autoload
            .as_deref()
            .map_or(String::new(), |r| format!(" · autoload for {r}"));
        return Line::from(ok(&format!(
            "Installed \"{}\"{extra} in {host}{auto} — Enter keeps, u roll back",
            a.preset_name
        )));
    }
    if let Some(row) = auditioning {
        let who = if row == 0 {
            "Raw (no EQ)"
        } else {
            entries.get(row - 1).map_or("preset", |e| e.method.label())
        };
        return Line::from(Span::styled(
            format!(
                "  ♪ Listening live to {who} in {host} (loudness-matched) — ↑/↓+l switch, a install, u stop"
            ),
            Style::default().fg(Color::Yellow).bold(),
        ));
    }
    let picked: Vec<&str> = selected
        .iter()
        .enumerate()
        .filter_map(|(i, &on)| {
            on.then(|| entries.get(i).map(|e| e.method.label()))
                .flatten()
        })
        .collect();
    if !picked.is_empty() {
        let primary = if cursor >= 1 && selected.get(cursor - 1).copied().unwrap_or(false) {
            entries[cursor - 1].method.label()
        } else {
            picked[0]
        };
        let rest: Vec<&str> = picked.into_iter().filter(|&n| n != primary).collect();
        let list = if rest.is_empty() {
            format!("{primary} (autoload)")
        } else {
            format!("{primary} (autoload), {}", rest.join(", "))
        };
        return Line::from(vec![
            Span::styled("  Picked: ", Style::default().fg(Color::Green).bold()),
            Span::raw(format!(
                "{list} — press a to install in {host}, Space to toggle, l to listen"
            )),
        ]);
    }
    Line::from(format!(
        "  Space picks 1–2 presets to keep · l listens live in {host} · a installs highlighted"
    ))
}

/// Frequency-response curves for channel `c` on the Compare screen: Raw + Target, and for a
/// benchmarked method, its predicted curve plus actual live measured verification curve.
fn compare_response_curves(app: &App, c: usize, entry: Option<&BenchmarkEntry>) -> Vec<Curve> {
    let Some(r) = &app.measure.responses[c] else {
        return Vec::new();
    };
    let raw_disp = r.positions_display.first().unwrap_or(&r.display);
    let Some(entry) = entry else {
        let mut curves = vec![Curve::new(
            "raw",
            Series::Measured,
            &raw_disp.freqs,
            &raw_disp.db,
        )];
        if let Some(d) = app.design.as_ref() {
            let target = d.display_target(c);
            let tdb: Vec<f64> = raw_disp.freqs.iter().map(|&f| target.db_at(f)).collect();
            curves.push(Curve::new("target", Series::Target, &raw_disp.freqs, &tdb));
        }
        return curves;
    };

    let target = entry.design.display_target(c);
    let eq = entry.design.eq.shape_db(c, &raw_disp.freqs);
    let predicted: Vec<f64> = raw_disp
        .db
        .iter()
        .zip(&eq)
        .map(|(m, e)| m + e + entry.design.eq.trim_db[c])
        .collect();
    let target_db: Vec<f64> = raw_disp.freqs.iter().map(|&f| target.db_at(f)).collect();
    let v = &entry.verify[c].display;
    let offset = mean_diff(&predicted, &v.db, &raw_disp.freqs, &target);
    let shifted: Vec<f64> = v.db.iter().map(|d| d + offset).collect();

    vec![
        Curve::new("raw", Series::Measured, &raw_disp.freqs, &raw_disp.db),
        Curve::new("target", Series::Target, &raw_disp.freqs, &target_db),
        Curve::new("predicted", Series::Predicted, &raw_disp.freqs, &predicted),
        Curve::new("measured", Series::Verified, &v.freqs, &shifted),
    ]
}

/// Draws the full-width real measured `L+R` summed-mono chart (Frequency Response or Bass Decay)
/// on the Compare screen when cycled to via `Tab`.
fn draw_compare_mono_lr(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    active_entry: Option<&BenchmarkEntry>,
    active_label: &str,
    chart: CompareChart,
    gfx: &mut Graphics,
) {
    match chart {
        CompareChart::Response => {
            let mut curves = Vec::new();
            let raw_resp = app.measure.both.as_ref().map(|(_, r)| &r.display);
            let ver_resp = active_entry
                .and_then(|e| e.verify_both.as_ref())
                .map(|(_, r)| &r.display);
            let ref_mid = raw_resp
                .or(ver_resp)
                .map_or(75.0, |r| r.mean_between(300.0, 3_000.0));
            if let Some(raw) = raw_resp {
                curves.push(Curve::new("raw L+R", Series::Measured, &raw.freqs, &raw.db));
            }
            if let Some(d) = active_entry.map(|e| &e.design).or(app.design.as_ref())
                && let Some(ref_r) = raw_resp.or(ver_resp)
            {
                let tl = d.display_target(0);
                let tr = d.display_target(1);
                let raw_t: Vec<f64> = ref_r
                    .freqs
                    .iter()
                    .map(|&f| 0.5 * (tl.db_at(f) + tr.db_at(f)))
                    .collect();
                let t_resp = crate::dsp::spectrum::Response {
                    freqs: ref_r.freqs.clone(),
                    db: raw_t,
                };
                let shift = ref_mid - t_resp.mean_between(300.0, 3_000.0);
                let shifted_t: Vec<f64> = t_resp.db.iter().map(|v| v + shift).collect();
                curves.push(Curve::new(
                    "target",
                    Series::Target,
                    &ref_r.freqs,
                    &shifted_t,
                ));
            }
            if let Some(ver) = ver_resp {
                let shift = ref_mid - ver.mean_between(300.0, 3_000.0);
                let shifted_v: Vec<f64> = ver.db.iter().map(|v| v + shift).collect();
                curves.push(Curve::new(
                    "measured L+R",
                    Series::Verified,
                    &ver.freqs,
                    &shifted_v,
                ));
            }
            let range = plot::y_range(&curves, plot::FULL);
            plot::draw_with_range(
                frame,
                area,
                &format!("L+R (summed mono) — {active_label}"),
                &curves,
                &[],
                range,
                gfx,
            );
        }
        CompareChart::Decay => {
            let wf = match active_entry {
                Some(e) => e.verify_both.as_ref().map(|(a, _)| &a.waterfall),
                None => app.measure.both.as_ref().map(|(a, _)| &a.waterfall),
            };
            if let Some(w) = wf {
                let top = w.peak();
                let slices: Vec<Vec<f64>> = (0..w.power.len())
                    .map(|k| w.slice_db_from(k, top).db)
                    .collect();
                let marks: Vec<f64> = w.ringing(30.0).iter().take(4).map(|r| r.hz).collect();
                plot::draw_decay(
                    frame,
                    area,
                    &format!("L+R (summed mono) — {active_label}: bass decay"),
                    plot::Decay {
                        times_ms: &w.times_ms,
                        freqs: &w.freqs,
                        slices: &slices,
                        marks: &marks,
                    },
                    gfx,
                );
            }
        }
    }
}

/// Installing, verifying and rolling back, as three steps: what is done says so, the next
/// step is lit with its key, the others are dim with theirs.
fn steps(app: &App, host: &str, lines: &mut Vec<Line<'static>>) {
    let s = &app.save;
    lines.push(Line::from(format!(
        "Try it in {host}, check it, then keep it or roll back to how {host} was:"
    )));
    // 1. Install.
    match &s.install {
        InstallState::Installed { applied: a, .. } => {
            lines.push(Line::from(ok(&format!(
                "Installed \"{}\" in {host} and loaded it; its earlier settings are backed up in {}",
                a.preset_name,
                crate::paths::tilde(&a.backup_dir)
            ))));
            lines.push(Line::from(match &a.autoload {
                Some(route) => Span::raw(format!(
                    "   {host} loads it automatically for {route}, also after a restart"
                )),
                None => warn(&format!(
                    "Could not set it to load automatically: set that in {host}'s settings"
                )),
            }));
        }
        InstallState::NotInstalled | InstallState::RolledBack(_) => lines.push(step(
            "1",
            "a",
            &format!("install: load it in {host} (its current settings are backed up first)"),
            true,
        )),
    }
    // 2. Verify.
    let installed = s.applied().is_some();
    match (s.verify(), app.measure.progress()) {
        (_, Some((ch, p))) => lines.push(Line::from(format!(
            "   Verifying {}… {:.0}%",
            ch.name().to_lowercase(),
            p * 100.0
        ))),
        (Some(v), None) => verify_lines(v, host, lines),
        (None, None) => {
            let where_mic = if app.measure.positions[0].len() > 1 {
                "put the mic back where the first measurement was; "
            } else {
                "keep the mic where it is; "
            };
            lines.push(step(
                "2",
                "v",
                &format!(
                    "verify: {where_mic}the sweeps play again through {host} and are compared \
                     with the prediction"
                ),
                installed,
            ));
        }
    }
    // 3. Keep it or roll back.
    match &s.install {
        InstallState::RolledBack(done) => {
            lines.push(Line::from(ok(&format!("Rolled back. {done}"))));
            lines.push(Line::from("   a installs it again."));
        }
        InstallState::NotInstalled | InstallState::Installed { .. } => lines.push(step(
            "3",
            "u",
            &format!("roll back: {host} goes back to how it was. Or Enter keeps it and quits."),
            installed && !app.measure.running(),
        )),
    }
    // 4. Compare / benchmark all methods.
    if app.batch_designing() {
        lines.push(Line::from(Span::styled(
            "   Designing all methods…  (s cancel)",
            Style::default().fg(ACCENT).bold(),
        )));
        return;
    }
    if !s.exported_presets.is_empty() {
        lines.push(Line::from(ok(&format!(
            "Exported {} loudness-matched presets to {host}: {}",
            s.exported_presets.len(),
            s.exported_presets.join(", ")
        ))));
    } else if !s.benchmark.is_running() {
        lines.push(step(
            "·",
            "p",
            &format!(
                "export loudness-matched comparison presets for all methods to {host} \
                 (keeps current autoload)"
            ),
            true,
        ));
    }
    match &s.benchmark {
        BenchmarkState::Idle => {
            let where_mic = if app.measure.positions[0].len() > 1 {
                "put the mic back where the first measurement was; "
            } else {
                "keep the mic where it is; "
            };
            lines.push(step(
                "·",
                "b",
                &format!(
                    "benchmark all methods: {where_mic}measure each through {host} with the mic \
                     and compare curves, decay & audio live"
                ),
                !app.measure.running(),
            ));
        }
        BenchmarkState::LoadingSaved => {
            lines.push(Line::from(Span::styled(
                "   Loading saved benchmark results…",
                Style::default().fg(ACCENT).bold(),
            )));
        }
        BenchmarkState::Running { .. } => {
            if let Some((i, total, method)) = s.benchmark.current() {
                let sweep_info = match app.measure.progress() {
                    Some((ch, p)) => format!(" ({} {:.0}%)", ch.name().to_lowercase(), p * 100.0),
                    None => String::new(),
                };
                lines.push(Line::from(Span::styled(
                    format!(
                        "   Benchmarking {i}/{total}: {}{sweep_info}  (s stop)",
                        method.label()
                    ),
                    Style::default().fg(ACCENT).bold(),
                )));
            }
        }
        BenchmarkState::Done { .. } => {}
    }
}

/// One step: its number, its key and what it does; lit when it is the one to do now.
fn step(number: &str, key: &str, text: &str, now: bool) -> Line<'static> {
    let (key_style, text_style) = if now {
        (Style::default().fg(ACCENT).bold(), Style::default())
    } else {
        let dim = Style::default().fg(Color::DarkGray);
        (dim, dim)
    };
    Line::from(vec![
        Span::styled(format!("{number}  "), text_style),
        Span::styled(format!("{key} "), key_style),
        Span::styled(text.to_owned(), text_style),
    ])
}

/// Verification summary: overall match, then any single spot that differs a lot.
pub(super) fn verify_lines(v: &[VerifyResult; 2], host: &str, lines: &mut Vec<Line<'static>>) {
    let text = format!(
        "Verification: the result matches the prediction within {:.1} dB RMS (L) / {:.1} dB RMS (R)",
        v[0].rms_db, v[1].rms_db
    );
    if v.iter().all(|r| r.rms_db <= VerifyResult::RMS_OK_DB) {
        lines.push(Line::from(ok(&text)));
    } else {
        lines.push(Line::from(warn(&format!(
            "{text}. That is more than expected: check that {host} has no other effects \
             active, and that the mic has not moved."
        ))));
    }
    for (r, name) in v.iter().zip(["Left", "Right"]) {
        if r.worst_db.abs() > VerifyResult::SPOT_NOTE_DB {
            lines.push(Line::from(warn(&format!(
                "{name}: {:+.1} dB around {:.0} Hz. A single spot like this usually means \
                 something near the mic changed (a person, chair or laptop lid); measuring \
                 more mic positions averages it out.",
                r.worst_db, r.worst_hz
            ))));
        }
    }
}
