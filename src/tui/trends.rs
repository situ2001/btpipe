use crate::playback::telemetry::TrendSample;
use std::{collections::BTreeMap, time::Instant};

pub(super) const HISTORY_SECONDS: usize = 30;

#[derive(Default)]
pub(super) struct Trends {
    address: Option<String>,
    started: Option<Instant>,
    newest_second: u64,
    samples: BTreeMap<u64, TrendSample>,
}

impl Trends {
    pub(super) fn start_stream(&mut self, now: Instant, address: &str) {
        *self = Self {
            address: Some(address.to_owned()),
            started: Some(now),
            ..Self::default()
        };
    }

    pub(super) fn ensure_started(&mut self, now: Instant, address: &str) {
        if self.started.is_none() || self.address.as_deref() != Some(address) {
            self.start_stream(now, address);
        }
    }

    pub(super) fn stop_stream(&mut self) {
        self.started = None;
    }

    pub(super) fn record(&mut self, sample: TrendSample) {
        self.newest_second = self.newest_second.max(sample.second);
        self.samples.insert(sample.second, sample);
    }

    pub(super) fn update(&mut self, now: Instant, address: Option<&str>) {
        if self.address.as_deref() != address {
            self.address = address.map(str::to_owned);
            self.started = None;
            self.newest_second = 0;
            self.samples.clear();
            return;
        }
        if let Some(started) = self.started {
            // The worker reports completed seconds, plus the final partial second.
            let completed_second = now
                .saturating_duration_since(started)
                .as_secs()
                .saturating_sub(1);
            self.newest_second = self.newest_second.max(completed_second);
        }
        while self
            .samples
            .first_key_value()
            .is_some_and(|(&second, _)| self.newest_second - second >= HISTORY_SECONDS as u64)
        {
            self.samples.pop_first();
        }
    }

    pub(super) fn has_samples(&self) -> bool {
        !self.samples.is_empty()
    }

    pub(super) fn newest_first(&self) -> impl Iterator<Item = Option<TrendSample>> + '_ {
        (0..HISTORY_SECONDS).map(|age| {
            self.newest_second
                .checked_sub(age as u64)
                .and_then(|second| self.samples.get(&second).copied())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn sample(second: u64, submit_ms: u64, payload_kbps: f64, target_kbps: u32) -> TrendSample {
        TrendSample {
            second,
            media_submit_peak: Duration::from_millis(submit_ms),
            payload_kbps,
            target_kbps,
        }
    }

    #[test]
    fn keeps_readings_in_the_same_second_and_leaves_gaps() {
        let mut trends = Trends::default();
        let start = Instant::now();
        trends.start_stream(start, "headset-a");
        trends.record(sample(0, 8, 660.0, 660));
        trends.record(sample(2, 35, 534.0, 492));
        trends.update(start + Duration::from_secs(4), Some("headset-a"));

        let samples: Vec<_> = trends
            .newest_first()
            .take(4)
            .map(|sample| {
                sample.map(|sample| {
                    (
                        sample.media_submit_peak.as_millis(),
                        sample.payload_kbps,
                        sample.target_kbps,
                    )
                })
            })
            .collect();
        assert_eq!(
            samples,
            vec![None, Some((35, 534.0, 492)), None, Some((8, 660.0, 660))]
        );
    }

    #[test]
    fn history_ages_out_and_does_not_follow_another_device_or_stream() {
        let mut trends = Trends::default();
        let start = Instant::now();
        trends.start_stream(start, "headset-a");
        trends.record(sample(0, 8, 660.0, 660));

        let later = start + Duration::from_secs(HISTORY_SECONDS as u64 + 1);
        trends.update(later, Some("headset-a"));
        assert!(trends.newest_first().all(|sample| sample.is_none()));

        trends.record(sample(HISTORY_SECONDS as u64, 8, 660.0, 660));
        assert!(trends.newest_first().any(|sample| sample.is_some()));
        trends.update(later, Some("headset-b"));
        assert!(trends.newest_first().all(|sample| sample.is_none()));

        trends.start_stream(later, "headset-b");
        trends.record(sample(0, 8, 660.0, 660));
        trends.start_stream(later, "headset-b");
        assert!(trends.newest_first().all(|sample| sample.is_none()));
    }

    #[test]
    fn freezes_history_after_stop_and_keeps_samples_across_restarts_on_same_stream() {
        let mut trends = Trends::default();
        let start = Instant::now();
        trends.ensure_started(start, "headset-a");
        trends.record(sample(0, 8, 660.0, 660));
        trends.record(sample(1, 10, 990.0, 990));

        // Reconfiguring sample rate emits CaptureReady again on the same stream.
        trends.ensure_started(start + Duration::from_secs(3), "headset-a");
        trends.record(sample(3, 12, 990.0, 990));
        assert_eq!(trends.samples.len(), 3);

        // Stopping freezes the timeline so idle ticks do not age out the final chart.
        trends.stop_stream();
        trends.update(
            start + Duration::from_secs(HISTORY_SECONDS as u64 + 10),
            Some("headset-a"),
        );
        assert!(trends.has_samples());
        assert_eq!(
            trends
                .newest_first()
                .next()
                .flatten()
                .map(|entry| entry.second),
            Some(3)
        );
    }
}
