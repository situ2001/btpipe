use crate::{
    playback::{
        meter::FLOOR_DB,
        spectrum::{AUDIBLE_HI_RES_SPLIT, SPECTRUM_BANDS},
    },
    tui::app::MeterState,
};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Style, Stylize},
    text::Line,
    widgets::Block,
};

const BLOCKS: [&str; 9] = [" ", "▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];
const ULTRASONIC_ACTIVE_DB: i8 = -56;

pub(super) fn render(frame: &mut Frame, area: Rect, meter: &MeterState, sample_rate_hz: u32) {
    let hi_res = sample_rate_hz > 48_000;
    let rate_label = if sample_rate_hz.is_multiple_of(1000) {
        format!("{} kHz", sample_rate_hz / 1000)
    } else {
        format!("{} kHz", f64::from(sample_rate_hz) / 1000.0)
    };
    let mut block = Block::bordered()
        .title(Line::from(format!(" Spectrum {rate_label} ")).bold())
        .border_style(Style::new().fg(Color::DarkGray))
        .title_bottom(Line::from(axis_label(sample_rate_hz)).dark_gray());
    if hi_res {
        let badge = match meter.ultrasonic_db {
            Some(db) if db > ULTRASONIC_ACTIVE_DB => Line::from(format!(" >20k {db} dB "))
                .fg(Color::Cyan)
                .bold()
                .right_aligned(),
            _ => Line::from(" >20k — ").dark_gray().right_aligned(),
        };
        block = block.title(badge);
    }

    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 || !meter.has_reading {
        return;
    }

    let width = usize::from(inner.width);
    let height = usize::from(inner.height);
    let total_steps = (height * 8) as f32;
    let buffer = frame.buffer_mut();

    for col in 0..width {
        let band = col * SPECTRUM_BANDS / width;
        let db = meter.spectrum_db[band];
        let normalized = ((db - FLOOR_DB) / -FLOOR_DB).clamp(0.0, 1.0);
        let filled = (normalized * total_steps).round() as usize;
        let ultrasonic = hi_res && band >= AUDIBLE_HI_RES_SPLIT;
        let x_pos = inner.x + col as u16;
        for row_from_bottom in 0..height {
            let row_steps = filled.saturating_sub(row_from_bottom * 8).min(8);
            if row_steps == 0 {
                continue;
            }
            let y_pos = inner.y + (height - 1 - row_from_bottom) as u16;
            let color = bar_color(row_from_bottom, height, ultrasonic);
            let cell = &mut buffer[(x_pos, y_pos)];
            cell.set_symbol(BLOCKS[row_steps]).set_fg(color);
        }
    }
}

fn axis_label(sample_rate_hz: u32) -> &'static str {
    match sample_rate_hz {
        96_000 => " 30  1k  4k  20k│48k ",
        88_200 => " 30  1k  4k  20k│44k ",
        _ => " 30  250  1k  4k  20k ",
    }
}

fn bar_color(row_from_bottom: usize, height: usize, ultrasonic: bool) -> Color {
    let ratio = (row_from_bottom + 1) as f32 / height as f32;
    if ultrasonic {
        if ratio >= 0.75 {
            Color::LightMagenta
        } else {
            Color::Cyan
        }
    } else if ratio >= 0.85 {
        Color::LightRed
    } else if ratio >= 0.6 {
        Color::Yellow
    } else {
        Color::Green
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playback::LevelReading;
    use ratatui::{Terminal, backend::TestBackend};
    use std::time::Instant;

    #[test]
    fn renders_hi_res_spectrum_bars_and_ultrasonic_badge() {
        let now = Instant::now();
        let mut meter = MeterState::new(now);
        let mut spectrum_db = [-60_i8; SPECTRUM_BANDS];
        spectrum_db[4] = -12;
        spectrum_db[22] = -24;
        meter.record(
            LevelReading {
                left_peak_db: -12.0,
                right_peak_db: -12.0,
                left_rms_db: -16.0,
                right_rms_db: -16.0,
                clipped: 0,
                spectrum_db,
                ultrasonic_db: Some(-24),
            },
            now,
        );

        let Ok(mut terminal) = Terminal::new(TestBackend::new(34, 7));
        let Ok(_) = terminal.draw(|frame| render(frame, frame.area(), &meter, 96_000));
        let rendered: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(rendered.contains("Spectrum 96 kHz"));
        assert!(rendered.contains(">20k -24 dB"));
        assert!(rendered.contains("20k│48k"));
        assert!(
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .any(|cell| cell.fg == Color::Cyan && cell.symbol() != " ")
        );
    }
}
