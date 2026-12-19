use super::{ACCENT, labeled, padded_panel, settings, terminal_text};
use crate::{
    audio::capture::Input,
    bluetooth::avdtp::Sink,
    playback::{VolumeState, telemetry::FLOOR_DB},
    tui::{
        app::{Active, App, MeterState, Phase},
        process::Operation,
        settings::format_rate,
    },
};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Style, Stylize},
    text::{Line, Span},
    widgets::{Paragraph, Wrap},
};

pub(super) fn render(frame: &mut Frame, area: Rect, app: &App) {
    let mut lines = Vec::new();
    if let Some(error) = &app.last_error {
        lines.push(
            Line::from(vec![
                Span::raw("Error  ").bold(),
                Span::raw(terminal_text(error)),
            ])
            .fg(Color::LightRed),
        );
        lines.push(Line::default());
    }

    let active_device = app.active.as_ref().map(|active| &active.device);
    if let Some(device) = active_device.or_else(|| app.devices.selected()) {
        let name = if device.name.is_empty() {
            &device.address
        } else {
            &device.name
        };
        lines.push(Line::from(terminal_text(name)).bold());
        let mut status = vec![status_badge(app.active.as_ref())];
        if let Some(active) = &app.active
            && active.target_kbps.is_some()
        {
            let elapsed = active.sent.as_secs();
            status.push(
                Span::raw(format!(
                    " {:02}:{:02}:{:02}",
                    elapsed / 3600,
                    elapsed / 60 % 60,
                    elapsed % 60
                ))
                .fg(Color::Gray),
            );
        }
        status.extend([
            Span::raw("  ·  ").dark_gray(),
            Span::raw(terminal_text(&device.address)).dark_gray(),
        ]);
        lines.push(Line::from(status));
        if let Some(active) = &app.active
            && let Phase::Reconnecting(reason) = &active.phase
        {
            lines.push(Line::from(terminal_text(reason)).fg(Color::Gray));
        }
    } else {
        lines.push(Line::from(status_badge(app.active.as_ref())));
    }

    lines.push(Line::default());

    let preview;
    let (sliders, editing) = match &app.settings_editor {
        Some(editor) => (editor, true),
        None => {
            preview = app.settings_preview();
            (&preview, false)
        }
    };
    let live_auto_kbps = (!editing)
        .then_some(app.active.as_ref())
        .flatten()
        .and_then(|active| {
            active
                .options
                .stream
                .bitrate
                .is_auto()
                .then_some(active.target_kbps)
                .flatten()
        });
    let inner_width = area.width.saturating_sub(4);
    lines.extend(settings::rows(sliders, editing, live_auto_kbps, inner_width));

    if let Some(active) = &app.active {
        if active.applying_settings {
            lines.push(Line::from("  Applying LDAC settings…").fg(Color::Yellow));
        }
        if app.settings_dirty()
            && let Some(target) = active.target_kbps
        {
            let config = active.options.stream;
            lines.push(labeled(
                "Playing",
                format!(
                    "LDAC {} / {} PCM / {target} kbps",
                    format_rate(config.sample_rate),
                    config.bit_depth.label()
                ),
            ));
        }
        let mut runtime = Vec::new();
        if matches!(
            active.phase,
            Phase::WaitingForAudio(Input::Hal) | Phase::Suspended
        ) && matches!(active.options.input, Input::Hal)
            && !active.options.auto_output
        {
            runtime.push(
                Line::from("  Select btpipe Output in Sound settings or your player.")
                    .fg(Color::Yellow),
            );
        } else if matches!(active.phase, Phase::StartingTap) {
            runtime.push(
                Line::from("  Allow System Audio Recording if macOS asks.").fg(Color::Yellow),
            );
        }
        if active.target_kbps.is_some() {
            if let Some(link) = link_line(active) {
                runtime.push(link);
            }
            if let Some(path) = signal_path_line(active) {
                runtime.push(path);
            }
            runtime.extend(level_meter_lines(&active.meter, inner_width));
        }
        if !runtime.is_empty() {
            lines.push(Line::default());
            lines.extend(runtime);
        }
    } else if let Some(sinks) = app.probe_result() {
        lines.push(Line::default());
        probe_lines(&mut lines, sinks);
    }

    if let Some(notice) = app.notice {
        lines.push(Line::default());
        lines.push(Line::from(format!("  {notice}")).fg(ACCENT));
    }

    let (title, border_color) = panel_chrome(app);
    let block = padded_panel(title).border_style(Style::new().fg(border_color));
    let inner = block.inner(area);
    let turbo = sliders.draft.bitrate.is_turbo();
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(block),
        area,
    );
    if turbo && let Some(bitrate_y) = find_bitrate_row(frame.buffer_mut(), inner) {
        settings::render_turbo_aura(frame.buffer_mut(), inner, bitrate_y, app.animation_secs());
    }
}

