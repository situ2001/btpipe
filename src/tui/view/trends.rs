use crate::tui::trends::{HISTORY_SECONDS, Trends};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Style, Stylize},
    symbols::Marker,
    text::Line,
    widgets::{Axis, Block, Chart, Dataset, GraphType},
};

const TARGET_COLOR: Color = Color::Gray;

pub(super) fn render(frame: &mut Frame, areas: [Rect; 2], trends: &Trends) {
    let latest = trends.newest_first().next().flatten();
    let rate_title = latest.map_or_else(
        || Line::from(" LDAC -- ").bold(),
        |sample| {
            Line::from(format!(" LDAC {:.0} kbps ", sample.payload_kbps))
                .fg(Color::Green)
                .bold()
        },
    );
    let submit_title = latest.map_or_else(
        || Line::from(" Media submit -- ").bold(),
        |sample| {
            let peak_ms = sample.media_submit_peak.as_secs_f64() * 1000.0;
            Line::from(format!(" Media submit {peak_ms:.0} ms "))
                .fg(Color::Cyan)
                .bold()
        },
    );
    let target_rate = Series::new(
        trends
            .newest_first()
            .map(|sample| sample.map(|sample| f64::from(sample.target_kbps))),
        TARGET_COLOR,
        GraphType::Scatter,
    );
    let measured_rate = Series::new(
        trends
            .newest_first()
            .map(|sample| sample.map(|sample| sample.payload_kbps)),
        Color::Green,
        GraphType::Line,
    );
    let rate_block = Block::bordered()
        .title(rate_title)
        .border_style(Style::new().fg(Color::DarkGray))
        .title_bottom(Line::from(" • Target ").fg(TARGET_COLOR));
    plot(
        frame,
        areas[0],
        rate_block,
        None,
        &[target_rate, measured_rate],
    );

    let submit_times = Series::new(
        trends
            .newest_first()
            .map(|sample| sample.map(|sample| sample.media_submit_peak.as_secs_f64() * 1000.0)),
        Color::Cyan,
        GraphType::Line,
    );
    let submit_block = Block::bordered()
        .title(submit_title)
        .border_style(Style::new().fg(Color::DarkGray))
        .title_bottom(
            Line::from(format!(" Last {HISTORY_SECONDS}s "))
                .dark_gray()
                .right_aligned(),
        );
    plot(frame, areas[1], submit_block, Some(0.0), &[submit_times]);
}

struct Series {
    runs: Vec<Vec<(f64, f64)>>,
    color: Color,
    graph_type: GraphType,
}

impl Series {
    fn new(
        samples: impl Iterator<Item = Option<f64>>,
        color: Color,
        graph_type: GraphType,
    ) -> Self {
        let points: Vec<_> = samples
            .enumerate()
            .map(|(age, value)| value.map(|value| (-(age as f64), value)))
            .collect();
        // Each run is a separate dataset so lines cannot connect across missing readings.
        let runs = points
            .split(Option::is_none)
            .filter(|run| !run.is_empty())
            .map(|run| run.iter().flatten().copied().collect())
            .collect();
        Self {
            runs,
            color,
            graph_type,
        }
    }

    fn datasets(&self) -> impl Iterator<Item = Dataset<'_>> {
        let marker = if self.graph_type == GraphType::Scatter {
            Marker::Dot
        } else {
            Marker::Braille
        };
        self.runs.iter().map(move |run| {
            Dataset::default()
                .marker(marker)
                .graph_type(self.graph_type)
                .style(Style::new().fg(self.color))
                .data(run)
        })
    }

    fn values(&self) -> impl Iterator<Item = f64> + '_ {
        self.runs.iter().flatten().map(|&(_, value)| value)
    }
}

fn plot(frame: &mut Frame, area: Rect, block: Block<'_>, minimum: Option<f64>, series: &[Series]) {
    let datasets = series.iter().flat_map(Series::datasets).collect();
    let mut values = series.iter().flat_map(Series::values);
    let y_axis = if let Some(first) = values.next() {
        let (low, high) = values.fold((first, first), |(low, high), value| {
            (low.min(value), high.max(value))
        });
        let low = minimum.unwrap_or_else(|| low.floor());
        let high = high.ceil();
        let (low, high) = if low == high {
            (minimum.unwrap_or(low - 1.0), high + 1.0)
        } else {
            (low, high)
        };
        Axis::default()
            .bounds([low, high])
            .labels([format!("{low:.0}"), format!("{high:.0}")])
    } else {
        Axis::default().bounds([0.0, 1.0])
    };
    let chart = Chart::new(datasets)
        .block(block)
        .x_axis(Axis::default().bounds([-(HISTORY_SECONDS as f64), 0.0]))
        .y_axis(y_axis);
    frame.render_widget(chart, area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playback::telemetry::TrendSample;
    use ratatui::{Terminal, backend::TestBackend};
    use std::time::Duration;

    #[test]
    fn plots_measured_bitrate_and_target_on_one_chart() {
        let mut trends = Trends::default();
        for second in 0..3 {
            trends.record(TrendSample {
                second,
                media_submit_peak: Duration::from_millis(8),
                payload_kbps: 660.0,
                target_kbps: 492,
            });
        }
        let Ok(mut terminal) = Terminal::new(TestBackend::new(24, 12));
        let Ok(_) = terminal.draw(|frame| {
            render(
                frame,
                [Rect::new(0, 0, 24, 6), Rect::new(0, 6, 24, 6)],
                &trends,
            );
        });
        let (rows, _) = terminal.backend().buffer().content().as_chunks::<24>();
        let row_text = |index: usize| {
            rows[index]
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>()
        };
        assert!(row_text(0).contains("LDAC 660 kbps"));
        assert!(row_text(5).contains("• Target"));
        assert!(row_text(6).contains("Media submit 8 ms"));
        let plotted = || rows[1..5].iter().flat_map(|row| row.iter());
        assert!(plotted().any(|cell| cell.fg == Color::Green));
        assert!(plotted().any(|cell| cell.symbol() == "•" && cell.fg == TARGET_COLOR));
    }
}
