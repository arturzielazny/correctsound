//! Renders the wizard with ratatui.

pub mod bignum;
pub mod cells;
mod compare;
mod decay;
pub mod graphics;
pub mod info;
mod level;
mod measure;
mod placement;
pub mod plot;
mod presets;
pub mod raster;
mod room;
mod setup;
pub mod theme;
#[cfg(feature = "window")]
pub mod window;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};

use crate::app::{App, LevelPhase, Overlay, Step};
use graphics::Graphics;

const ACCENT: Color = Color::Cyan;

/// Draws the whole screen.
pub fn draw(frame: &mut Frame<'_>, app: &App, gfx: &mut Graphics) {
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(8),
        Constraint::Length(3),
    ])
    .areas(frame.area());
    draw_header(frame, header, app);
    // `D`'s question takes the step's place until the next key (even over an overlay).
    if let Some(found) = &app.compare.delete_confirm {
        frame.render_widget(ratatui::widgets::Clear, body);
        compare::delete_presets(frame, body, app, found);
        draw_footer(frame, footer, app);
        return;
    }
    // An open overlay covers the whole body: the step under it is not drawn (its charts
    // would be worked out and sent for nothing).
    if let Some(overlay) = app.overlay {
        draw_overlay(frame, body, app, overlay, gfx);
        draw_footer(frame, footer, app);
        return;
    }
    match app.step {
        Step::Setup => setup::setup(frame, body, app),
        Step::Level => level::level(frame, body, app),
        Step::Measure => measure::measure(frame, body, app, gfx),
        Step::Compare => compare::compare(frame, body, app, gfx),
    }
    draw_footer(frame, footer, app);
}

/// The info, curiosities or decay screen over the step's body.
fn draw_overlay(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    overlay: Overlay,
    gfx: &mut Graphics,
) {
    let (title, lines) = match overlay {
        Overlay::Decay => {
            frame.render_widget(ratatui::widgets::Clear, area);
            decay::decay(frame, area, app, gfx);
            return;
        }
        Overlay::Room => {
            frame.render_widget(ratatui::widgets::Clear, area);
            room::draw(frame, area, app, gfx);
            return;
        }
        Overlay::Presets => {
            frame.render_widget(ratatui::widgets::Clear, area);
            presets::draw(frame, area, app);
            return;
        }
        Overlay::Info { technical } => (
            if technical {
                "How it works: technical"
            } else {
                "How it works"
            },
            info::lines(technical),
        ),
        Overlay::Curiosities => ("Curiosities", curiosity_lines(app)),
    };
    frame.render_widget(ratatui::widgets::Clear, area);
    frame.render_widget(
        Paragraph::new(lines)
            .block(panel(title))
            .wrap(Wrap { trim: true })
            .scroll((app.overlay_scroll, 0)),
        area,
    );
}

fn curiosity_lines(app: &App) -> Vec<Line<'static>> {
    let mut lines = vec![Line::from(Span::styled(
        "What the measurement says about your room and speakers. None of it changes the EQ.",
        Style::default().fg(Color::Gray),
    ))];
    for section in &app.curiosities {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            section.title,
            Style::default().bold(),
        )));
        for l in &section.lines {
            lines.push(Line::from(format!("• {l}")));
        }
    }
    lines
}