fn find_bitrate_row(buffer: &ratatui::buffer::Buffer, inner: Rect) -> Option<u16> {
    const LABEL: &str = "Bitrate";
    let start_x = inner.x.saturating_add(2);
    if usize::from(inner.right().saturating_sub(start_x)) < LABEL.len() {
        return None;
    }
    (inner.y..inner.bottom()).find(|&y| {
        LABEL
            .bytes()
            .enumerate()
            .all(|(offset, byte)| buffer[(start_x + offset as u16, y)].symbol().as_bytes() == [byte])
    })
}

fn panel_chrome(app: &App) -> (&'static str, Color) {
    if app.settings_dirty() {
        return (" Playback · unsaved ", Color::Yellow);
    }
    if app.settings_editor.is_some() {
        return (" Playback ", ACCENT);
    }
    let color = match &app.active {
        Some(active) if matches!(active.phase, Phase::Sending) => Color::Green,
        Some(_) => ACCENT,
        None => Color::DarkGray,
    };
    (" Playback ", color)
}

fn status_badge(active: Option<&Active>) -> Span<'static> {
    let Some(active) = active else {
        return Span::raw("○ Idle").fg(Color::DarkGray);
    };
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
    Span::raw(label).fg(color).bold()
}

fn signal_path_line(active: &Active) -> Option<Line<'static>> {
    if active.operation == Operation::Probe {
        return None;
    }
    let mut spans = vec![Span::raw(format!("  {:<12}", "Signal")).dark_gray()];
    if active.operation == Operation::Test {
        spans.push(Span::raw("440 Hz sine").fg(Color::Gray));
        return Some(Line::from(spans));
    }
    let source_hz = active.source_rate_hz?;
    let input = match active.options.input {
        Input::Hal => "HAL",
        Input::Tap => "Tap",
    };
    let source_rate = format_hz(source_hz);
    let direct = source_hz == active.options.stream.sample_rate.hz();
    spans.push(Span::raw(format!("{input} {source_rate}")).fg(Color::Gray));
    if direct {
        spans.extend([
            Span::raw(" · ").dark_gray(),
            Span::raw("Direct").fg(Color::Green).bold(),
        ]);
    } else {
        spans.extend([
            Span::raw(" → ").dark_gray(),
            Span::raw("Resampled").fg(Color::Yellow).bold(),
        ]);
    }
    if active.options.follow_rate {
        spans.extend([
            Span::raw(" · ").dark_gray(),
            Span::raw("Auto").fg(ACCENT),
        ]);
    }
    Some(Line::from(spans))
}

fn level_meter_lines(meter: &MeterState, inner_width: u16) -> Vec<Line<'static>> {
    if !meter.has_reading {
        return Vec::new();
    }
    let clip_badge = (meter.clip_count > 0).then(|| format!("CLIP {}", meter.clip_count));
    let clip_width = clip_badge.as_ref().map_or(0, |badge| badge.len() + 2);
    // Prefix: "  Level       " (14) + "L " (2) + " " (1) + "-60.0 dB" (8) = 25 columns.
    let bar_width = usize::from(inner_width)
        .saturating_sub(25 + clip_width)
        .min(24);
    let left_line = render_meter_channel(
        "Level",
        "L",
        meter.left_rms_db,
        meter.left_peak_db,
        meter.left_hold_db,
        bar_width,
        None,
    );
    let right_line = render_meter_channel(
        "",
        "R",
        meter.right_rms_db,
        meter.right_peak_db,
        meter.right_hold_db,
        bar_width,
        clip_badge.as_deref(),
    );
    vec![left_line, right_line]
}

