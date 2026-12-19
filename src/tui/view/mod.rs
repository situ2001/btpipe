mod devices;
mod hal;
mod menu;
mod playback;
mod settings;
mod spectrum;
mod trends;

use super::{
    app::{Active, App, Phase},
    bindings::{Action, Context},
    process::Operation,
};
use crate::{audio::capture::Input, bluetooth::Backend, keyboards::Registry};
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Padding, Paragraph},
};

const ACCENT: Color = Color::Cyan;
const LABEL_WIDTH: usize = 12;

pub(super) fn render(frame: &mut Frame, app: &mut App, registry: &Registry<Context, Action>) {
    let context = app.key_context();
    let footer_lines = footer_lines(app, registry, context, frame.area().width);
    let footer_height = u16::try_from(footer_lines.len().clamp(1, 3)).unwrap_or(3);
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(footer_height),
    ])
    .areas(frame.area());

    render_header(frame, header, app, context);

    let show_trends = app.active.is_some() || app.trends.has_samples();
    let show_spectrum = app
        .active
        .as_ref()
        .is_some_and(|active| active.target_kbps.is_some());
    let (devices_area, playback_area, bottom) = split_body(body, show_trends, show_spectrum);
    let devices_focused = matches!(
        context,
        Context::Devices | Context::Takeover | Context::DevicesUnavailable
    );
    devices::render(
        frame,
        devices_area,
        &mut app.devices,
        app.active.as_ref(),
        app.last_takeover.as_deref(),
        devices_focused,
    );
    playback::render(frame, playback_area, app);
    if let Some((spectrum_area, trend_areas)) = bottom {
        if let (Some(area), Some(active)) = (spectrum_area, &app.active) {
            spectrum::render(
                frame,
                area,
                &active.meter,
                active.options.stream.sample_rate.hz(),
            );
        }
        trends::render(frame, trend_areas, &app.trends);
    }

    frame.render_widget(Paragraph::new(footer_lines), footer);
    if let Some(dialog) = &app.dialog {
        hal::render(frame, body, dialog);
    } else if let Some(menu) = app.menu() {
        menu::render(frame, body, menu);
    }
}

fn render_header(frame: &mut Frame, area: Rect, app: &App, context: Context) {
    let [title, summary, actions] = Layout::horizontal([
        Constraint::Length(11),
        Constraint::Fill(1),
        Constraint::Length(16),
    ])
    .areas(area);

    frame.render_widget(Line::from(" btpipe").bold().fg(ACCENT), title);

    if summary.width >= 26 {
        let options = app
            .active
            .as_ref()
            .map_or_else(|| app.options(), |active| active.options);
        let input = match options.input {
            Input::Hal => "HAL",
            Input::Tap => "Process Tap",
        };
        let (backend, takeover) = match options.backend {
            Backend::Public => ("Public", false),
            Backend::ClassicXpc { takeover } => ("Classic XPC", takeover),
        };
        let mut spans = vec![
            Span::raw(input).fg(Color::Gray),
            Span::raw(" · ").dark_gray(),
            Span::raw(backend).fg(Color::Gray),
        ];
        if takeover {
            spans.extend([
                Span::raw(" · ").dark_gray(),
                Span::raw("Takeover").fg(ACCENT),
            ]);
        }
        frame.render_widget(Line::from(spans).centered(), summary);
    }

    let actions_label = match context {
        Context::MoreActions | Context::Menu => Line::from(" › More actions ")
            .fg(Color::Black)
            .bg(ACCENT)
            .bold(),
        _ => Line::from("   More actions ").fg(Color::Gray),
    };
    frame.render_widget(actions_label, actions);
}

type BottomAreas = (Option<Rect>, [Rect; 2]);

fn split_body(
    body: Rect,
    show_trends: bool,
    show_spectrum: bool,
) -> (Rect, Rect, Option<BottomAreas>) {
    if body.width >= 56 {
        let (main_area, bottom) = if show_trends && body.height >= 16 {
            let chart_height = (body.height / 3).clamp(6, 10);
            let [main_area, charts] =
                Layout::vertical([Constraint::Fill(1), Constraint::Length(chart_height)])
                    .areas(body);
            let bottom = if show_spectrum && body.width >= 72 {
                let [spec, rate, submit] = Layout::horizontal([
                    Constraint::Fill(1),
                    Constraint::Fill(1),
                    Constraint::Fill(1),
                ])
                .areas(charts);
                (Some(spec), [rate, submit])
            } else {
                let areas =
                    Layout::horizontal([Constraint::Fill(1), Constraint::Fill(1)]).areas(charts);
                (None, areas)
            };
            (main_area, Some(bottom))
        } else {
            (body, None)
        };
        let [devices_area, playback_area] =
            Layout::horizontal([Constraint::Percentage(40), Constraint::Percentage(60)])
                .areas(main_area);
        return (devices_area, playback_area, bottom);
    }

    if show_trends && body.height >= 18 {
        let [devices_area, playback_area, charts] = Layout::vertical([
            Constraint::Fill(2),
            Constraint::Fill(3),
            Constraint::Length(6),
        ])
        .areas(body);
        let trend_areas =
            Layout::horizontal([Constraint::Fill(1), Constraint::Fill(1)]).areas(charts);
        return (devices_area, playback_area, Some((None, trend_areas)));
    }

    let [devices_area, playback_area] =
        Layout::vertical([Constraint::Fill(2), Constraint::Fill(3)]).areas(body);
    (devices_area, playback_area, None)
}

