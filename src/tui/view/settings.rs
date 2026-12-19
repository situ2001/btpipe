use super::ACCENT;
use crate::tui::settings::{SettingsEditor, Slider};
use ratatui::{
    style::{Color, Stylize},
    text::{Line, Span},
};

const LABEL_WIDTH: usize = 12;
const PREFIX_WIDTH: usize = 2 + LABEL_WIDTH;
const TURBO: Color = Color::Yellow;
const TURBO_BADGE: &str = " TURBO ";

pub(super) fn rows(
    editor: &SettingsEditor,
    editing: bool,
    live_auto_kbps: Option<u32>,
    inner_width: u16,
) -> [Line<'static>; Slider::OPTIONS.len()] {
    let value_width = usize::from(inner_width).saturating_sub(PREFIX_WIDTH);
    Slider::OPTIONS.map(|slider| {
        let focused = editing && slider == editor.focus;
        let turbo = slider == Slider::Bitrate && editor.draft.bitrate.is_turbo();
        let label_color = if focused {
            if turbo { TURBO } else { ACCENT }
        } else {
            Color::DarkGray
        };
        let cursor = if focused { "› " } else { "  " };
        let mut spans = vec![
            Span::raw(cursor).fg(label_color),
            Span::raw(format!("{:<LABEL_WIDTH$}", slider.label())).fg(label_color),
        ];
        let (index, count) = editor.position(slider);
        if count <= 1 {
            let value = Span::raw(editor.value(slider)).bold();
            spans.push(if focused { value.fg(ACCENT) } else { value });
        } else if slider == Slider::Bitrate {
            let value = match live_auto_kbps {
                Some(kbps) => format!("{} · {kbps} kbps", editor.value(slider)),
                None => editor.value(slider),
            };
            render_track(&mut spans, &value, index, count, focused, turbo, value_width);
        } else {
            render_segmented(
                &mut spans,
                &editor.choices(slider),
                index,
                focused,
                value_width,
            );
        }
        Line::from(spans)
    })
}

fn render_segmented(
    spans: &mut Vec<Span<'static>>,
    choices: &[String],
    selected: usize,
    focused: bool,
    value_width: usize,
) {
    let needed: usize =
        choices.iter().map(String::len).sum::<usize>() + choices.len().saturating_sub(1) * 2;
    if needed <= value_width {
        for (index, choice) in choices.iter().enumerate() {
            if index > 0 {
                spans.push(Span::raw("  "));
            }
            let span = if index == selected && focused {
                Span::raw(choice.clone()).fg(Color::Black).bg(ACCENT).bold()
            } else if index == selected {
                Span::raw(choice.clone()).bold()
            } else {
                Span::raw(choice.clone()).dark_gray()
            };
            spans.push(span);
        }
        return;
    }

    let left = if selected > 0 { "‹ " } else { "" };
    let right = if selected + 1 < choices.len() {
        " ›"
    } else {
        ""
    };
    let arrow_color = if focused { ACCENT } else { Color::DarkGray };
    let value = Span::raw(choices[selected].clone()).bold();
    if !left.is_empty() {
        spans.push(Span::raw(left).fg(arrow_color));
    }
    spans.push(if focused { value.fg(ACCENT) } else { value });
    if !right.is_empty() {
        spans.push(Span::raw(right).fg(arrow_color));
    }
}

fn render_track(
    spans: &mut Vec<Span<'static>>,
    value: &str,
    index: usize,
    count: usize,
    focused: bool,
    turbo: bool,
    value_width: usize,
) {
    let display = if value.len() < 9 {
        format!("{value:<9}")
    } else {
        value.to_owned()
    };
    let mut text_width = display.chars().count();
    let value_span = Span::raw(display).bold();
    spans.push(if turbo {
        value_span.fg(TURBO)
    } else if focused {
        value_span.fg(ACCENT)
    } else {
        value_span
    });
    if turbo {
        spans.extend([
            Span::raw(" "),
            Span::raw(TURBO_BADGE).fg(Color::Black).bg(TURBO).bold(),
        ]);
        text_width += 1 + TURBO_BADGE.len();
    }
    let track_width = value_width.saturating_sub(text_width + 1).min(18);
    if track_width >= 4 {
        let active_color = if turbo {
            TURBO
        } else if focused {
            ACCENT
        } else {
            Color::Gray
        };
        let knob = index * (track_width - 1) / (count - 1).max(1);
        spans.extend([
            Span::raw(" "),
            Span::raw("━".repeat(knob)).fg(active_color),
            Span::raw("●").fg(active_color),
            Span::raw("─".repeat(track_width - knob - 1)).dark_gray(),
        ]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        audio::{
            encoder::ldac::{Bitrate, BitrateMode, ChannelMode},
            pcm::SampleRate,
        },
        playback::StreamConfig,
    };

    fn bitrate_line(bitrate: BitrateMode) -> String {
        let editor = SettingsEditor::new(
            StreamConfig {
                bitrate,
                ..StreamConfig::default()
            },
            vec![SampleRate::Hz48000],
            vec![ChannelMode::Stereo],
        );
        rows(&editor, false, None, 60)[2].to_string()
    }

    #[test]
    fn turbo_badge_appears_only_when_auto_ceiling_is_hq() {
        assert!(bitrate_line(BitrateMode::Auto).contains("Auto ≤ 990"));
        assert!(bitrate_line(BitrateMode::Auto).contains("TURBO"));
        let sq = bitrate_line(BitrateMode::AutoMax(Bitrate::SQ));
        assert!(sq.contains("Auto ≤ 660"));
        assert!(!sq.contains("TURBO"));
        let mq = bitrate_line(BitrateMode::AutoMax(Bitrate::MQ));
        assert!(mq.contains("Auto ≤ 330"));
        assert!(!mq.contains("TURBO"));
    }
}
