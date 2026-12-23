use super::{ACCENT, padded_panel, terminal_text};
use crate::tui::{
    app::{App, Choice, Dialog, Feedback, Setup},
    hal::{HalAction, HalStatus},
};
use crate::workarounds::awdl::{Action as AwdlAction, Status as AwdlStatus};
use ratatui::{
    Frame,
    layout::{Constraint, Rect},
    style::{Color, Style, Stylize},
    text::Line,
    widgets::{Clear, Paragraph, Wrap},
};

pub(super) fn render(frame: &mut Frame, area: Rect, dialog: &Dialog, app: &App) {
    let width = area.width.min(60);
    let inner_width = usize::from(width.saturating_sub(4)).max(1);
    let title = match dialog.setup {
        Setup::Stuttering => " Audio stuttering? ",
        Setup::Hal { .. } => " HAL driver ",
        Setup::Awdl { .. } => " AWDL helper ",
    };
    let lines = if dialog.applying() {
        vec![
            Line::from(progress_label(dialog.selected_choice()))
                .fg(ACCENT)
                .bold(),
            Line::from("Use the macOS dialog to authorize or cancel.").fg(Color::Gray),
        ]
    } else {
        dialog_lines(dialog, app)
    };
    let content_rows: usize = lines
        .iter()
        .map(|line| wrapped_rows(line, inner_width))
        .sum();
    let height = u16::try_from(content_rows + 2)
        .unwrap_or(area.height)
        .min(area.height);
    let modal = area.centered(Constraint::Length(width), Constraint::Length(height));

    let border_color = if matches!(dialog.feedback, Some(Feedback::Error(_)))
        || (!dialog.applying() && dialog.selected_choice().uninstalls())
    {
        Color::LightRed
    } else if matches!(dialog.feedback, Some(Feedback::Warning(_))) {
        Color::Yellow
    } else {
        ACCENT
    };

    frame.render_widget(Clear, modal);
    frame.render_widget(
        Paragraph::new(lines)
            .block(padded_panel(title).border_style(Style::new().fg(border_color)))
            .wrap(Wrap { trim: true }),
        modal,
    );
}

fn dialog_lines(dialog: &Dialog, app: &App) -> Vec<Line<'static>> {
    let mut lines = vec![status_line(dialog.setup), Line::default()];

    for (index, &choice) in dialog.choices.iter().enumerate() {
        let selected = index == dialog.selected;
        let label = choice_label(choice, dialog.setup);
        let value = match choice {
            Choice::AdjustBitrate => {
                let config = app.options().stream;
                Some(config.bitrate.label(config.sample_rate))
            }
            Choice::TogglePauseAwdl => Some(if app.awdl_unavailable() {
                "Unavailable".to_owned()
            } else if app.settings.pause_awdl() {
                "On".to_owned()
            } else {
                "Off".to_owned()
            }),
            _ => None,
        };
        // Preserve the cursor column when Paragraph trims wrapped lines.
        let prefix = if selected { "› " } else { "\u{a0} " };
        let style = if selected {
            let color = if choice.uninstalls() {
                Color::LightRed
            } else {
                ACCENT
            };
            Style::new().fg(color).bold()
        } else {
            Style::default()
        };
        let text = match value {
            Some(value) => format!("{prefix}{label:<20}{value}"),
            None => format!("{prefix}{label}"),
        };
        lines.push(Line::from(text).style(style));
    }

    if matches!(dialog.setup, Setup::Awdl { .. }) {
        lines.push(Line::default());
        lines.push(Line::from(
            "Pause AWDL can interrupt AirDrop, AirPlay and Sidecar during playback. \
             Any local user can request this while the system-wide helper is installed.",
        ));
    }

    let note = match dialog.selected_choice() {
        Choice::AdjustBitrate | Choice::TogglePauseAwdl => {
            lines.push(Line::default());
            lines.push(Line::from(
                "Pausing AWDL may reduce wireless interference. It can interrupt AirDrop, AirPlay and Sidecar during playback.",
            ));
            if app.awdl_unavailable() {
                lines.push(Line::default());
                lines.push(
                    Line::from("Turn Pause AWDL off and back on to reconnect the helper.").yellow(),
                );
            }
            return lines;
        }
        Choice::Awdl(_) => "Requires administrator access",
        Choice::Hal(_) => "Requires administrator access · restarts Core Audio",
        Choice::ContinueStream => "Uses the currently loaded driver",
        Choice::UseProcessTap => "Streams system audio without installing the HAL driver",
    };
    lines.push(Line::default());
    lines.push(Line::from(note).fg(Color::DarkGray));

    if let Some(feedback) = &dialog.feedback {
        lines.push(Line::default());
        let line = match feedback {
            Feedback::Warning(message) => Line::from(*message).fg(Color::Yellow),
            Feedback::Error(message) => Line::from(terminal_text(message)).fg(Color::LightRed),
        };
        lines.push(line);
    }
    lines
}