const METER_YELLOW_DB: f32 = -12.0;
const METER_RED_DB: f32 = -1.0;

fn render_meter_channel(
    label: &str,
    channel: &str,
    rms_db: f32,
    peak_db: f32,
    hold_db: f32,
    bar_width: usize,
    clip_badge: Option<&str>,
) -> Line<'static> {
    let mut spans = vec![
        Span::raw(format!("  {label:<12}")).dark_gray(),
        Span::raw(format!("{channel} ")).fg(Color::Gray).bold(),
    ];
    if bar_width >= 8 {
        let rms_cells = db_to_cells(rms_db, bar_width);
        let peak_cells = db_to_cells(peak_db, bar_width);
        let hold_cell =
            (hold_db > FLOOR_DB + 0.5).then(|| db_to_cells(hold_db, bar_width).saturating_sub(1));
        for cell in 0..bar_width {
            let color = meter_cell_color(cell, bar_width);
            let (glyph, cell_color) = if hold_cell == Some(cell) && cell >= peak_cells {
                ("▎", color)
            } else if cell < rms_cells {
                ("█", color)
            } else if cell < peak_cells {
                ("▓", color)
            } else {
                ("░", Color::DarkGray)
            };
            spans.push(Span::raw(glyph).fg(cell_color));
        }
        spans.push(Span::raw(" "));
    }
    let readout = if peak_db <= FLOOR_DB + 0.05 {
        " -∞ dB".to_owned()
    } else {
        format!("{peak_db:>5.1} dB")
    };
    let readout_color = if peak_db >= METER_RED_DB {
        Color::LightRed
    } else if peak_db >= METER_YELLOW_DB {
        Color::Yellow
    } else {
        Color::Gray
    };
    spans.push(Span::raw(readout).fg(readout_color));
    if let Some(badge) = clip_badge {
        spans.extend([
            Span::raw("  "),
            Span::raw(badge.to_owned()).fg(Color::LightRed).bold(),
        ]);
    }
    Line::from(spans)
}

fn db_to_cells(db: f32, width: usize) -> usize {
    let normalized = ((db - FLOOR_DB) / -FLOOR_DB).clamp(0.0, 1.0);
    (normalized * width as f32).round() as usize
}

fn meter_cell_color(cell: usize, width: usize) -> Color {
    let db = FLOOR_DB + ((cell + 1) as f32 / width as f32) * -FLOOR_DB;
    if db >= METER_RED_DB {
        Color::LightRed
    } else if db >= METER_YELLOW_DB {
        Color::Yellow
    } else {
        Color::Green
    }
}

fn link_line(active: &Active) -> Option<Line<'static>> {
    let (Some(endpoint), Some(mtu)) = (active.endpoint, active.media_mtu) else {
        return None;
    };
    let mut spans = vec![
        Span::raw(format!("  {:<12}", "Link")).dark_gray(),
        Span::raw(format!("SEID {endpoint}")),
        Span::raw(" · ").dark_gray(),
        Span::raw(format!("MTU {mtu} B")),
    ];
    if let Some(tenths) = active.delay_tenths_ms {
        spans.extend([
            Span::raw(" · ").dark_gray(),
            Span::raw(format!("Delay {}", format_delay_ms(tenths))).fg(ACCENT),
        ]);
    }
    if let Some(volume) = active.volume {
        spans.push(Span::raw(" · ").dark_gray());
        match volume {
            VolumeState::Hardware { level } => {
                spans.push(Span::raw(format!("HW Vol {level}/127")).fg(Color::Green));
            }
            VolumeState::Software => {
                spans.push(Span::raw("SW Vol").fg(Color::Gray));
            }
        }
    }
    Some(Line::from(spans))
}

