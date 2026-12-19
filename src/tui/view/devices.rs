use super::{ACCENT, padded_panel, terminal_text};
use crate::tui::{
    app::{Active, Phase},
    devices::Devices,
    process::Operation,
};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Style, Stylize},
    text::{Line, Span},
    widgets::{HighlightSpacing, List, ListItem, Paragraph, Wrap},
};

pub(super) fn render(
    frame: &mut Frame,
    area: Rect,
    devices: &mut Devices,
    active: Option<&Active>,
    last_takeover: Option<&str>,
    focused: bool,
) {
    let visible_rows = usize::from(area.height.saturating_sub(2));
    let title = match devices.list.selected() {
        Some(index) if devices.entries.len() * 2 > visible_rows => {
            format!(" Bluetooth ({}/{}) ", index + 1, devices.entries.len())
        }
        _ => " Bluetooth ".to_owned(),
    };
    let block = if focused {
        padded_panel(&title).border_style(Style::new().fg(ACCENT))
    } else {
        padded_panel(&title)
    };
    if devices.entries.is_empty() {
        let text = devices
            .error
            .as_deref()
            .unwrap_or("No paired or connected Bluetooth devices.");
        frame.render_widget(
            Paragraph::new(terminal_text(text))
                .wrap(Wrap { trim: true })
                .block(block),
            area,
        );
        return;
    }
    let active_address = active.map(|session| session.device.normalized_address());
    let rows = devices.entries.iter().map(|device| {
        let name = if device.name.is_empty() {
            &device.address
        } else {
            &device.name
        };
        let is_active = active_address
            .as_deref()
            .is_some_and(|address| address == device.normalized_address());
        let status = if is_active && let Some(session) = active {
            active_badge(session)
        } else {
            match (device.connected, device.paired) {
                (true, true) => Span::raw("● Connected").fg(Color::Green),
                (true, false) => Span::raw("● Pair in Settings").fg(Color::Yellow),
                (false, _) => Span::raw("○ Disconnected").fg(Color::DarkGray),
            }
        };
        let mut details = vec![status];
        if !is_active
            && last_takeover.is_some_and(|address| address == device.normalized_address())
        {
            details.push(Span::raw("  Last used").fg(ACCENT));
        }
        ListItem::new(vec![Line::from(terminal_text(name)), Line::from(details)])
    });
    let highlight = if focused {
        Style::new().fg(ACCENT).bold()
    } else {
        Style::new().bold()
    };
    let list = List::new(rows)
        .block(block)
        .highlight_symbol("› ")
        .highlight_spacing(HighlightSpacing::Always)
        .highlight_style(highlight);
    frame.render_stateful_widget(list, area, &mut devices.list);
}

fn active_badge(active: &Active) -> Span<'static> {
    if active.operation == Operation::Probe {
        return Span::raw("● Probing").fg(ACCENT);
    }
    match active.phase {
        Phase::Sending if active.operation == Operation::Test => {
            Span::raw("● Test tone").fg(Color::Green)
        }
        Phase::Sending => Span::raw("● Streaming").fg(Color::Green),
        Phase::WaitingForAudio(_) => Span::raw("● Waiting for audio").fg(Color::Yellow),
        Phase::Suspended => Span::raw("● Suspended").fg(Color::Yellow),
        Phase::Reconnecting(_) => Span::raw("● Reconnecting…").fg(Color::Yellow),
        Phase::Stopping => Span::raw("● Stopping").fg(Color::Yellow),
        _ => Span::raw("● Connecting").fg(ACCENT),
    }
}
