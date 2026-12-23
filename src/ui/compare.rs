//! Step 4's screen: unified loudness-matched multi-method Compare leaderboard above synced
//! response + equalizer charts (or bass decay) and the rich Details & Tune sidebar.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Paragraph, Wrap};

use super::graphics::Graphics;
use super::plot::{self, Curve, Series, Shade};
use super::{ACCENT, bad, ok, panel};
use crate::app::{App, CompareChart, InstallState, VerifiedEntry};
use crate::eq::compare::{MethodScore, format_decay_pair, pick_winners, recommendation};
use crate::eq::fit::Design;
use crate::eq::{CorrectionMethod, FilterKind, response_db};
use crate::platform::PresetCleanup;

/// Minimum body dimensions for the full wide layout (leaderboard + stacked Resp/EQ + 38-col sidebar).
const WIDE_MIN_COLS: u16 = 115;
const WIDE_MIN_ROWS: u16 = 28;
/// Width below which 5-block quality bars are omitted so all numeric columns fit cleanly (e.g. 80×24).
const BARS_MIN_COLS: u16 = 110;
/// Prediction-vs-verification shape RMS (dB) above which a `!` discrepancy indicator is shown.
const PRED_WARN_DB: f64 = 1.5;

pub(super) fn compare(frame: &mut Frame<'_>, area: Rect, app: &App, gfx: &mut Graphics) {
    let c = &app.compare;
    if c.designs.is_empty() {
        frame.render_widget(
            Paragraph::new("No measurement yet.").block(panel("Compare")),
            area,
        );
        return;
    }

    let compact = area.width < WIDE_MIN_COLS || area.height < WIDE_MIN_ROWS;
    c.set_compact_layout(compact);

    let key = app.design_options.tuning_key();
    let scores = c.active_scores(key);
    let (best_all, best_zero) = pick_winners(&scores);
    let rec = recommendation(&scores);

    // Full-width leaderboard on top: border(2) + header(1) + raw(1) + N methods + status(1).
    let board_rows = (c.designs.len() as u16 + 5).min(area.height.saturating_sub(6).max(8));
    let [board_area, lower_area] =
        Layout::vertical([Constraint::Length(board_rows), Constraint::Min(6)]).areas(area);

    draw_leaderboard(
        frame,
        board_area,
        app,
        &scores,
        best_all,
        best_zero,
        rec.as_ref().map(|(_, s)| s.as_str()),
        area.width >= BARS_MIN_COLS,
    );

    let active_method = c.highlighted_design();
    let active_verified = c.highlighted_verified(key);

    if compact {
        match c.chart {
            CompareChart::Details => {
                draw_sidebar(frame, lower_area, app, active_method, active_verified, gfx);
            }
            CompareChart::EqOnly => {
                draw_eq_only(frame, lower_area, app, active_method, gfx);
            }
            CompareChart::Decay => {
                draw_decay_pane(frame, lower_area, app, active_method, active_verified, gfx);
            }
            CompareChart::ResponseEq => {
                draw_response_pane(
                    frame,
                    lower_area,
                    app,
                    active_method,
                    active_verified,
                    false,
                    gfx,
                );
            }
        }
        return;
    }

    // Wide layout: synced charts on the left, 38-col Details & Tune sidebar on the right.
    let [charts_area, side_area] =
        Layout::horizontal([Constraint::Min(40), Constraint::Length(38)]).areas(lower_area);
    match c.chart {
        CompareChart::Decay => {
            draw_decay_pane(frame, charts_area, app, active_method, active_verified, gfx);
        }
        CompareChart::ResponseEq | CompareChart::EqOnly | CompareChart::Details => {
            draw_response_pane(
                frame,
                charts_area,
                app,
                active_method,
                active_verified,
                true,
                gfx,
            );
        }
    }
    draw_sidebar(frame, side_area, app, active_method, active_verified, gfx);
}