fn draw_header(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let mut spans = vec![Span::styled(
        " CorrectSound ",
        Style::default().bold().fg(Color::Black).bg(ACCENT),
    )];
    if app.simulated() {
        spans.push(Span::styled(
            " SIMULATED ",
            Style::default().bold().fg(Color::Black).bg(Color::Magenta),
        ));
    }
    if app.options.presets_only {
        spans.push(Span::styled(
            " PRESETS ",
            Style::default().bold().fg(Color::Black).bg(Color::Green),
        ));
    }
    if app.reviewing() {
        let name = app
            .session_dir()
            .and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_default();
        spans.push(Span::styled(
            format!(" REVIEW {name} "),
            Style::default().bold().fg(Color::Black).bg(Color::Yellow),
        ));
    }
    spans.push(Span::raw("  "));
    for (i, step) in Step::ALL.iter().enumerate() {
        let label = format!("{} {}", i + 1, step.title());
        let style = if *step == app.step {
            Style::default()
                .bold()
                .fg(ACCENT)
                .add_modifier(Modifier::UNDERLINED)
        } else if *step < app.step {
            Style::default().fg(Color::Gray)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        spans.push(Span::styled(label, style));
        if i + 1 < Step::ALL.len() {
            spans.push(Span::styled(" › ", Style::default().fg(Color::DarkGray)));
        }
    }
    frame.render_widget(
        Paragraph::new(Line::from(spans)).block(Block::default().borders(Borders::BOTTOM)),
        area,
    );
}

/// The room screen's keys, as they apply now.
fn room_hints(app: &App) -> String {
    let r = &app.room;
    if !r.typing.is_empty() {
        return "Enter set   Backspace   Esc cancel".to_owned();
    }
    let mut keys = vec!["↑/↓ number", "←/→ ±5 cm", "or type metres"];
    keys.push("m mirror");
    if !r.showing_draft() {
        keys.push("n new room");
    }
    if r.entries().len() > 1 {
        keys.push("g/G rooms");
    }
    if !r.showing_draft() {
        match r.view {
            crate::app::room::PlanView::Mode => {
                keys.push("[ ] standing wave");
                keys.push("v where to sit");
            }
            crate::app::room::PlanView::Seats => keys.push("v standing waves"),
        }
    }
    keys.push("Tab speaker");
    if !r.showing_draft() {
        keys.push("x delete");
    }
    keys.push("Esc close");
    keys.join("   ")
}

fn hints(app: &App) -> String {
    if app.compare.delete_confirm.is_some() {
        return "y delete them   any other key keep them".to_owned();
    }
    if app.overlay == Some(Overlay::Room) {
        return room_hints(app);
    }
    if app.overlay == Some(Overlay::Presets) {
        if app.presets.confirm_delete.is_some() {
            return "x or y delete preset   any other key keep it".to_owned();
        }
        let close = if app.options.presets_only {
            "Esc/q quit"
        } else {
            "Esc close"
        };
        return format!(
            "↑/↓ preset   Tab output   Enter load   a assign   u unassign   f configure Flat/routing   x delete   D clean unused   r refresh   {close}"
        );
    }
    if let Some(overlay) = app.overlay {
        return match overlay {
            Overlay::Info { technical: false } => "↑/↓ scroll   m technical details   Esc close",
            Overlay::Info { technical: true } => "↑/↓ scroll   m plain version   Esc close",
            Overlay::Curiosities => "↑/↓ scroll   i how it works   Esc close",
            Overlay::Decay => "Tab channel   i how it works   Esc close",
            Overlay::Room | Overlay::Presets => "",
        }
        .to_owned();
    }
    if app.placement.is_some() {
        return if app.simulated() {
            "Space pin / unpin   m mode   Tab speaker   s pause   ←/→ move the simulated speakers   Esc done"
        } else {
            "Space pin / unpin   m mode (sweeps, fast)   Tab speaker   s pause   Esc done"
        }
        .to_owned();
    }
    let mut text = step_hints(app).to_owned();
    if !app.curiosities.is_empty() {
        text.push_str("   c curiosities");
    }
    if app.measure.positions.iter().any(|p| !p.is_empty()) && app.step >= Step::Measure {
        text.push_str("   w decay");
        if app.measure.responses.iter().all(Option::is_some) {
            text.push_str("   r room");
        }
    }
    text.push_str("   i info");
    text
}

fn step_hints(app: &App) -> &'static str {
    match app.step {
        Step::Setup if app.calibration_by_serial() => {
            "↑/↓ output   0–9 mic serial   Tab mic orientation   p presets   r refresh   Enter continue   q quit"
        }
        Step::Setup => "↑/↓ output   p presets   r refresh   Enter continue   q quit",
        Step::Level if app.level.phase == LevelPhase::Listening => {
            "Enter play the noise at the suggested level   Esc back"
        }
        Step::Level => {
            "↑/↓ output volume   Tab other channel   Space restart   l listen again   Enter continue   Esc back"
        }
        Step::Measure if app.measure.running() => "s stop",
        Step::Measure => {
            if app.measure.have_both() {
                "Enter continue   a add mic position   x clear   Tab channels   p placement   Esc back"
            } else if app.measure.missing_channel().is_some() {
                "Enter measure missing channel   x clear   Tab channels   p placement   Esc back"
            } else {
                "Enter measure   p placement   Esc back   q quit"
            }
        }
        Step::Compare if app.measure.running() || app.compare.verifying() => {
            "s stop   ↑/↓ inspect   Tab ch/L+R   d view"
        }
        Step::Compare if app.can_apply() && app.compare.audition_applied.is_some() => {
            "↑/↓ row   l switch/stop   u stop   a install   v verify   b all 3   d view   Tab ch/L+R   p/t/h/f tune   Enter/q done"
        }
        Step::Compare if app.can_apply() && app.compare.applied().is_some() => {
            "↑/↓ row   Space pick   l listen   v verify   b all 3   a install   u roll back   e export   o presets   D clean   d view   Tab ch/L+R   p/t/h/f tune   Enter/q keep"
        }
        Step::Compare if app.can_apply() => {
            "↑/↓ row   Space pick   l listen   v verify   b all 3   a install   e export   o presets   D clean   d view   Tab ch/L+R   p/t/h/f tune   Enter/q done"
        }
        Step::Compare => {
            "↑/↓ row   Space pick   e export all   d view   Tab ch/L+R   p/t/h/f tune   x defaults   Enter/q done"
        }
    }
}

fn draw_footer(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let mut lines = vec![Line::from(Span::styled(
        hints(app),
        Style::default().fg(Color::Gray),
    ))];
    if let Some(m) = &app.message {
        lines.push(Line::from(Span::styled(
            m.clone(),
            Style::default().fg(Color::LightRed),
        )));
    }
    frame.render_widget(
        Paragraph::new(lines)
            .block(Block::default().borders(Borders::TOP))
            .wrap(Wrap { trim: true }),
        area,
    );
}

fn panel(title: &str) -> Block<'_> {
    Block::default()
        .borders(Borders::ALL)
        .title(Span::styled(format!(" {title} "), Style::default().bold()))
}

fn ok(text: &str) -> Span<'static> {
    Span::styled(format!("✔ {text}"), Style::default().fg(Color::Green))
}

fn warn(text: &str) -> Span<'static> {
    Span::styled(format!("! {text}"), Style::default().fg(Color::Yellow))
}

fn bad(text: &str) -> Span<'static> {
    Span::styled(format!("✘ {text}"), Style::default().fg(Color::LightRed))
}
