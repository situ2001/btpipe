use super::{ACCENT, padded_panel};
use crate::tui::app::Menu;
use ratatui::{
    Frame,
    layout::{Constraint, Rect},
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Clear, HighlightSpacing, List, ListItem, ListState},
};

pub(super) fn render(frame: &mut Frame, body: Rect, menu: Menu) {
    let max_content = menu
        .items
        .iter()
        .map(|item| item.label.len() + item.value.map_or(0, |value| value.len() + 3))
        .max()
        .unwrap_or(0);
    // 2 borders + 2 horizontal padding + 2 highlight symbol = 6 columns overhead.
    let width = (max_content as u16 + 6).max(30).min(body.width);
    let height = (menu.items.len() as u16 + 2).min(body.height);
    let inner_width = usize::from(width.saturating_sub(6));
    let area = body.centered(Constraint::Length(width), Constraint::Length(height));

    let items = menu.items.into_iter().enumerate().map(|(index, item)| {
        let selected = index == menu.selected;
        let line = if let Some(value) = item.value {
            let gap = inner_width
                .saturating_sub(item.label.len() + value.len())
                .max(2);
            let value_style = if selected {
                Style::new().fg(ACCENT).bold()
            } else {
                match value {
                    "On" => Style::new().fg(ACCENT),
                    "Ready" => Style::new().fg(Color::Green),
                    "Not installed" | "Update" | "Reload" | "Stopped" => {
                        Style::new().fg(Color::Yellow)
                    }
                    _ => Style::new().fg(Color::DarkGray),
                }
            };
            Line::from(vec![
                Span::raw(item.label),
                Span::raw(" ".repeat(gap)),
                Span::styled(value, value_style),
            ])
        } else {
            Line::from(item.label)
        };
        ListItem::new(line)
    });

    let list = List::new(items)
        .block(padded_panel(" More actions ").border_style(Style::new().fg(ACCENT)))
        .highlight_symbol("› ")
        .highlight_spacing(HighlightSpacing::Always)
        .highlight_style(Style::new().fg(ACCENT).bold());
    let mut state = ListState::default().with_selected(Some(menu.selected));
    frame.render_widget(Clear, area);
    frame.render_stateful_widget(list, area, &mut state);
}