/// The question `D` asks in place of the screen: which of CorrectSound's presets in the EQ
/// host nothing uses, which `y` deletes, and which stay.
pub(super) fn delete_presets(frame: &mut Frame<'_>, area: Rect, app: &App, found: &PresetCleanup) {
    let host = app.eq_host_name();
    let n = |count: usize, one: &str, many: &str| {
        format!("{count} {}", if count == 1 { one } else { many })
    };
    // The presets, or the filter files when only they are left.
    let (list, question) = if found.deleted.is_empty() {
        let files = &found.filter_files;
        let (these, them) = match files.len() {
            1 => ("this FIR filter file".to_owned(), "it"),
            count => (format!("these {count} FIR filter files"), "them"),
        };
        (
            files,
            format!(
                "CorrectSound left {these} in {host}, and no preset loads {them} now. \
                 Delete {them}?"
            ),
        )
    } else {
        let presets = &found.deleted;
        let (these, them) = match presets.len() {
            1 => ("this preset".to_owned(), "it"),
            count => (format!("these {count} presets"), "them"),
        };
        (
            presets,
            format!(
                "CorrectSound added {these} to {host}, and nothing uses {them} now. \
                 Delete {them}?"
            ),
        )
    };
    let them = if list.len() == 1 { "it" } else { "them" };
    let mut lines = vec![
        Line::from(Span::styled(
            question,
            Style::default().add_modifier(Modifier::BOLD),
        )),
        Line::from(vec![
            Span::styled(
                "y",
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!(" deletes {them}; any other key keeps {them}.")),
        ]),
        Line::from(""),
        Line::from(
            list.iter()
                .flat_map(|name| {
                    [
                        Span::styled(name.clone(), Style::default().fg(Color::Yellow)),
                        Span::raw("    "),
                    ]
                })
                .collect::<Vec<_>>(),
        ),
        Line::from(""),
    ];
    if !found.deleted.is_empty() && !found.filter_files.is_empty() {
        lines.push(Line::from(format!(
            "With them go {} that CorrectSound made and no other preset loads.",
            n(
                found.filter_files.len(),
                "FIR filter file",
                "FIR filter files"
            )
        )));
    }
    let in_use = "still in use (loaded, loaded automatically, or what u rolls back to)";
    match found.kept.as_slice() {
        [] => {}
        [one] => lines.push(Line::from(format!("{one} stays: it is {in_use}."))),
        more => lines.push(Line::from(format!(
            "{} stay: they are {in_use}.",
            more.join(", ")
        ))),
    }
    lines.push(Line::from(Span::styled(
        "Your own presets are not touched.",
        Style::default().fg(Color::Gray),
    )));
    frame.render_widget(
        Paragraph::new(lines)
            .block(panel("Delete CorrectSound's presets?"))
            .wrap(Wrap { trim: true }),
        area,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_leaderboard(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    scores: &[MethodScore],
    best_all: Option<usize>,
    best_zero: Option<usize>,
    rec_text: Option<&str>,
    show_bars: bool,
) {
    let c = &app.compare;
    let key = app.design_options.tuning_key();
    let any_verified = c.any_verified(key);
    let has_mono_lr = c.raw.as_ref().is_some_and(|r| r.mono_lr_db.is_some())
        || scores.iter().any(|s| s.mono_lr_db.is_some());

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(c.designs.len() + 3);
    if show_bars {
        let phase_col = if has_mono_lr {
            format!("{:<12}", "Mono L+R")
        } else {
            format!("{:<10}", "L-R ph")
        };
        lines.push(Line::from(Span::styled(
            format!(
                "      {:<15}  {:<12}  {:<12}  {:>11}  {phase_col}  {:>5}  Status",
                "Method", "Bass error", "Largest peak", "Decay L/R", "Delay"
            ),
            Style::default().fg(Color::Gray).bold(),
        )));
    } else {
        lines.push(Line::from(Span::styled(
            format!(
                "    {:<15} {:>6} {:>6} {:>10} {:>5} St",
                "Method", "Bass", "Peak", "Decay", "Delay"
            ),
            Style::default().fg(Color::Gray).bold(),
        )));
    }

    // Row 0: Raw (no EQ) baseline.
    if let Some(raw) = &c.raw {
        lines.push(leaderboard_row(
            raw,
            c.cursor == 0,
            None,
            c.auditioning == Some(0),
            false,
            false,
            false,
            false,
            None,
            has_mono_lr,
            show_bars,
        ));
    }

    let sweeping_method = c.verifying_current().map(|(_, _, m)| m);
    let installed_method = c.installed_method();

    // Rows 1..=N: all correction methods in fixed order.
    for (i, ((method, _, _), score)) in c.designs.iter().zip(scores).enumerate() {
        let verified = c.verified_for(*method, key);
        let earlier = c.has_earlier_verify(*method, key);
        let pred_mismatch = verified
            .and_then(|v| v.score.pred_match_db)
            .is_some_and(|[l, r]| l.max(r) > PRED_WARN_DB);
        let badge = if any_verified {
            if best_all == Some(i) {
                Some(("★ best", Color::Green))
            } else if best_zero == Some(i) && best_zero != best_all {
                Some(("★ 0ms", Color::Cyan))
            } else {
                None
            }
        } else if best_zero == Some(i) {
            Some(("★ est", Color::Cyan))
        } else {
            None
        };
        lines.push(leaderboard_row(
            score,
            c.cursor == i + 1,
            Some(c.selected.get(i).copied().unwrap_or(false)),
            c.auditioning == Some(i + 1),
            sweeping_method == Some(*method),
            installed_method == Some(*method),
            earlier,
            pred_mismatch,
            badge,
            has_mono_lr,
            show_bars,
        ));
    }

    lines.push(status_line(app));

    let title = if let Some((idx, total, method)) = c.verifying_current() {
        let prog = match app.measure.progress() {
            Some((ch, p)) => format!(" ({} {:.0}%)", ch.name().to_lowercase(), p * 100.0),
            None => String::new(),
        };
        format!(
            "Verifying {idx}/{total}: {}{prog}  (s stop)",
            method.label()
        )
    } else if app.designing() {
        "Compare — updating all 3 methods…".to_owned()
    } else if c.loading_saved {
        "Compare — loading saved verification measurements…".to_owned()
    } else if let Some(rec) = rec_text {
        let opts = format!(
            "{} {:+.2}",
            app.design_options.target_preset.label(),
            app.design_options.tilt_db_per_oct
        );
        format!("Compare [{opts}] — {rec}")
    } else {
        "Compare".to_owned()
    };

    frame.render_widget(Paragraph::new(lines).block(panel(&title)), area);
}

#[allow(clippy::too_many_arguments)]
fn leaderboard_row(
    score: &MethodScore,
    focused: bool,
    checked: Option<bool>,
    is_live: bool,
    is_sweeping: bool,
    is_installed: bool,
    has_earlier: bool,
    pred_mismatch: bool,
    badge: Option<(&'static str, Color)>,
    show_mono_lr: bool,
    show_bars: bool,
) -> Line<'static> {
    let mut spans = Vec::with_capacity(16);
    if show_bars {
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
    } else {
        spans.push(Span::styled(
            if focused { "▸" } else { " " },
            Style::default().fg(ACCENT).bold(),
        ));
        match checked {
            Some(true) => spans.push(Span::styled(
                "[x]",
                Style::default().fg(Color::Green).bold(),
            )),
            Some(false) => spans.push(Span::styled("[ ]", Style::default().fg(Color::DarkGray))),
            None => spans.push(Span::raw("   ")),
        }
    }

    let name_style = if focused {
        Style::default()
            .fg(ACCENT)
            .bold()
            .add_modifier(Modifier::UNDERLINED)
    } else {
        Style::default()
    };
    spans.push(Span::styled(
        if show_bars {
            format!("{:<15}  ", score.label)
        } else {
            format!("{:<15} ", score.label)
        },
        name_style,
    ));

    let bass = 0.5 * (score.bass_rms_db[0] + score.bass_rms_db[1]);
    let peak = score.worst_peak_db[0].max(score.worst_peak_db[1]);
    let (bass_fill, bass_col) = quality_scale(bass, &[2.8, 3.8, 5.2, 6.8]);
    let (peak_fill, peak_col) = if peak > 14.0 {
        (0, Color::LightRed)
    } else {
        quality_scale(peak, &[2.5, 4.0, 6.5, 10.0])
    };

    if show_bars {
        if score.measured {
            spans.push(bar_span(bass_fill, bass_col, true));
            let mark = if pred_mismatch { "!" } else { " " };
            spans.push(Span::styled(
                format!(" {bass:4.1}dB{mark} "),
                Style::default().fg(if pred_mismatch {
                    Color::Yellow
                } else {
                    bass_col
                }),
            ));
            spans.push(bar_span(peak_fill, peak_col, true));
            spans.push(Span::styled(
                format!(" {peak:+5.1}  "),
                Style::default().fg(peak_col),
            ));
        } else {
            let pred_col = Color::Cyan;
            spans.push(bar_span(bass_fill, Color::DarkGray, false));
            spans.push(Span::styled(
                format!("~{bass:4.1}dB  "),
                Style::default().fg(pred_col),
            ));
            spans.push(bar_span(peak_fill, Color::DarkGray, false));
            spans.push(Span::styled(
                format!("~{peak:+5.1}  "),
                Style::default().fg(pred_col),
            ));
        }

        // Decay L/R (measured only).
        if score.measured {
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
        } else {
            spans.push(Span::styled(
                format!("{:>11}  ", "—"),
                Style::default().fg(Color::DarkGray),
            ));
        }

        // Mono L+R or L-R phase (measured only).
        if show_mono_lr {
            if score.measured
                && let Some((med, _)) = score.mono_lr_db
            {
                let (mono_fill, mono_col) = quality_scale(3.0 - med, &[0.8, 1.4, 2.2, 3.0]);
                spans.push(bar_span(mono_fill, mono_col, true));
                spans.push(Span::styled(
                    format!(" {med:+4.1}dB  "),
                    Style::default().fg(mono_col),
                ));
            } else {
                spans.push(Span::styled(
                    format!("{:<12}  ", "      —"),
                    Style::default().fg(Color::DarkGray),
                ));
            }
        } else if score.measured {
            let ph = score.lr_bass_phase_deg;
            let (ph_fill, ph_col) = quality_scale(ph, &[25.0, 38.0, 55.0, 75.0]);
            spans.push(bar_span(ph_fill, ph_col, true));
            spans.push(Span::styled(
                format!(" {ph:3.0}°  "),
                Style::default().fg(ph_col),
            ));
        } else {
            spans.push(Span::styled(
                format!("{:<10}  ", "     —"),
                Style::default().fg(Color::DarkGray),
            ));
        }

        // Added delay.
        let lat_col = if score.latency_ms < 1.0 {
            Color::Green
        } else {
            Color::Cyan
        };
        spans.push(Span::styled(
            format!("{:>3.0}ms  ", score.latency_ms),
            Style::default().fg(lat_col),
        ));

        // Status & badges.
        if is_sweeping {
            spans.push(Span::styled(
                "● sweeping",
                Style::default().fg(ACCENT).bold(),
            ));
        } else if score.method.is_none() {
            spans.push(Span::styled("orig", Style::default().fg(Color::Gray)));
        } else if score.measured {
            spans.push(Span::styled("✔", Style::default().fg(Color::Green)));
            if pred_mismatch {
                spans.push(Span::styled(" !pred", Style::default().fg(Color::Yellow)));
            }
        } else if has_earlier {
            spans.push(Span::styled(
                "pred (old ✔)",
                Style::default().fg(Color::Yellow),
            ));
        } else {
            spans.push(Span::styled("pred", Style::default().fg(Color::DarkGray)));
        }

        if let Some((text, col)) = badge {
            spans.push(Span::styled(
                format!(" {text}"),
                Style::default().fg(col).bold(),
            ));
        }
        if is_installed {
            spans.push(Span::styled(
                " [active]",
                Style::default().fg(Color::Green).bold(),
            ));
        }
        if is_live {
            spans.push(Span::styled(
                " ♪ live",
                Style::default().fg(Color::Yellow).bold(),
            ));
        }
    } else {
        // Compact 80-col row: no block bars, concise numbers.
        if score.measured {
            spans.push(Span::styled(
                format!("{bass:4.1}dB "),
                Style::default().fg(bass_col),
            ));
            spans.push(Span::styled(
                format!("{peak:+5.1} "),
                Style::default().fg(peak_col),
            ));
            let decay_str = format_decay_pair(score.bass_decay_ms);
            spans.push(Span::styled(
                format!("{decay_str:>10} "),
                Style::default().fg(Color::Gray),
            ));
        } else {
            spans.push(Span::styled(
                format!("~{bass:4.1} "),
                Style::default().fg(Color::Cyan),
            ));
            spans.push(Span::styled(
                format!("~{peak:+5.1} "),
                Style::default().fg(Color::Cyan),
            ));
            spans.push(Span::styled(
                format!("{:>10} ", "—"),
                Style::default().fg(Color::DarkGray),
            ));
        }
        spans.push(Span::styled(
            format!("{:>3.0}ms ", score.latency_ms),
            Style::default().fg(if score.latency_ms < 1.0 {
                Color::Green
            } else {
                Color::Cyan
            }),
        ));
        let st = if is_sweeping {
            ("●", ACCENT)
        } else if is_live {
            ("♪", Color::Yellow)
        } else if is_installed {
            ("✓", Color::Green)
        } else if score.method.is_none() {
            ("orig", Color::Gray)
        } else if score.measured {
            ("✔", Color::Green)
        } else if badge.is_some() {
            ("★", Color::Cyan)
        } else {
            ("pred", Color::DarkGray)
        };
        spans.push(Span::styled(st.0, Style::default().fg(st.1).bold()));
    }

    Line::from(spans)
}

fn status_line(app: &App) -> Line<'static> {
    let c = &app.compare;
    let host = app.eq_host_name();
    if let Some(e) = &c.error {
        return Line::from(bad(e));
    }
    if let Some(issue) = &app.measure.issue {
        return Line::from(bad(issue));
    }
    if let Some((i, total, method)) = c.verifying_current() {
        let prog = match app.measure.progress() {
            Some((ch, p)) => format!(" ({} {:.0}%)", ch.name().to_lowercase(), p * 100.0),
            None => String::new(),
        };
        let where_mic = if app.measure.positions[0].len() > 1 {
            " · mic at Position 1"
        } else {
            ""
        };
        return Line::from(Span::styled(
            format!(
                "  ● Verifying {i}/{total}: {}{prog}{where_mic} — s stop (completed checks are kept)",
                method.label()
            ),
            Style::default().fg(ACCENT).bold(),
        ));
    }
    if let Some(row) = c.auditioning {
        let who = if row == 0 {
            "Raw (no EQ)"
        } else {
            c.designs
                .get(row - 1)
                .map_or("preset", |(m, _, _)| m.label())
        };
        return Line::from(Span::styled(
            format!(
                "  ♪ Listening live to {who} in {host} (loudness-matched) — ↑/↓ inspect, l switch/stop, u stop, a install"
            ),
            Style::default().fg(Color::Yellow).bold(),
        ));
    }
    // What `a` would install now, by preset name.
    let next = if app.can_apply() {
        app.install_names()
    } else {
        Vec::new()
    };
    if let InstallState::Installed {
        applied: a,
        options_key,
        ..
    } = &c.install
    {
        let extra = match c.extra_installed() {
            [] => String::new(),
            saved => format!(
                " (+ {})",
                saved
                    .iter()
                    .map(|(_, name)| name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        };
        let auto = a
            .autoload
            .as_deref()
            .map_or(String::new(), |r| format!(" · autoload for {r}"));
        if next.is_empty() || app.installed_as_picked() {
            let installed = if next.is_empty() {
                "Installed"
            } else {
                "Already installed:"
            };
            return Line::from(ok(&format!(
                "{installed} \"{}\"{extra} in {host}{auto} — Enter keeps, u roll back",
                a.preset_name
            )));
        }
        let changed = if options_key.is_some_and(|k| k != app.design_options.tuning_key()) {
            "tuning changed: "
        } else {
            ""
        };
        return Line::from(vec![
            ok(&format!("Installed \"{}\"{extra}", a.preset_name)),
            Span::raw(format!(
                " · {changed}a installs {} instead",
                install_list(&next)
            )),
        ]);
    }
    if let Some(done) = c.rolled_back() {
        return Line::from(ok(&if next.is_empty() {
            format!("Rolled back. {done} — a installs again.")
        } else {
            format!("Rolled back — a installs {}. {done}", install_list(&next))
        }));
    }
    let picked: Vec<&str> = c
        .selected
        .iter()
        .enumerate()
        .filter_map(|(i, &on)| {
            on.then(|| c.designs.get(i).map(|(m, _, _)| m.label()))
                .flatten()
        })
        .collect();
    if !picked.is_empty() {
        let primary = if c.cursor >= 1 && c.selected.get(c.cursor - 1).copied().unwrap_or(false) {
            c.designs[c.cursor - 1].0.label()
        } else {
            picked[0]
        };
        let rest: Vec<&str> = picked.into_iter().filter(|&n| n != primary).collect();
        let list = if rest.is_empty() {
            format!("{primary} (autoload)")
        } else {
            format!("{primary} (autoload) + {}", rest.join(", "))
        };
        let text = if next.is_empty() {
            format!("{list} — e export all 3, Space toggle")
        } else {
            format!(
                "a installs {} · l listen, v verify, Space toggle",
                install_list(&next)
            )
        };
        return Line::from(vec![
            Span::styled("  Picked: ", Style::default().fg(Color::Green).bold()),
            Span::raw(text),
        ]);
    }

    // After exporting: what was written, and what `a` would install (before the long path).
    if let Some(dir) = &c.exported_dir {
        let presets = if c.exported_presets.is_empty() {
            String::new()
        } else {
            format!(" + {} presets in {host}", c.exported_presets.len())
        };
        let install = if next.is_empty() {
            String::new()
        } else {
            format!(" · a installs {}", install_list(&next))
        };
        return Line::from(ok(&format!(
            "Exported all {} methods{presets}{install} · files in {}",
            c.designs.len(),
            crate::paths::tilde(dir)
        )));
    }

    if app.can_apply() {
        let key = app.design_options.tuning_key();
        let who = c
            .highlighted_method()
            .map_or("highlighted", CorrectionMethod::label);
        let v_count = c.verified_count(key);
        let verify_hint = if v_count == 0 {
            format!("v verify {who} (~25s) · b verify all 3 (~1m)")
        } else if v_count < c.designs.len() {
            format!(
                "v verify {who} · b verify remaining {}",
                c.designs.len() - v_count
            )
        } else {
            "all 3 verified · B re-verify".to_owned()
        };
        let text = match next.as_slice() {
            [] => format!("l listen live · {verify_hint} · Space pick · a install"),
            _ => format!(
                "a installs {} · l listen live · {verify_hint} · Space pick",
                install_list(&next)
            ),
        };
        Line::from(vec![
            Span::styled("  Next: ", Style::default().fg(ACCENT).bold()),
            Span::raw(text),
        ])
    } else {
        let where_saved = app
            .session_dir()
            .map(|d| format!(" (files in {})", crate::paths::tilde(&d)))
            .unwrap_or_default();
        Line::from(vec![
            Span::styled("  Predicted: ", Style::default().fg(ACCENT).bold()),
            Span::raw(format!(
                "no EQ host running — ↑/↓ compare · e export all 3{where_saved}"
            )),
        ])
    }
}

/// The presets `a` would install, the one it loads first (and, with more than one, sets to
/// load automatically): "CS-07-…-02-DeepModePEQ-Natural (autoload) + CS-07-…-01-BalancedPEQ-Natural".
fn install_list(names: &[(CorrectionMethod, String)]) -> String {
    match names {
        [] => String::new(),
        [(_, one)] => one.clone(),
        [(_, first), rest @ ..] => {
            let rest: Vec<&str> = rest.iter().map(|(_, name)| name.as_str()).collect();
            format!("{first} (autoload) + {}", rest.join(" + "))
        }
    }
}

/// Draws synced Frequency Response (and optionally stacked Equalizer curve below it on wide screens).
fn draw_response_pane(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    active_method: Option<(CorrectionMethod, &Design, &MethodScore)>,
    active_verified: Option<&VerifiedEntry>,
    stack_eq: bool,
    gfx: &mut Graphics,
) {
    let label = active_method.map_or("Raw (no EQ)", |(m, _, _)| m.label());
    if app.compare.mono_lr_view {
        draw_mono_lr_response(frame, area, app, active_method, active_verified, label, gfx);
        return;
    }

    let shown = app.shown.channels();
    let columns = Layout::horizontal(vec![Constraint::Fill(1); shown.len()]).split(area);
    let response_range = locked_response_range(app, active_verified);
    let eq_range = active_method.map(|(_, d, _)| locked_eq_range(app, d));

    for (&ch, &col) in shown.iter().zip(columns.iter()) {
        let ch_name = if ch == 0 { "Left" } else { "Right" };
        let curves = compare_response_curves(app, ch, active_method, active_verified);
        let shades = active_method
            .map(|(_, d, _)| {
                let t = &d.channels[ch].target;
                vec![Shade {
                    cut_from_hz: t.cut_floor_hz(),
                    from_hz: t.low_hz,
                    to_hz: t.high_hz,
                }]
            })
            .unwrap_or_default();
        let state_tag = if active_method.is_none() {
            ""
        } else if active_verified.is_some() {
            " (verified)"
        } else {
            " (predicted)"
        };

        if stack_eq && let Some((_, design, _)) = active_method {
            let [resp_area, eq_area] =
                Layout::vertical([Constraint::Percentage(60), Constraint::Percentage(40)])
                    .areas(col);
            plot::draw_with_range(
                frame,
                resp_area,
                &format!("{ch_name} — {label}{state_tag}"),
                &curves,
                &shades,
                response_range,
                gfx,
            );
            let eq_curves = eq_curves_of(design, ch).0;
            plot::draw_with_range(
                frame,
                eq_area,
                &format!("{ch_name} equalizer, dB"),
                &eq_curves,
                &shades,
                eq_range.unwrap_or((-6.0, 6.0)),
                gfx,
            );
        } else {
            plot::draw_with_range(
                frame,
                col,
                &format!("{ch_name} — {label}{state_tag}"),
                &curves,
                &shades,
                response_range,
                gfx,
            );
        }
    }
}

/// Draws full-height Equalizer filter curves in compact mode (`d` → EQ curve).
fn draw_eq_only(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    active_method: Option<(CorrectionMethod, &Design, &MethodScore)>,
    gfx: &mut Graphics,
) {
    let Some((method, design, _)) = active_method else {
        frame.render_widget(
            Paragraph::new("Raw (no EQ) has no equalizer curve. Press ↓ to inspect an EQ method.")
                .block(panel("Equalizer")),
            area,
        );
        return;
    };
    let shown = app.shown.channels();
    let columns = Layout::horizontal(vec![Constraint::Fill(1); shown.len()]).split(area);
    let range = locked_eq_range(app, design);
    for (&ch, &col) in shown.iter().zip(columns.iter()) {
        let ch_name = if ch == 0 { "Left" } else { "Right" };
        let t = &design.channels[ch].target;
        let shade = Shade {
            cut_from_hz: t.cut_floor_hz(),
            from_hz: t.low_hz,
            to_hz: t.high_hz,
        };
        let eq_curves = eq_curves_of(design, ch).0;
        plot::draw_with_range(
            frame,
            col,
            &format!("{ch_name} equalizer — {}, dB", method.label()),
            &eq_curves,
            &[shade],
            range,
            gfx,
        );
    }
}

/// Draws the Bass Decay waterfall pane (`d` → Decay). Never pretends raw room decay is a
/// method's post-EQ decay when that method hasn't been verified yet.
fn draw_decay_pane(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    active_method: Option<(CorrectionMethod, &Design, &MethodScore)>,
    active_verified: Option<&VerifiedEntry>,
    gfx: &mut Graphics,
) {
    if let Some((method, _, _)) = active_method
        && active_verified.is_none()
    {
        let hint = if app.can_apply() {
            format!(
                "No post-EQ decay measurement for {} yet.\n\n\
                 Press v to measure {} with the mic (~25 s), b to verify all methods, \
                 d to return to the frequency curve, or w for the raw room decay overlay.",
                method.label(),
                method.label()
            )
        } else {
            format!(
                "No post-EQ decay measurement for {} (requires an EQ host to sweep through).\n\n\
                 Press d to return to the frequency curve, or w for the raw room decay overlay.",
                method.label()
            )
        };
        frame.render_widget(
            Paragraph::new(hint)
                .block(panel(&format!("{} — bass decay", method.label())))
                .wrap(Wrap { trim: true }),
            area,
        );
        return;
    }

    let label = active_method.map_or("Raw (no EQ)", |(m, _, _)| m.label());
    if app.compare.mono_lr_view {
        let raw_wf = app.measure.both.as_ref().map(|(a, _)| &a.waterfall);
        let wf = match active_verified {
            Some(v) => v.verify_both.as_ref().map(|(a, _)| &a.waterfall),
            None => raw_wf,
        };
        if let Some(w) = wf {
            let top = if active_verified.is_some() {
                crate::dsp::decay::Waterfall::aligned_top(&[raw_wf], &[Some(w)])
            } else {
                w.peak()
            };
            let slices: Vec<Vec<f64>> = (0..w.power.len())
                .map(|k| w.slice_db_from(k, top).db)
                .collect();
            let marks: Vec<f64> = w.ringing(30.0).iter().take(4).map(|r| r.hz).collect();
            let scale_note = if active_verified.is_some() {
                " (same scale as raw)"
            } else {
                ""
            };
            plot::draw_decay(
                frame,
                area,
                &format!("L+R (summed mono) — {label}: bass decay{scale_note}"),
                plot::Decay {
                    times_ms: &w.times_ms,
                    freqs: &w.freqs,
                    slices: &slices,
                    marks: &marks,
                },
                gfx,
            );
        } else {
            frame.render_widget(
                Paragraph::new("No L+R summed-mono sweep recorded for this row.")
                    .block(panel(&format!("L+R — {label}: bass decay"))),
                area,
            );
        }
        return;
    }

    let shown = app.shown.channels();
    let columns = Layout::horizontal(vec![Constraint::Fill(1); shown.len()]).split(area);
    let raw_wfs: [Option<&crate::dsp::decay::Waterfall>; 2] =
        [0, 1].map(|c| app.measure.positions[c].first().map(|a| &a.waterfall));
    let wfs: [Option<&crate::dsp::decay::Waterfall>; 2] = [0, 1].map(|c| match active_verified {
        Some(v) => Some(&v.analyses[c].waterfall),
        None => raw_wfs[c],
    });
    let top = if active_verified.is_some() {
        crate::dsp::decay::Waterfall::aligned_top(&raw_wfs, &wfs)
    } else {
        wfs.iter().flatten().map(|w| w.peak()).fold(0.0, f64::max)
    };
    let scale_note = if active_verified.is_some() {
        " (same scale as raw)"
    } else {
        ""
    };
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
                &format!("{ch_name} — {label}: bass decay{scale_note}"),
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

/// Full-width real measured `L+R` summed-mono frequency response chart (`Tab` → L+R).
fn draw_mono_lr_response(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    active_method: Option<(CorrectionMethod, &Design, &MethodScore)>,
    active_verified: Option<&VerifiedEntry>,
    active_label: &str,
    gfx: &mut Graphics,
) {
    let mut curves = Vec::new();
    let raw_resp = app.measure.both.as_ref().map(|(_, r)| &r.display);
    let ver_resp = active_verified
        .and_then(|v| v.verify_both.as_ref())
        .map(|(_, r)| &r.display);
    let ref_mid = raw_resp
        .or(ver_resp)
        .map_or(75.0, |r| r.mean_between(300.0, 3_000.0));
    if let Some(raw) = raw_resp {
        curves.push(Curve::new("raw L+R", Series::Measured, &raw.freqs, &raw.db));
    }
    if let Some(d) = active_method.map(|(_, d, _)| d).or(app.design.as_ref())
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
            "verified L+R",
            Series::Verified,
            &ver.freqs,
            &shifted_v,
        ));
    }
    let suffix = if active_method.is_none() {
        ""
    } else if ver_resp.is_some() {
        " (verified)"
    } else {
        " (unverified — press v to measure)"
    };
    let range = plot::y_range(&curves, plot::FULL);
    plot::draw_with_range(
        frame,
        area,
        &format!("L+R (summed mono) — {active_label}{suffix}"),
        &curves,
        &[],
        range,
        gfx,
    );
}

/// Right-hand Details & Tune sidebar (also shown full-width in compact mode via `d`).
fn draw_sidebar(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    active_method: Option<(CorrectionMethod, &Design, &MethodScore)>,
    active_verified: Option<&VerifiedEntry>,
    gfx: &Graphics,
) {
    let o = &app.design_options;
    let shown = app.shown.channels();
    let one_ch = match (shown, active_method) {
        ([c], Some((_, d, _))) => Some(&d.channels[*c]),
        _ => None,
    };

    let mut lines = vec![
        Line::from(format!(
            "Target       {:<15} (p)",
            o.target_preset.short_label()
        )),
        Line::from(format!(
            "Tilt         {:+.2} dB/oct  (t/T)",
            o.tilt_db_per_oct
        )),
        Line::from(format!(
            "High limit   {:<15} (h)",
            match (o.high_limit_hz, one_ch) {
                (Some(h), _) => format!("{h:.0} Hz"),
                (None, Some(ch)) => format!("auto ({:.0} Hz)", ch.target.high_hz),
                (None, None) => "auto".to_owned(),
            }
        )),
        if active_method.is_some_and(|(m, _, _)| m.is_fir()) {
            Line::from("Filters      FIR kernel")
        } else {
            Line::from(format!(
                "Filters      {:<15} (f/F)",
                match (o.max_filters, one_ch) {
                    (Some(n), _) => n.to_string(),
                    (None, Some(ch)) => format!("auto ({})", ch.filters.len()),
                    (None, None) => "auto".to_owned(),
                }
            ))
        },
        if app.designing() {
            Line::from(Span::styled(
                "updating…",
                Style::default().fg(Color::Yellow),
            ))
        } else {
            Line::from(Span::styled(
                "Reset        defaults        (x)",
                Style::default().fg(Color::DarkGray),
            ))
        },
    ];

    let Some((method, design, _)) = active_method else {
        // Raw (no EQ) details.
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Raw (no EQ) — baseline",
            Style::default().fg(ACCENT).bold(),
        )));
        lines.push(Line::from(format!(
            "A/B preamp   {:.1} dB (fair l)",
            app.compare.raw_preamp_db
        )));
        if let Some(d) = &app.design {
            lines.push(Line::from(format!(
                "L/R balance  {:+.1} dB",
                d.imbalance_db
            )));
        }
        if let Some(raw) = &app.compare.raw {
            lines.push(Line::from(format!(
                "RMS error    {:.1} / {:.1} dB",
                raw.rms_target_db[0], raw.rms_target_db[1]
            )));
            lines.push(Line::from(format!(
                "Bass error   {:.1} / {:.1} dB",
                raw.bass_rms_db[0], raw.bass_rms_db[1]
            )));
            lines.push(Line::from(format!(
                "Peak         {:+.1} / {:+.1} dB",
                raw.worst_peak_db[0], raw.worst_peak_db[1]
            )));
            lines.push(Line::from(format!(
                "Decay L/R    {}",
                format_decay_pair(raw.bass_decay_ms)
            )));
            if let Some((med, min)) = raw.mono_lr_db {
                lines.push(Line::from(format!(
                    "Mono L+R     {med:+.1} (min {min:+.1})"
                )));
            }
            lines.push(Line::from(format!(
                "L-R phase    {:.0}°",
                raw.lr_bass_phase_deg
            )));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Press ↓ to inspect EQ filters.",
            Style::default().fg(Color::Gray),
        )));
        frame.render_widget(
            Paragraph::new(Text::from(lines)).block(panel("Details & Tune")),
            area,
        );
        return;
    };

    lines.push(Line::from(""));
    let lat_note = if design.eq.latency_ms() < 1.0 {
        "0 ms".to_owned()
    } else {
        format!("{:.0} ms (music)", design.eq.latency_ms())
    };
    lines.push(Line::from(Span::styled(
        format!("{} · {lat_note}", method.label()),
        Style::default().fg(ACCENT).bold(),
    )));
    lines.push(Line::from(format!(
        "Preamp {:.1} dB · Bal {:+.1} dB",
        design.eq.preamp_db, design.imbalance_db
    )));
    if let Some(v) = active_verified {
        if let Some([ml, mr]) = v.score.pred_match_db {
            let col = if ml.max(mr) > PRED_WARN_DB {
                Color::Yellow
            } else {
                Color::Green
            };
            let warn_tag = if ml.max(mr) > PRED_WARN_DB { " !" } else { "" };
            let legacy_tag = if v.legacy { " (earlier)" } else { "" };
            lines.push(Line::from(Span::styled(
                format!("Mic match    {ml:.1}/{mr:.1} dB{warn_tag}{legacy_tag}"),
                Style::default().fg(col),
            )));
        }
        if let Some((med, min)) = v.score.mono_lr_db {
            lines.push(Line::from(format!(
                "Mono L+R     {med:+.1} (min {min:+.1}) · {:.0}°",
                v.score.lr_bass_phase_deg
            )));
        }
    }

    if let Some(fir) = &design.eq.fir {
        for &c in shown {
            lines.extend(channel_block(
                design,
                c,
                shown.len() > 1,
                active_verified,
                gfx,
            ));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!("FIR {} taps ({:.1} ms)", fir.taps(), fir.latency_ms()),
            Style::default().fg(Color::Cyan).bold(),
        )));
        lines.push(Line::from(Span::styled(
            if fir.latency_ms() < 1.0 {
                "Zero pre-ringing · 0 ms delay"
            } else {
                "Crossover + L/R phase aligned"
            },
            Style::default().fg(Color::Gray),
        )));
        if fir.latency_ms() >= 1.0 {
            lines.push(Line::from(Span::styled(
                "43 ms lip-sync lag for video/games",
                Style::default().fg(Color::Yellow),
            )));
        }
    } else {
        let blocks: Vec<Vec<Line<'_>>> = shown
            .iter()
            .map(|&c| channel_block(design, c, shown.len() > 1, active_verified, gfx))
            .collect();
        let used = lines.len() + blocks.iter().map(Vec::len).sum::<usize>();
        let room = usize::from(area.height.saturating_sub(2)).saturating_sub(used) / shown.len();
        let scroll = app.compare.filter_scroll;
        for (&c, block) in shown.iter().zip(blocks) {
            lines.extend(block);
            let filters = &design.channels[c].filters;
            if filters.is_empty() {
                lines.push(Line::from("  (no correction needed)"));
                continue;
            }
            let start = scroll.min(filters.len().saturating_sub(1));
            let remaining = filters.len().saturating_sub(start);
            let need_more_line = remaining > room || start > 0;
            let fits = if need_more_line {
                room.saturating_sub(1)
            } else {
                remaining
            };
            for f in filters.iter().skip(start).take(fits) {
                let color = if f.kind == FilterKind::AllPass {
                    Color::Cyan
                } else if f.gain < 0.0 {
                    Color::LightRed
                } else {
                    Color::LightGreen
                };
                let tag = f.kind.short_tag();
                let row = if f.kind == FilterKind::AllPass {
                    format!("{:>7.1} Hz  phase {:>5.2} {tag}", f.freq, f.q)
                } else if tag.is_empty() {
                    format!("{:>7.1} Hz {:>+5.1} dB {:>5.2}", f.freq, f.gain, f.q)
                } else {
                    format!("{:>7.1} Hz {:>+5.1} dB {:>5.2} {tag}", f.freq, f.gain, f.q)
                };
                lines.push(Line::from(Span::styled(row, Style::default().fg(color))));
            }
            if need_more_line {
                let hidden = filters.len().saturating_sub(start + fits);
                let note = if start > 0 && hidden > 0 {
                    format!("  ↑{start} / +{hidden} more ([/] scroll)")
                } else if hidden > 0 {
                    format!("  + {hidden} more ([/] or Tab)")
                } else {
                    format!("  ↑{start} above ([ scroll)")
                };
                lines.push(Line::from(Span::styled(
                    note,
                    Style::default().fg(Color::Gray),
                )));
            }
        }
    }

    frame.render_widget(
        Paragraph::new(Text::from(lines)).block(panel("Details & Tune")),
        area,
    );
}

