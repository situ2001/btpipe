use super::ACCENT;
use crate::tui::settings::{SettingsEditor, Slider};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Stylize},
    text::{Line, Span},
};

const LABEL_WIDTH: usize = 12;
const PREFIX_WIDTH: usize = 2 + LABEL_WIDTH;
const TURBO_ACCENT: Color = Color::Rgb(192, 132, 252);
const TURBO_TRACK: Color = Color::Rgb(233, 213, 255);
const TURBO_DIM_FG: Color = Color::Rgb(216, 198, 252);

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
            if turbo { TURBO_ACCENT } else { ACCENT }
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
    let text_width = display.chars().count();
    let value_span = Span::raw(display).bold();
    spans.push(if turbo {
        value_span.fg(Color::White)
    } else if focused {
        value_span.fg(ACCENT)
    } else {
        value_span
    });
    let track_width = value_width.saturating_sub(text_width + 1).min(18);
    if track_width >= 4 {
        let active_color = if turbo {
            TURBO_TRACK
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

pub(super) fn render_turbo_aura(buffer: &mut Buffer, inner: Rect, bitrate_y: u16, phase_secs: f32) {
    if inner.width <= PREFIX_WIDTH as u16 || inner.height == 0 {
        return;
    }
    let start_x = inner.x + PREFIX_WIDTH as u16;
    let span_w = inner.right().saturating_sub(start_x).min(38);
    if span_w < 4 {
        return;
    }
    let cx = f32::from(start_x) + f32::from(span_w) * 0.50;
    let cy = f32::from(bitrate_y);
    let rx = (f32::from(span_w) * 0.58).max(9.0);
    let ry = 2.6_f32;
    let y_min = bitrate_y.saturating_sub(2).max(inner.y);
    let y_max = (bitrate_y + 2).min(inner.bottom().saturating_sub(1));
    let x_min = start_x.saturating_sub(3).max(inner.x);
    let x_max = inner.right().saturating_sub(1);

    for y in y_min..=y_max {
        let dy = (f32::from(y) - cy) / ry;
        for x in x_min..=x_max {
            let dx = (f32::from(x) - cx) / rx;
            let dist = (dx * dx + dy * dy).sqrt();
            let edge = 0.16 * (dy * 3.4 + phase_secs * 2.0).sin()
                + 0.12 * (dx * 3.8 - phase_secs * 1.5).cos();
            let mask = 1.0 - dist + edge;
            if mask <= 0.12 {
                continue;
            }
            let ring = (dist * 5.5 - phase_secs * 3.2).sin() * 0.5 + 0.5;
            let drift = (dx * 2.6 + phase_secs * 1.3).sin()
                * (dy * 2.9 - phase_secs * 1.1).cos()
                * 0.5
                + 0.5;
            let shimmer = 0.62 * ring + 0.38 * drift;
            let stepped = ((mask.min(1.0) * (0.48 + 0.52 * shimmer)) * 7.0).round() / 7.0;
            let bg = turbo_color(stepped);
            let cell = &mut buffer[(x, y)];
            if cell.bg == Color::Reset {
                cell.set_bg(bg);
                match cell.fg {
                    Color::DarkGray => {
                        cell.set_fg(TURBO_DIM_FG);
                    }
                    Color::Reset | Color::Gray => {
                        cell.set_fg(Color::White);
                    }
                    _ => {}
                }
            }
        }
    }
}

fn turbo_color(intensity: f32) -> Color {
    const STOPS: [(u8, u8, u8); 5] = [
        (38, 14, 92),
        (72, 22, 152),
        (108, 40, 214),
        (138, 66, 245),
        (166, 98, 255),
    ];
    let scaled = intensity.clamp(0.0, 1.0) * (STOPS.len() - 1) as f32;
    let index = (scaled.floor() as usize).min(STOPS.len() - 2);
    let frac = scaled - index as f32;
    let (r0, g0, b0) = STOPS[index];
    let (r1, g1, b1) = STOPS[index + 1];
    let lerp = |start: u8, end: u8| {
        (f32::from(start) + (f32::from(end) - f32::from(start)) * frac).round() as u8
    };
    Color::Rgb(lerp(r0, r1), lerp(g0, g1), lerp(b0, b1))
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
    fn auto_bitrate_labels_and_turbo_aura_cover_hq_and_animate() {
        assert!(bitrate_line(BitrateMode::Auto).contains("Auto ≤ 990"));
        assert!(bitrate_line(BitrateMode::AutoMax(Bitrate::SQ)).contains("Auto ≤ 660"));
        assert!(bitrate_line(BitrateMode::AutoMax(Bitrate::MQ)).contains("Auto ≤ 330"));
        assert!(BitrateMode::Auto.is_turbo());
        assert!(!BitrateMode::AutoMax(Bitrate::SQ).is_turbo());
        assert!(!BitrateMode::AutoMax(Bitrate::MQ).is_turbo());

        let inner = Rect::new(2, 1, 56, 7);
        let mut t0 = Buffer::empty(Rect::new(0, 0, 60, 10));
        let mut t1 = Buffer::empty(Rect::new(0, 0, 60, 10));
        render_turbo_aura(&mut t0, inner, 3, 0.0);
        render_turbo_aura(&mut t1, inner, 3, 0.45);

        let painted = (inner.x..inner.right())
            .filter(|&x| matches!(t0[(x, 3)].bg, Color::Rgb(red, green, blue) if blue > red && red > green))
            .count();
        assert!(painted >= 12, "expected violet aura across the 990 region");
        assert_eq!(t0[(inner.x + 2, 3)].bg, Color::Reset);
        assert!(
            (inner.x..inner.right()).any(|x| t0[(x, 3)].bg != t1[(x, 3)].bg),
            "expected aura colors to animate across frames"
        );
    }
}