fn footer_lines(
    app: &App,
    registry: &Registry<Context, Action>,
    context: Context,
    width: u16,
) -> Vec<Line<'static>> {
    if app.quitting() {
        let text = if app.active.is_some() {
            " Stopping worker...  Ctrl+C to force quit"
        } else {
            " Finishing current operation..."
        };
        return vec![Line::from(text).fg(Color::Yellow)];
    }
    let max_width = usize::from(width.max(1));
    let mut lines = Vec::new();
    let mut current = vec![Span::raw(" ")];
    let mut current_width = 1usize;

    for (keys, hint) in registry.hints(context) {
        let item_width = keys.chars().count() + 1 + hint.len();
        let separator = if current.len() > 1 { 3 } else { 0 };
        if current.len() > 1 && current_width + separator + item_width > max_width {
            lines.push(Line::from(current));
            current = vec![Span::raw(" ")];
            current_width = 1;
        } else if separator > 0 {
            current.push(Span::raw("   "));
            current_width += separator;
        }
        current.push(Span::raw(keys).fg(ACCENT).bold());
        current.push(Span::raw(format!(" {hint}")).fg(Color::Gray));
        current_width += item_width;
    }
    lines.push(Line::from(current));
    lines
}

fn active_badge(active: &Active) -> Span<'static> {
    let (label, color) = match (active.operation, &active.phase) {
        (Operation::Probe, _) => ("● Probing LDAC", ACCENT),
        (_, Phase::Reconnecting(_)) => ("● Reconnecting…", Color::Yellow),
        (_, Phase::Connecting) => ("● Connecting", ACCENT),
        (_, Phase::Negotiating) => ("● Negotiating LDAC", ACCENT),
        (_, Phase::Configured) => ("● Opening audio", ACCENT),
        (_, Phase::StartingTap) => ("● Starting Process Tap", Color::Yellow),
        (_, Phase::WaitingForAudio(_)) => ("● Waiting for audio", Color::Yellow),
        (_, Phase::Suspended) => ("● Suspended", Color::Yellow),
        (Operation::Test, Phase::Sending) => ("● Test tone", Color::Green),
        (_, Phase::Sending) => ("● Streaming", Color::Green),
        (_, Phase::Closed) => ("○ Stream closed", Color::Gray),
        (_, Phase::Stopping) => ("● Stopping", Color::Yellow),
    };
    Span::raw(label).fg(color)
}

fn panel(title: &str) -> Block<'_> {
    Block::bordered()
        .title(Line::from(title).bold())
        .border_style(Style::new().fg(Color::DarkGray))
}

fn padded_panel(title: &str) -> Block<'_> {
    panel(title).padding(Padding::horizontal(1))
}

fn labeled<'a>(label: &'a str, value: impl Into<Span<'a>>) -> Line<'a> {
    Line::from(vec![
        Span::raw(format!("  {label:<LABEL_WIDTH$}")).fg(Color::DarkGray),
        value.into(),
    ])
}

fn terminal_text(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::{Menu, MenuItem};
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn split_body_collapses_trends_when_idle_and_expands_full_width_when_active() {
        let body = Rect::new(0, 1, 80, 22);
        let (devices, playback, bottom) = split_body(body, false, false);
        assert!(bottom.is_none());
        assert_eq!(devices.height, 22);
        assert_eq!(playback.height, 22);

        let (devices, playback, bottom) = split_body(body, true, true);
        let Some((Some(spectrum), [rate_chart, submit_chart])) = bottom else {
            panic!("expected spectrum and trend chart areas when active");
        };
        assert_eq!(spectrum.y, rate_chart.y);
        assert_eq!(rate_chart.y, submit_chart.y);
        assert_eq!(spectrum.width + rate_chart.width + submit_chart.width, body.width);
        assert_eq!(devices.height, playback.height);
        assert_eq!(devices.height + rate_chart.height, body.height);
    }

    #[test]
    fn menu_renders_inline_toggle_values() {
        let menu = Menu {
            items: vec![
                MenuItem {
                    label: "Audio input",
                    value: Some("HAL"),
                    action: Action::SwitchInput,
                },
                MenuItem {
                    label: "Takeover",
                    value: Some("On"),
                    action: Action::ToggleTakeover,
                },
            ],
            selected: 1,
        };
        let Ok(mut terminal) = Terminal::new(TestBackend::new(60, 12));
        let Ok(_) = terminal.draw(|frame| menu::render(frame, frame.area(), menu));
        let rendered: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(rendered.contains("Audio input"));
        assert!(rendered.contains("HAL"));
        assert!(rendered.contains("Takeover"));
        assert!(rendered.contains("On"));
    }
}