fn channel_block(
    design: &Design,
    c: usize,
    named: bool,
    verified: Option<&VerifiedEntry>,
    gfx: &Graphics,
) -> Vec<Line<'static>> {
    let ch = &design.channels[c];
    let mut lines = vec![Line::from("")];
    if named {
        let (name, series) = if c == 0 {
            ("Left", Series::Left)
        } else {
            ("Right", Series::Right)
        };
        lines.push(Line::from(Span::styled(
            name,
            Style::default().fg(series.color(gfx)).bold(),
        )));
    }
    let cuts_note = if ch.target.roll_off.is_empty() {
        String::new()
    } else {
        format!(" (cuts {:.0})", ch.target.cut_floor_hz())
    };
    lines.push(Line::from(format!(
        "Band {:.0}–{:.0} Hz{cuts_note}",
        ch.target.low_hz, ch.target.high_hz
    )));
    let mut rms_spans = vec![
        Span::raw("RMS  "),
        Span::styled(
            format!("{:.1}", ch.rms_before_db),
            Style::default().fg(Series::Measured.color(gfx)),
        ),
        Span::raw(" → "),
        Span::styled(
            format!("{:.1}", ch.rms_after_db),
            Style::default().fg(Series::Predicted.color(gfx)).bold(),
        ),
    ];
    if let Some(v) = verified {
        rms_spans.push(Span::raw(" → "));
        rms_spans.push(Span::styled(
            format!("{:.1} dB", v.score.rms_target_db[c]),
            Style::default().fg(Series::Verified.color(gfx)).bold(),
        ));
    } else {
        rms_spans.push(Span::raw(" dB"));
    }
    if design.eq.trim_db[c].abs() >= 0.05 {
        rms_spans.push(Span::raw(format!("  trim {:.1}", design.eq.trim_db[c])));
    }
    lines.push(Line::from(rms_spans));
    if !design.eq.is_fir() {
        lines.push(Line::from(Span::styled(
            "   Freq      Gain     Q",
            Style::default().bold(),
        )));
    }
    lines
}

