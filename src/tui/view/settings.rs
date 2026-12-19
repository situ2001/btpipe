use super::ACCENT;
use crate::tui::settings::{SettingsEditor, Slider};
use ratatui::{
    style::{Color, Stylize},
    text::{Line, Span},
};

const LABEL_WIDTH: usize = 12;
const PREFIX_WIDTH: usize = 2 + LABEL_WIDTH;
const TURBO_ACCENT: Color = Color::Rgb(192, 132, 252);
const TURBO_TRACK: Color = Color::Rgb(192, 132, 252);

pub(super) fn rows(
    editor: &SettingsEditor,
    editing: bool,
    live_auto_kbps: Option<u32>,
    inner_width: u16,
    phase_secs: f32,
) -> Vec<Line<'static>> {
    let value_width = usize::from(inner_width).saturating_sub(PREFIX_WIDTH);
    let mut lines = Vec::with_capacity(Slider::OPTIONS.len() + 2);
    for slider in Slider::OPTIONS {
        let focused = editing && slider == editor.focus;
        let turbo = slider == Slider::Bitrate && editor.draft.bitrate.is_turbo();
        let label_color = if focused {
            if turbo { TURBO_ACCENT } else { ACCENT }
        } else {
            Color::DarkGray
        };
        let cursor = if focused { "› " } else { "  " };
        let (index, count) = editor.position(slider);
        if turbo {
            let label = format!(" {} ", editor.value(slider));
            let suffix = live_auto_kbps.map(|kbps| format!(" · {kbps} kbps"));
            let [top, middle, bottom] = render_turbo_box(
                cursor,
                slider.label(),
                label_color,
                &label,
                suffix.as_deref(),
                index,
                count,
                value_width,
                phase_secs,
            );
            lines.extend([top, middle, bottom]);
            continue;
        }
        let mut spans = vec![
            Span::raw(cursor).fg(label_color),
            Span::raw(format!("{:<LABEL_WIDTH$}", slider.label())).fg(label_color),
        ];
        if count <= 1 {
            let value = Span::raw(editor.value(slider)).bold();
            spans.push(if focused { value.fg(ACCENT) } else { value });
        } else if slider == Slider::Bitrate {
            let value = match live_auto_kbps {
                Some(kbps) => format!("{} · {kbps} kbps", editor.value(slider)),
                None => editor.value(slider),
            };
            render_track(&mut spans, &value, index, count, focused, value_width);
        } else {
            render_segmented(
                &mut spans,
                &editor.choices(slider),
                index,
                focused,
                value_width,
            );
        }
        lines.push(Line::from(spans));
    }
    lines
}

#[expect(
    clippy::too_many_arguments,
    reason = "renders the three-row bordered turbo bitrate control in one pass"
)]
fn render_turbo_box(
    cursor: &'static str,
    slider_label: &'static str,
    label_color: Color,
    inner_text: &str,
    live_suffix: Option<&str>,
    index: usize,
    count: usize,
    value_width: usize,
    phase_secs: f32,
) -> [Line<'static>; 3] {
    let inner_chars: Vec<char> = inner_text.chars().collect();
    let box_width = inner_chars.len() + 2;
    let indent = " ".repeat(PREFIX_WIDTH);

    let top_chars = std::iter::once('┌')
        .chain(std::iter::repeat_n('─', inner_chars.len()))
        .chain(std::iter::once('┐'));
    let bottom_chars = std::iter::once('└')
        .chain(std::iter::repeat_n('─', inner_chars.len()))
        .chain(std::iter::once('┘'));

    let mut top = vec![Span::raw(indent.clone())];
    for (col, ch) in top_chars.enumerate() {
        top.push(turbo_cell(ch, col, 0, box_width, true, phase_secs));
    }

    let mut middle = vec![
        Span::raw(cursor).fg(label_color),
        Span::raw(format!("{slider_label:<LABEL_WIDTH$}")).fg(label_color),
        turbo_cell('│', 0, 1, box_width, true, phase_secs),
    ];
    for (offset, &ch) in inner_chars.iter().enumerate() {
        middle.push(turbo_cell(ch, offset + 1, 1, box_width, false, phase_secs));
    }
    middle.push(turbo_cell('│', box_width - 1, 1, box_width, true, phase_secs));

    let mut used_width = box_width;
    if let Some(suffix) = live_suffix {
        used_width += suffix.chars().count();
        middle.push(Span::raw(suffix.to_owned()).fg(TURBO_ACCENT).bold());
    }
    let track_width = value_width.saturating_sub(used_width + 1).min(18);
    if track_width >= 4 {
        let knob = index * (track_width - 1) / (count - 1).max(1);
        middle.extend([
            Span::raw(" "),
            Span::raw("━".repeat(knob)).fg(TURBO_TRACK),
            Span::raw("●").fg(TURBO_TRACK),
            Span::raw("─".repeat(track_width - knob - 1)).dark_gray(),
        ]);
    }

    let mut bottom = vec![Span::raw(indent)];
    for (col, ch) in bottom_chars.enumerate() {
        bottom.push(turbo_cell(ch, col, 2, box_width, true, phase_secs));
    }

    [Line::from(top), Line::from(middle), Line::from(bottom)]
}

