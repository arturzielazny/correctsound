//! Draws the preset management screen: EQ host multi-output routing status, all output
//! presets with their live role, and a detail pane showing what the highlighted preset is for.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, ListState, Paragraph, Wrap};

use super::{ACCENT, bad, ok, panel, warn};
use crate::app::App;
use crate::platform::PresetEntry;
use crate::platform::preset_name::{self, PresetOrigin};

pub(super) fn draw(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let host = app.eq_host_name();
    if let Some(err) = &app.presets.error {
        let lines = vec![
            Line::from(bad(&format!("Could not read presets from {host}: {err}"))),
            Line::from(""),
            Line::from("Press r to try again, or Esc to close."),
        ];
        frame.render_widget(
            Paragraph::new(lines)
                .block(panel("Presets"))
                .wrap(Wrap { trim: true }),
            area,
        );
        return;
    }

    let status_lines = build_status_lines(app, host);
    let inner_w = usize::from(area.width.saturating_sub(2)).max(1);
    let status_rows: usize = status_lines
        .iter()
        .map(|l| (l.width() + inner_w / 10).div_ceil(inner_w).max(1))
        .sum();
    let top_h = u16::try_from(status_rows + 2)
        .unwrap_or(u16::MAX)
        .min(area.height / 2)
        .max(5);
    let [top, bottom] =
        Layout::vertical([Constraint::Length(top_h), Constraint::Min(6)]).areas(area);

    frame.render_widget(
        Paragraph::new(status_lines)
            .block(panel(&format!("{host} setup & output target")))
            .wrap(Wrap { trim: true }),
        top,
    );

    if area.width >= 105 {
        let [left, right] =
            Layout::horizontal([Constraint::Percentage(54), Constraint::Percentage(46)])
                .areas(bottom);
        draw_preset_list(frame, left, app, host);
        draw_preset_details(frame, right, app, host);
    } else {
        let detail_h = (bottom.height / 2).clamp(6, 12);
        let [list_area, detail_area] =
            Layout::vertical([Constraint::Min(5), Constraint::Length(detail_h)]).areas(bottom);
        draw_preset_list(frame, list_area, app, host);
        draw_preset_details(frame, detail_area, app, host);
    }
}

fn build_status_lines(app: &App, host: &str) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let status = &app.presets.catalog.status;
    if !app.eq_host_running() {
        lines.push(Line::from(warn(&format!(
            "{host} is not running right now — press f to configure and start it with the Flat fallback."
        ))));
    }
    for check in &status.checks {
        let text = format!("{}: {}", check.label, check.detail);
        lines.push(Line::from(if check.ok { ok(&text) } else { warn(&text) }));
    }
    if !status.ready {
        lines.push(Line::from(vec![
            Span::styled("  Press ", Style::default().fg(Color::Gray)),
            Span::styled("f", Style::default().fg(ACCENT).bold()),
            Span::styled(
                format!(
                    " to configure {host} automatically (follow system output, process streams, and create/enable the Flat fallback)."
                ),
                Style::default().fg(Color::Gray),
            ),
        ]));
    }
    let sink_count = app.devices.as_ref().map_or(0, |d| d.sinks.len());
    if let Some(sink) = app.presets_target_sink() {
        let switch_hint = if sink_count > 1 {
            " (Tab / ←/→)"
        } else {
            ""
        };
        lines.push(Line::from(vec![
            Span::styled(
                format!("  Output for a (assign){switch_hint}: "),
                Style::default().fg(Color::Gray),
            ),
            Span::styled(
                sink.description.clone(),
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            ),
        ]));
    }
    lines
}

fn draw_preset_list(frame: &mut Frame<'_>, area: Rect, app: &App, host: &str) {
    let presets = &app.presets.catalog.presets;
    let title = format!("Presets in {host} ({})", presets.len());
    if presets.is_empty() {
        let lines = vec![
            Line::from(Span::styled(
                format!("No output presets in {host} yet."),
                Style::default().fg(Color::Gray),
            )),
            Line::from(""),
            Line::from(vec![
                Span::raw("Press "),
                Span::styled("f", Style::default().fg(ACCENT).bold()),
                Span::raw(" to create the "),
                Span::styled("Flat", Style::default().bold()),
                Span::raw(" pass-through fallback preset and configure multi-output routing."),
            ]),
        ];
        frame.render_widget(
            Paragraph::new(lines)
                .block(panel(&title))
                .wrap(Wrap { trim: true }),
            area,
        );
        return;
    }

    let items: Vec<ListItem<'_>> = presets
        .iter()
        .map(|entry| ListItem::new(format_list_row(app, entry)))
        .collect();
    let mut state = ListState::default().with_selected(Some(app.presets.cursor));
    frame.render_stateful_widget(
        List::new(items)
            .block(panel(&title))
            .highlight_style(
                Style::default()
                    .fg(Color::Black)
                    .bg(ACCENT)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("› "),
        area,
        &mut state,
    );
}

fn format_list_row<'a>(app: &App, entry: &'a PresetEntry) -> Line<'a> {
    let mut spans = vec![Span::raw(entry.name.clone())];
    if entry.active {
        spans.push(Span::styled(
            "  [active]",
            Style::default().fg(Color::Green).bold(),
        ));
    }
    if entry.is_fallback {
        spans.push(Span::styled(
            "  [fallback]",
            Style::default().fg(Color::Cyan),
        ));
    }
    if !entry.autoloads.is_empty() {
        let targets: Vec<String> = entry
            .autoloads
            .iter()
            .map(|a| short_label(&a.target_label(), 30))
            .collect();
        spans.push(Span::styled(
            format!("  → {}", targets.join(", ")),
            Style::default().fg(Color::Yellow),
        ));
    } else if !entry.is_fallback {
        if let Some(where_for) = app.presets.measured_for.get(&entry.name) {
            spans.push(Span::styled(
                format!("  ({})", short_label(where_for, 26)),
                Style::default().fg(Color::DarkGray),
            ));
        } else if preset_name::is_own(&entry.name) && !entry.active {
            spans.push(Span::styled(
                "  (unused)",
                Style::default().fg(Color::DarkGray),
            ));
        }
    }
    Line::from(spans)
}