/// Frequency-response curves for channel `c` on the Compare screen: raw + target + predicted
/// (and verified when measured, or live mid-verification sweep when sweeping).
fn compare_response_curves(
    app: &App,
    c: usize,
    active_method: Option<(CorrectionMethod, &Design, &MethodScore)>,
    active_verified: Option<&VerifiedEntry>,
) -> Vec<Curve> {
    let Some(r) = &app.measure.responses[c] else {
        return Vec::new();
    };
    let use_pos1 = active_verified.is_some();
    let raw_disp = if use_pos1 {
        r.positions_display.first().unwrap_or(&r.display)
    } else {
        &r.display
    };
    let Some((_, design, _)) = active_method else {
        let mut curves = vec![Curve::new(
            "measured",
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

    let target = design.display_target(c);
    let eq = design.eq.shape_db(c, &raw_disp.freqs);
    let predicted: Vec<f64> = raw_disp
        .db
        .iter()
        .zip(&eq)
        .map(|(m, e)| m + e + design.eq.trim_db[c])
        .collect();
    let target_db: Vec<f64> = raw_disp.freqs.iter().map(|&f| target.db_at(f)).collect();
    let mut curves = vec![
        Curve::new("measured", Series::Measured, &raw_disp.freqs, &raw_disp.db),
        Curve::new("target", Series::Target, &raw_disp.freqs, &target_db),
        Curve::new("predicted", Series::Predicted, &raw_disp.freqs, &predicted),
    ];
    if let Some(v) = active_verified {
        let vd = &v.verify[c].display;
        let offset = mean_diff(&predicted, &vd.db, &raw_disp.freqs, &target);
        let shifted: Vec<f64> = vd.db.iter().map(|d| d + offset).collect();
        curves.push(Curve::new(
            "verified",
            Series::Verified,
            &vd.freqs,
            &shifted,
        ));
    }
    curves
}

/// Locked response Y-axis range across Raw + all 3 designs (and verified curve if active), so
/// stepping `↑/↓` across rows keeps curves visually pinned in place.
fn locked_response_range(app: &App, active_verified: Option<&VerifiedEntry>) -> (f64, f64) {
    let mut curves = Vec::new();
    for c in 0..2 {
        if let Some(r) = &app.measure.responses[c] {
            let d = &r.display;
            curves.push(Curve::new("", Series::Measured, &d.freqs, &d.db));
            if let Some((_, first_d, _)) = app.compare.designs.first() {
                let target = first_d.display_target(c);
                let tdb: Vec<f64> = d.freqs.iter().map(|&f| target.db_at(f)).collect();
                curves.push(Curve::new("", Series::Target, &d.freqs, &tdb));
            }
        }
    }
    if let Some(v) = active_verified
        && let Some((m, d, s)) = app.compare.highlighted_design()
    {
        for c in 0..2 {
            curves.extend(compare_response_curves(app, c, Some((m, d, s)), Some(v)));
        }
    }
    plot::y_range(&curves, plot::FULL)
}

fn locked_eq_range(app: &App, design: &Design) -> (f64, f64) {
    let mut lo = -6.0_f64;
    let mut hi = 6.0_f64;
    for c in 0..2 {
        let (_, r) = eq_curves_of(design, c);
        lo = lo.min(r.0);
        hi = hi.max(r.1);
    }
    // Also consider other designs' total EQ extrema so stepping ↑/↓ keeps the scale smooth.
    let freqs = crate::dsp::spectrum::grid();
    for (_, d, _) in &app.compare.designs {
        for c in 0..2 {
            for v in d.eq.total_response_db(c, &freqs) {
                lo = lo.min(v);
                hi = hi.max(v);
            }
        }
    }
    ((lo / 3.0).floor() * 3.0, (hi / 3.0).ceil() * 3.0)
}

fn eq_curves_of(design: &Design, c: usize) -> (Vec<Curve>, (f64, f64)) {
    if design.eq.is_fir() {
        fir_curves(&design.eq, c)
    } else {
        filter_curves(
            &design.channels[c].filters,
            design.eq.trim_db[c] + design.eq.preamp_db,
        )
    }
}

/// Each filter's own curve and the whole equalizer (filters plus `offset_db`: preamp and trim),
/// on a log grid, with a dB range that fits them (at least ±6 dB).
fn filter_curves(filters: &[crate::eq::Filter], offset_db: f64) -> (Vec<Curve>, (f64, f64)) {
    let freqs = crate::dsp::spectrum::grid();
    let mut curves = Vec::new();
    let (mut cut_labelled, mut boost_labelled) = (false, false);
    for f in filters {
        if f.kind == FilterKind::AllPass {
            continue;
        }
        let db = response_db(std::slice::from_ref(f), &freqs);
        let (series, label) = if f.gain < 0.0 {
            let first = !std::mem::replace(&mut cut_labelled, true);
            (Series::Cut, if first { "cuts" } else { "" })
        } else {
            let first = !std::mem::replace(&mut boost_labelled, true);
            (Series::Boost, if first { "boosts" } else { "" })
        };
        curves.push(Curve::new(label, series, &freqs, &db));
    }
    let total: Vec<f64> = response_db(filters, &freqs)
        .into_iter()
        .map(|d| d + offset_db)
        .collect();
    let (lo, hi) = curves
        .iter()
        .flat_map(|c| c.points.iter().map(|p| p.1))
        .chain(total.iter().copied())
        .fold((-6.0f64, 6.0f64), |(lo, hi), d| (lo.min(d), hi.max(d)));
    curves.push(Curve::new(
        "whole EQ with preamp",
        Series::Eq,
        &freqs,
        &total,
    ));
    let range = ((lo / 3.0).floor() * 3.0, (hi / 3.0).ceil() * 3.0);
    (curves, range)
}

/// Whole FIR equalizer curve (including preamp and channel trim) on the log grid.
fn fir_curves(eq: &crate::eq::EqSet, channel: usize) -> (Vec<Curve>, (f64, f64)) {
    let freqs = crate::dsp::spectrum::grid();
    let total = eq.total_response_db(channel, &freqs);
    let (lo, hi) = total
        .iter()
        .copied()
        .fold((-6.0f64, 6.0f64), |(lo, hi), d| (lo.min(d), hi.max(d)));
    let curves = vec![Curve::new(
        "whole FIR with preamp",
        Series::Eq,
        &freqs,
        &total,
    )];
    let range = ((lo / 3.0).floor() * 3.0, (hi / 3.0).ceil() * 3.0);
    (curves, range)
}

fn mean_diff(a: &[f64], b: &[f64], freqs: &[f64], target: &crate::eq::target::Target) -> f64 {
    let (sum, n) = a
        .iter()
        .zip(b)
        .zip(freqs)
        .filter(|(_, f)| target.in_range(**f))
        .fold((0.0, 0usize), |(s, n), ((x, y), _)| (s + x - y, n + 1));
    if n == 0 { 0.0 } else { sum / n as f64 }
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

fn bar_span(filled: usize, color: Color, solid: bool) -> Span<'static> {
    let filled = filled.min(5);
    let on = if solid { '█' } else { '▒' };
    let mut s = String::with_capacity(15);
    for _ in 0..filled {
        s.push(on);
    }
    for _ in filled..5 {
        s.push('░');
    }
    Span::styled(s, Style::default().fg(color))
}
