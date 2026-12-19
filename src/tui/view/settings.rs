use super::ACCENT;
use crate::{
    audio::encoder::ldac::Bitrate,
    tui::settings::{SettingsEditor, Slider},
};
use ratatui::{
    style::{Color, Stylize},
    text::{Line, Span},
};

const LABEL_WIDTH: usize = 12;
const PREFIX_WIDTH: usize = 2 + LABEL_WIDTH;
const HQ_PURPLE: Color = Color::Rgb(124, 58, 237);
const HQ_PURPLE_LIGHT: Color = Color::Rgb(167, 139, 250);

pub(super) fn rows(
    editor: &SettingsEditor,
    editing: bool,
    live_auto_kbps: Option<u32>,
    inner_width: u16,
) -> [Line<'static>; Slider::OPTIONS.len()] {
    let value_width = usize::from(inner_width).saturating_sub(PREFIX_WIDTH);
    Slider::OPTIONS.map(|slider| {
        let focused = editing && slider == editor.focus;
        let at_hq = slider == Slider::Bitrate && editor.draft.bitrate.ceiling() == Bitrate::HQ;
        let label_color = if focused {
            if at_hq { HQ_PURPLE_LIGHT } else { ACCENT }
        } else {
            Color::DarkGray
        };
        let cursor = if focused { "› " } else { "  " };
        let mut spans = vec![
            Span::raw(cursor).fg(label_color),
            Span::raw(format!("{:<LABEL_WIDTH$}", slider.label())).fg(label_color),
        ];
        if slider == Slider::Bitrate {
            render_bitrate_track(
                &mut spans,
                editor,
                live_auto_kbps,
                focused,
                at_hq,
                value_width,
            );
        } else {
            let (index, count) = editor.position(slider);
            if count <= 1 {
                let value = Span::raw(editor.value(slider)).bold();
                spans.push(if focused { value.fg(ACCENT) } else { value });
            } else {
                render_segmented(
                    &mut spans,
                    &editor.choices(slider),
                    index,
                    focused,
                    value_width,
                );
            }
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
    let needed: usize = choices
        .iter()
        .map(|value| Span::raw(value).width())
        .sum::<usize>()
        + choices.len().saturating_sub(1) * 2;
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

fn render_bitrate_track(
    spans: &mut Vec<Span<'static>>,
    editor: &SettingsEditor,
    live_auto_kbps: Option<u32>,
    focused: bool,
    at_hq: bool,
    value_width: usize,
) {
    let label = editor.value(Slider::Bitrate);
    let live_suffix = live_auto_kbps.map(|kbps| format!(" · {kbps} kbps"));
    let mut text_width = if at_hq {
        let pill = Span::raw(format!(" {label} "))
            .fg(Color::White)
            .bg(HQ_PURPLE)
            .bold();
        let width = pill.width();
        spans.push(pill);
        width
    } else {
        let display = if live_suffix.is_none() {
            format!("{label:<9}")
        } else {
            label
        };
        let span = Span::raw(display).bold();
        let width = span.width();
        spans.push(if focused { span.fg(ACCENT) } else { span });
        width
    };
    if let Some(suffix) = live_suffix {
        let span = Span::raw(suffix).bold();
        text_width += span.width();
        spans.push(if at_hq {
            span.fg(HQ_PURPLE_LIGHT)
        } else if focused {
            span.fg(ACCENT)
        } else {
            span
        });
    }
    let track_width = value_width.saturating_sub(text_width + 1).min(18);
    if track_width >= 4 {
        let active_color = if at_hq {
            HQ_PURPLE_LIGHT
        } else if focused {
            ACCENT
        } else {
            Color::Gray
        };
        let (index, count) = editor.position(Slider::Bitrate);
        let knob = index * (track_width - 1) / (count - 1);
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
            encoder::ldac::{BitrateMode, ChannelMode},
            pcm::SampleRate,
        },
        playback::StreamConfig,
    };

    fn bitrate_row(bitrate: BitrateMode, live_auto_kbps: Option<u32>) -> Line<'static> {
        let editor = SettingsEditor::new(
            StreamConfig {
                bitrate,
                ..StreamConfig::default()
            },
            vec![SampleRate::Hz48000],
            vec![ChannelMode::Stereo],
        );
        rows(&editor, false, live_auto_kbps, 60)[2].clone()
    }

    #[test]
    fn bitrate_pill_is_purple_only_at_hq_and_uncolored_otherwise() {
        let hq = bitrate_row(BitrateMode::Auto, None);
        assert_eq!(hq.spans[2].content, " Auto ≤ 990 ");
        assert_eq!(hq.spans[2].style.bg, Some(HQ_PURPLE));

        let fixed_hq = bitrate_row(BitrateMode::Fixed(Bitrate::HQ), None);
        assert_eq!(fixed_hq.spans[2].style.bg, Some(HQ_PURPLE));

        let stepped_down = bitrate_row(BitrateMode::Auto, Some(660));
        assert_eq!(stepped_down.spans[2].style.bg, Some(HQ_PURPLE));

        let sq = bitrate_row(BitrateMode::AutoSq, None);
        assert_eq!(sq.spans[2].content, "Auto ≤ 660");
        assert_eq!(sq.spans[2].style.bg, None);

        let mq = bitrate_row(BitrateMode::Fixed(Bitrate::MQ), None);
        assert_eq!(mq.spans[2].content, "330 kbps ");
        assert_eq!(mq.spans[2].style.bg, None);
    }
}