fn turbo_cell(
    ch: char,
    col: usize,
    row: usize,
    box_width: usize,
    border: bool,
    phase_secs: f32,
) -> Span<'static> {
    // Diagonal sheen sweeps smoothly from bottom-left toward top-right across the box.
    let diag = col as f32 + row as f32 * 2.2;
    let span = box_width as f32 + 14.0;
    let sweep = -5.0 + (phase_secs * 0.55).fract() * span;
    let delta = diag - sweep;
    let sheen = (-delta * delta / 5.0).exp();
    let ambient = ((col as f32 / box_width.max(1) as f32) * std::f32::consts::PI).sin() * 0.12;
    let intensity = (0.18 + ambient + sheen * 0.82).clamp(0.0, 1.0);

    let bg = lerp_rgb((66, 22, 146), (176, 108, 255), intensity);
    let fg = if border {
        lerp_rgb((186, 134, 255), (255, 255, 255), sheen)
    } else {
        Color::White
    };
    let span = Span::raw(ch.to_string()).fg(fg).bg(bg);
    if border { span } else { span.bold() }
}

fn lerp_rgb(start: (u8, u8, u8), end: (u8, u8, u8), factor: f32) -> Color {
    let mix = |from: u8, to: u8| {
        (f32::from(from) + (f32::from(to) - f32::from(from)) * factor).round() as u8
    };
    Color::Rgb(
        mix(start.0, end.0),
        mix(start.1, end.1),
        mix(start.2, end.2),
    )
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
    value_width: usize,
) {
    let display = if value.len() < 9 {
        format!("{value:<9}")
    } else {
        value.to_owned()
    };
    let text_width = display.chars().count();
    let value_span = Span::raw(display).bold();
    spans.push(if focused {
        value_span.fg(ACCENT)
    } else {
        value_span
    });
    let track_width = value_width.saturating_sub(text_width + 1).min(18);
    if track_width >= 4 {
        let active_color = if focused { ACCENT } else { Color::Gray };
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

    fn render_rows(bitrate: BitrateMode, phase_secs: f32) -> Vec<Line<'static>> {
        let editor = SettingsEditor::new(
            StreamConfig {
                bitrate,
                ..StreamConfig::default()
            },
            vec![SampleRate::Hz48000],
            vec![ChannelMode::Stereo],
        );
        rows(&editor, false, None, 60, phase_secs)
    }

    #[test]
    fn turbo_mode_wraps_990_in_a_purple_box_with_diagonal_sheen() {
        let t0 = render_rows(BitrateMode::Auto, 0.2);
        let t1 = render_rows(BitrateMode::Auto, 0.7);
        assert_eq!(t0.len(), Slider::OPTIONS.len() + 2);
        assert!(t0[2].to_string().contains('┌'));
        assert!(t0[3].to_string().contains("│ Auto ≤ 990 │"));
        assert!(t0[4].to_string().contains('└'));

        let purple_bgs = |line: &Line<'static>| -> Vec<Option<Color>> {
            line.spans
                .iter()
                .filter_map(|span| span.style.bg)
                .map(Some)
                .collect()
        };
        let bgs0 = purple_bgs(&t0[3]);
        let bgs1 = purple_bgs(&t1[3]);
        assert!(bgs0.len() >= 12);
        assert!(bgs0.iter().all(|bg| {
            matches!(bg, Some(Color::Rgb(red, green, blue)) if blue > red && red > green)
        }));
        assert_ne!(bgs0, bgs1, "expected diagonal sheen to move across frames");

        let sq = render_rows(BitrateMode::AutoMax(Bitrate::SQ), 0.2);
        assert_eq!(sq.len(), Slider::OPTIONS.len());
        assert!(sq[2].to_string().contains("Auto ≤ 660"));
        let mq = render_rows(BitrateMode::AutoMax(Bitrate::MQ), 0.2);
        assert_eq!(mq.len(), Slider::OPTIONS.len());
        assert!(mq[2].to_string().contains("Auto ≤ 330"));
    }
}
