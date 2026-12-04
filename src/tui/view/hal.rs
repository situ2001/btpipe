use super::{ACCENT, padded_panel, terminal_text};
use crate::tui::{
    app::{HalChoice, HalDialog, HalFeedback},
    hal::{HalAction, HalStatus},
};
use ratatui::{
    Frame,
    layout::{Constraint, Rect},
    style::{Color, Style, Stylize},
    text::Line,
    widgets::{Clear, Paragraph, Wrap},
};

pub(super) fn render(frame: &mut Frame, area: Rect, dialog: &HalDialog) {
    let width = area.width.min(60);
    let inner_width = usize::from(width.saturating_sub(4)).max(1);
    let lines = if let Some(action) = dialog.running_action() {
        vec![
            Line::from(action.progress_label()).fg(ACCENT).bold(),
            Line::from("Use the macOS dialog to authorize or cancel.").fg(Color::Gray),
        ]
    } else {
        dialog_lines(dialog)
    };
    let content_rows: usize = lines
        .iter()
        .map(|line| wrapped_rows(line, inner_width))
        .sum();
    let height = u16::try_from(content_rows + 2)
        .unwrap_or(area.height)
        .min(area.height);
    let modal = area.centered(Constraint::Length(width), Constraint::Length(height));

    let border_color = if matches!(dialog.feedback, Some(HalFeedback::Error(_)))
        || (!dialog.applying() && dialog.selected_choice() == HalChoice::Run(HalAction::Uninstall))
    {
        Color::LightRed
    } else if matches!(dialog.feedback, Some(HalFeedback::Warning(_))) {
        Color::Yellow
    } else {
        ACCENT
    };

    frame.render_widget(Clear, modal);
    frame.render_widget(
        Paragraph::new(lines)
            .block(padded_panel(" HAL driver ").border_style(Style::new().fg(border_color)))
            .wrap(Wrap { trim: true }),
        modal,
    );
}

fn dialog_lines(dialog: &HalDialog) -> Vec<Line<'static>> {
    let (status_text, status_color) = status_line(dialog.status);
    let mut lines = vec![
        Line::from(status_text).fg(status_color).bold(),
        Line::default(),
    ];

    for (index, &choice) in dialog.choices.iter().enumerate() {
        let selected = index == dialog.selected;
        let label = choice_label(choice, dialog.status, dialog.resume_stream);
        let prefix = if selected { "› " } else { "  " };
        let style = if selected {
            let color = if choice == HalChoice::Run(HalAction::Uninstall) {
                Color::LightRed
            } else {
                ACCENT
            };
            Style::new().fg(color).bold()
        } else {
            Style::default()
        };
        lines.push(Line::from(format!("{prefix}{label}")).style(style));
    }

    let note = match dialog.selected_choice() {
        HalChoice::Run(_) => "Requires administrator access · restarts Core Audio",
        HalChoice::ContinueStream => "Uses the currently loaded driver",
        HalChoice::UseProcessTap => "Streams system audio without installing the HAL driver",
    };
    lines.push(Line::default());
    lines.push(Line::from(note).fg(Color::DarkGray));

    if let Some(feedback) = &dialog.feedback {
        lines.push(Line::default());
        let line = match feedback {
            HalFeedback::Warning(message) => Line::from(*message).fg(Color::Yellow),
            HalFeedback::Error(message) => Line::from(terminal_text(message)).fg(Color::LightRed),
        };
        lines.push(line);
    }
    lines
}

fn status_line(status: HalStatus) -> (&'static str, Color) {
    match status {
        HalStatus::NotInstalled { loaded: false } => ("Not installed", Color::Yellow),
        HalStatus::NotInstalled { loaded: true } => {
            ("Driver file missing (still loaded)", Color::Yellow)
        }
        HalStatus::UpdateAvailable { .. } => ("Update available", Color::Yellow),
        HalStatus::NeedsReload => ("Installed · not loaded", Color::Yellow),
        HalStatus::Ready => ("Ready", Color::Green),
    }
}

fn choice_label(choice: HalChoice, status: HalStatus, resume_stream: bool) -> &'static str {
    match (choice, resume_stream) {
        (HalChoice::Run(HalAction::Install), true) => "Install driver & start",
        (HalChoice::Run(HalAction::Install), false) => "Install driver",
        (HalChoice::Run(HalAction::Update), true) => "Update driver & start",
        (HalChoice::Run(HalAction::Update), false) => "Update driver",
        (HalChoice::Run(HalAction::Reload), true) => "Reload Core Audio & start",
        (HalChoice::Run(HalAction::Reload), false) => "Reload Core Audio",
        (HalChoice::Run(HalAction::Uninstall), _) => match status {
            HalStatus::NotInstalled { loaded: true } => "Unload from Core Audio",
            _ => "Uninstall driver",
        },
        (HalChoice::ContinueStream, _) => match status {
            HalStatus::NotInstalled { loaded: true } => "Start with loaded driver",
            _ => "Start without updating",
        },
        (HalChoice::UseProcessTap, _) => "Use Process Tap instead",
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