fn progress_label(choice: Choice) -> &'static str {
    match choice {
        Choice::Hal(action) => action.progress_label(),
        Choice::Awdl(AwdlAction::Install) => "Installing AWDL helper...",
        Choice::Awdl(AwdlAction::Update) => "Updating AWDL helper...",
        Choice::Awdl(AwdlAction::Restart) => "Restarting AWDL helper...",
        Choice::Awdl(AwdlAction::Uninstall) => "Uninstalling AWDL helper...",
        _ => unreachable!("only administrator actions run in the background"),
    }
}

fn status_line(setup: Setup) -> Line<'static> {
    let (text, color) = match setup {
        Setup::Stuttering => return Line::from("Try a lower bitrate for more stable playback."),
        Setup::Hal { status, .. } => match status {
            HalStatus::NotInstalled { loaded: false } => ("Not installed", Color::Yellow),
            HalStatus::NotInstalled { loaded: true } => {
                ("Driver file missing (still loaded)", Color::Yellow)
            }
            HalStatus::UpdateAvailable { .. } => ("Update available", Color::Yellow),
            HalStatus::NeedsReload => ("Installed · not loaded", Color::Yellow),
            HalStatus::Ready => ("Ready", Color::Green),
        },
        Setup::Awdl { status, .. } => match status {
            AwdlStatus::NotInstalled => ("Not installed", Color::Yellow),
            AwdlStatus::UpdateAvailable => ("Update available", Color::Yellow),
            AwdlStatus::Stopped => ("Stopped", Color::Yellow),
            AwdlStatus::Ready => ("Ready", Color::Green),
        },
    };
    Line::from(text).fg(color).bold()
}

fn choice_label(choice: Choice, setup: Setup) -> &'static str {
    let start = matches!(
        setup,
        Setup::Hal {
            resume_stream: true,
            ..
        }
    );
    let enable = matches!(setup, Setup::Awdl { enable: true, .. });
    match choice {
        Choice::AdjustBitrate => "Adjust bitrate",
        Choice::TogglePauseAwdl => "Pause AWDL",
        Choice::Hal(HalAction::Install) if start => "Install driver & start",
        Choice::Hal(HalAction::Install) => "Install driver",
        Choice::Hal(HalAction::Update) if start => "Update driver & start",
        Choice::Hal(HalAction::Update) => "Update driver",
        Choice::Hal(HalAction::Reload) if start => "Reload Core Audio & start",
        Choice::Hal(HalAction::Reload) => "Reload Core Audio",
        Choice::Hal(HalAction::Uninstall) => match setup {
            Setup::Hal {
                status: HalStatus::NotInstalled { loaded: true },
                ..
            } => "Unload from Core Audio",
            _ => "Uninstall driver",
        },
        Choice::ContinueStream => match setup {
            Setup::Hal {
                status: HalStatus::NotInstalled { loaded: true },
                ..
            } => "Start with loaded driver",
            _ => "Start without updating",
        },
        Choice::UseProcessTap => "Use Process Tap instead",
        Choice::Awdl(AwdlAction::Install) if enable => "Install & enable Pause AWDL",
        Choice::Awdl(AwdlAction::Install) => "Install",
        Choice::Awdl(AwdlAction::Update) if enable => "Update & enable Pause AWDL",
        Choice::Awdl(AwdlAction::Update) => "Update",
        Choice::Awdl(AwdlAction::Restart) if enable => "Restart & enable Pause AWDL",
        Choice::Awdl(AwdlAction::Restart) => "Restart",
        Choice::Awdl(AwdlAction::Uninstall) => "Uninstall",
    }
}

fn wrapped_rows(line: &Line<'_>, max_width: usize) -> usize {
    let mut rows = 1usize;
    let mut column = 0usize;
    for word in line.to_string().split_whitespace() {
        let word_width = word.chars().count();
        if column == 0 {
            rows += word_width.saturating_sub(1) / max_width;
            column = ((word_width - 1) % max_width) + 1;
        } else if column + 1 + word_width <= max_width {
            column += 1 + word_width;
        } else {
            rows += 1 + word_width.saturating_sub(1) / max_width;
            column = ((word_width - 1) % max_width) + 1;
        }
    }
    rows
}