fn format_hz(hz: u32) -> String {
    if hz.is_multiple_of(1000) {
        format!("{} kHz", hz / 1000)
    } else {
        format!("{} kHz", f64::from(hz) / 1000.0)
    }
}

fn format_delay_ms(tenths_ms: u16) -> String {
    if tenths_ms.is_multiple_of(10) {
        format!("{} ms", tenths_ms / 10)
    } else {
        format!("{}.{} ms", tenths_ms / 10, tenths_ms % 10)
    }
}

fn probe_lines(lines: &mut Vec<Line<'_>>, sinks: &[Sink]) {
    if sinks.is_empty() {
        lines.push(labeled("Probe", Span::raw("No AVDTP endpoints").dark_gray()));
        return;
    }
    for sink in sinks {
        let status = if sink.busy { "in use" } else { "idle" };
        let seid = format!("SEID {}", sink.number());
        let (summary, color) = if sink.ldac.is_some() {
            let rates = sink.ldac_rate_labels();
            let modes = sink.ldac_channel_modes();
            let color = if modes.contains(&"Stereo") && !rates.is_empty() {
                Color::Green
            } else {
                Color::Yellow
            };
            let mut parts = Vec::new();
            if !rates.is_empty() {
                parts.push(format!("LDAC {} kHz", rates.join("/")));
            } else {
                parts.push("LDAC".to_owned());
            }
            if !modes.is_empty() {
                parts.push(modes.join(", "));
            }
            (parts.join(" · "), color)
        } else {
            ("Non-LDAC".to_owned(), Color::DarkGray)
        };
        lines.push(Line::from(vec![
            Span::raw(format!("  {seid:<12}")).dark_gray(),
            Span::raw(summary).fg(color),
            Span::raw(format!(" · {status}")).dark_gray(),
        ]));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playback::telemetry::LevelReading;
    use std::time::Instant;

    #[test]
    fn level_meter_renders_stereo_bars_and_clip_badge_within_width() {
        let now = Instant::now();
        let mut meter = MeterState::new(now);
        assert!(level_meter_lines(&meter, 60).is_empty());

        meter.record(
            LevelReading {
                left_peak_db: -4.2,
                right_peak_db: -0.1,
                left_rms_db: -10.0,
                right_rms_db: -6.0,
                clipped: 3,
                ..LevelReading::default()
            },
            now,
        );
        let lines = level_meter_lines(&meter, 50);
        assert_eq!(lines.len(), 2);
        let left_text: String = lines[0].spans.iter().map(|span| span.content.as_ref()).collect();
        let right_text: String = lines[1].spans.iter().map(|span| span.content.as_ref()).collect();
        assert!(left_text.contains("Level"));
        assert!(left_text.contains("L "));
        assert!(left_text.contains("-4.2 dB"));
        assert!(right_text.contains("R "));
        assert!(right_text.contains("-0.1 dB"));
        assert!(right_text.contains("CLIP 3"));
        assert!(left_text.chars().count() <= 50);
        assert!(right_text.chars().count() <= 50);
    }

    #[test]
    fn level_meter_reserves_red_zone_for_near_full_scale() {
        assert_eq!(meter_cell_color(21, 24), Color::Yellow);
        assert_eq!(meter_cell_color(22, 24), Color::Yellow);
        assert_eq!(meter_cell_color(23, 24), Color::LightRed);

        let yellow_line = render_meter_channel("Level", "L", -10.0, -2.0, -2.0, 24, None);
        let red_line = render_meter_channel("Level", "L", -8.0, -0.5, -0.5, 24, None);
        assert_eq!(yellow_line.spans.last().and_then(|span| span.style.fg), Some(Color::Yellow));
        assert_eq!(red_line.spans.last().and_then(|span| span.style.fg), Some(Color::LightRed));
    }
}