fn draw_preset_details(frame: &mut Frame<'_>, area: Rect, app: &App, host: &str) {
    let Some(entry) = app.presets.selected() else {
        frame.render_widget(
            Paragraph::new("Select or create a preset to see what it does.")
                .block(panel("What this preset is for"))
                .wrap(Wrap { trim: true }),
            area,
        );
        return;
    };

    let mut lines: Vec<Line<'_>> = Vec::new();
    lines.push(Line::from(vec![
        Span::styled("Preset: ", Style::default().fg(Color::Gray)),
        Span::styled(entry.name.clone(), Style::default().fg(Color::White).bold()),
    ]));

    // Origin & decoded method/date.
    let parsed = preset_name::parse_info(&entry.name);
    let origin_text = if entry.name == preset_name::FLAT {
        "Pass-through preset (clean audio without EQ)".to_owned()
    } else if let Some(info) = &parsed {
        match info.origin {
            PresetOrigin::Installed => match (info.install_number, info.date) {
                (Some(n), Some(d)) => {
                    format!("CorrectSound room correction · install #{n} · {d}")
                }
                (Some(n), None) => format!("CorrectSound room correction · install #{n}"),
                _ => "CorrectSound room correction".to_owned(),
            },
            PresetOrigin::Compare => "CorrectSound exported comparison preset".to_owned(),
            PresetOrigin::Listen => "CorrectSound temporary live-listening preset".to_owned(),
            PresetOrigin::Verify => "CorrectSound temporary verification preset".to_owned(),
        }
    } else {
        "Your own custom preset".to_owned()
    };
    lines.push(Line::from(vec![
        Span::styled("Origin: ", Style::default().fg(Color::Gray)),
        Span::raw(origin_text),
    ]));

    if let Some(label) = parsed.as_ref().and_then(|p| p.label.as_ref()) {
        lines.push(Line::from(vec![
            Span::styled("Tuning: ", Style::default().fg(Color::Gray)),
            Span::styled(label.clone(), Style::default().fg(ACCENT)),
        ]));
    }

    lines.push(Line::from(vec![
        Span::styled("Effects: ", Style::default().fg(Color::Gray)),
        Span::raw(entry.summary.clone()),
    ]));

    // What speaker/output it was measured for.
    let purpose = if entry.name == preset_name::FLAT {
        "All outputs without a room-correction preset of their own".to_owned()
    } else if let Some(where_for) = app.presets.measured_for.get(&entry.name) {
        where_for.clone()
    } else if !entry.autoloads.is_empty() {
        entry
            .autoloads
            .iter()
            .map(|a| a.target_label())
            .collect::<Vec<_>>()
            .join(", ")
    } else {
        "Not recorded".to_owned()
    };
    lines.push(Line::from(vec![
        Span::styled(
            if entry.name == preset_name::FLAT {
                "Used for: "
            } else {
                "Measured for: "
            },
            Style::default().fg(Color::Gray),
        ),
        Span::styled(purpose, Style::default().fg(Color::White)),
    ]));

    lines.push(Line::from(""));

    // Live autoload assignments.
    if entry.autoloads.is_empty() {
        if entry.is_fallback {
            lines.push(Line::from(ok(&format!(
                "Default fallback: {host} loads this whenever you switch to an output with no preset assigned."
            ))));
        } else if let Some(sink) = app.presets_target_sink() {
            lines.push(Line::from(vec![
                Span::styled("Autoload: ", Style::default().fg(Color::Gray)),
                Span::raw("none — press "),
                Span::styled("a", Style::default().fg(ACCENT).bold()),
                Span::raw(format!(" to load automatically on {}", sink.description)),
            ]));
        } else {
            lines.push(Line::from(Span::styled(
                "Autoload: not assigned to any output.",
                Style::default().fg(Color::Gray),
            )));
        }
    } else {
        lines.push(Line::from(Span::styled(
            "Loads automatically when you select:",
            Style::default().fg(Color::Gray),
        )));
        for auto in &entry.autoloads {
            lines.push(Line::from(vec![
                Span::styled("  • ", Style::default().fg(Color::Yellow)),
                Span::styled(auto.target_label(), Style::default().fg(Color::Yellow)),
            ]));
        }
    }

    if entry.active {
        lines.push(Line::from(ok(&format!("Currently active in {host}."))));
    }

    if app.presets.confirm_delete.as_deref() == Some(entry.name.as_str()) {
        lines.push(Line::from(""));
        lines.push(Line::from(bad(&format!(
            "Delete {}? Press x or y to confirm, or any other key to keep it.",
            entry.name
        ))));
    }

    frame.render_widget(
        Paragraph::new(lines)
            .block(panel("What this preset is for"))
            .wrap(Wrap { trim: true }),
        area,
    );
}

fn short_label(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_owned()
    } else {
        let kept: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{kept}…")
    }
}
