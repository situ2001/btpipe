mod devices;
mod dialog;
mod menu;
mod playback;
mod settings;
mod spectrum;
mod trends;

use super::{
    app::{Active, App, Phase},
    bindings::{Action, Context, HELP_CONTEXTS, HELP_LABEL},
    process::Operation,
};
use crate::{audio::capture::Input, keyboards::Registry};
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
    let width = frame.area().width;
    let summary = header_summary(app);
    let show_help = !app.quitting()
        && HELP_CONTEXTS.contains(&context)
        && usize::from(width)
            >= usize::from(TITLE_WIDTH + ACTIONS_WIDTH + HELP_WIDTH) + summary.width() + 2;
    let footer_lines = footer_lines(app, registry, context, width, show_help);
    let footer_height = u16::try_from(footer_lines.len().clamp(1, 3)).unwrap_or(3);
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(footer_height),
    ])
    .areas(frame.area());

    render_header(frame, header, summary, context, show_help);

    let show_trends = app.active.is_some() || app.trends.has_samples();
    let show_spectrum = app
        .active
        .as_ref()
        .is_some_and(|active| active.target_kbps.is_some());
    let (devices_area, playback_area, bottom) = split_body(body, show_trends, show_spectrum);
    let devices_focused = matches!(
        context,
        Context::Devices | Context::Takeover | Context::DevicesUnavailable | Context::NoDevices
    );
    devices::render(
        frame,
        devices_area,
        &mut app.devices,
        app.active.as_ref(),
        app.settings.last_takeover(),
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
        dialog::render(frame, body, dialog, app);
    } else if let Some(menu) = app.menu() {
        menu::render(frame, body, menu);
    }
}

const TITLE_WIDTH: u16 = 11;
const ACTIONS_WIDTH: u16 = 16;
const HELP_WIDTH: u16 = HELP_LABEL.len() as u16 + 5;

fn header_summary(app: &App) -> Line<'static> {
    let input = match app.settings.input {
        Input::Hal => "HAL",
        Input::Tap => "Process Tap",
    };
    let mut spans = vec![Span::raw(input).fg(Color::Gray)];
    let takeover = app
        .active
        .as_ref()
        .map_or(app.settings.takeover, |active| active.options.takeover);
    if takeover {
        spans.extend([
            Span::raw(" · ").dark_gray(),
            Span::raw("Takeover").fg(ACCENT),
        ]);
    }
    if app.awdl_unavailable() {
        spans.extend([
            Span::raw(" · ").dark_gray(),
            Span::raw("AWDL unavailable").yellow(),
        ]);
    } else if app.settings.pause_awdl() {
        spans.extend([
            Span::raw(" · ").dark_gray(),
            Span::raw("Pause AWDL").fg(ACCENT),
        ]);
    }
    Line::from(spans).centered()
}

fn render_header(
    frame: &mut Frame,
    area: Rect,
    summary: Line<'_>,
    context: Context,
    show_help: bool,
) {
    let [title, status, help, actions] = Layout::horizontal([
        Constraint::Length(TITLE_WIDTH),
        Constraint::Fill(1),
        Constraint::Length(if show_help { HELP_WIDTH } else { 0 }),
        Constraint::Length(ACTIONS_WIDTH),
    ])
    .areas(area);

    frame.render_widget(Line::from(" btpipe").bold().fg(ACCENT), title);
    if usize::from(status.width) >= summary.width() {
        frame.render_widget(summary, status);
    }
    if show_help {
        frame.render_widget(
            Line::from(vec![
                Span::raw("[?]").fg(ACCENT).bold(),
                Span::raw(format!(" {HELP_LABEL}")).fg(Color::Gray),
            ]),
            help,
        );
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
    help_in_header: bool,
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
        if help_in_header && hint == HELP_LABEL {
            continue;
        }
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
    let (label, color) = match (active.operation, active.phase()) {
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
        assert_eq!(
            spectrum.width + rate_chart.width + submit_chart.width,
            body.width
        );
        assert_eq!(devices.height, playback.height);
        assert_eq!(devices.height + rate_chart.height, body.height);
    }

    #[test]
    fn stutter_help_shows_the_shortcut_and_opens_the_bitrate_slider() -> std::io::Result<()> {
        use crate::tui::{bindings, settings::Slider};
        use crossterm::event::{KeyCode, KeyEvent};

        let mut app = App::new()?;
        app.devices.entries.push(crate::bluetooth::Device {
            name: "Headphones".into(),
            address: "fixture".into(),
            connected: true,
        });
        app.devices.list.select(Some(0));
        let registry = bindings::registry();
        let draw = |app: &mut App, width| {
            let Ok(mut terminal) = Terminal::new(TestBackend::new(width, 20));
            let Ok(_) = terminal.draw(|frame| render(frame, app, &registry));
            terminal
                .backend()
                .buffer()
                .content()
                .chunks(usize::from(width))
                .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n")
        };
        let wide = draw(&mut app, 80);
        assert!(
            wide.lines()
                .next()
                .is_some_and(|header| header.contains("[?] Audio stuttering?")
                    && header.contains("More actions"))
        );
        assert_eq!(wide.matches(HELP_LABEL).count(), 1);
        let narrow = draw(&mut app, 54);
        assert!(
            narrow
                .lines()
                .skip(1)
                .any(|line| line.contains("? Audio stuttering?"))
        );

        let help = KeyEvent::from(KeyCode::Char('?'));
        assert_eq!(
            registry.resolve(Context::Streaming, help),
            Some(Action::StutterHelp)
        );
        let Some(action) = registry.resolve(app.key_context(), help) else {
            panic!("missing help shortcut")
        };
        app.perform(action);
        assert!(registry.resolve(app.key_context(), help).is_none());
        let dialog = draw(&mut app, 80);
        assert!(dialog.contains("› Adjust bitrate"));
        assert!(dialog.contains("Pause AWDL"));
        assert!(dialog.contains("AirDrop"));
        app.perform(Action::ConfirmChoice);
        assert!(
            app.settings_editor
                .is_some_and(|editor| editor.focus == Slider::Bitrate)
        );
        Ok(())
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
