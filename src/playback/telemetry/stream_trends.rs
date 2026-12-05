use crate::audio::pcm::SampleRate;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Deserialize, Serialize)]
pub(crate) struct TrendSample {
    pub(crate) second: u64,
    pub(crate) media_submit_peak: Duration,
    pub(crate) payload_kbps: f64,
    pub(crate) target_kbps: u32,
}

pub(in crate::playback) struct StreamTrends {
    started: Instant,
    rate: SampleRate,
    pending: Option<Window>,
}

struct Window {
    second: u64,
    submit_peak: Duration,
    payload_bytes: u64,
    pcm_frames: u64,
}

impl Window {
    fn sample(self, target_kbps: u32, rate: SampleRate) -> TrendSample {
        // Use the packets' audio duration, not the wall time covered by the window.
        TrendSample {
            second: self.second,
            media_submit_peak: self.submit_peak,
            payload_kbps: self.payload_bytes as f64 * 8.0 * f64::from(rate.hz())
                / (self.pcm_frames as f64 * 1000.0),
            target_kbps,
        }
    }
}

impl StreamTrends {
    pub(in crate::playback) fn new(started: Instant, rate: SampleRate) -> Self {
        Self {
            started,
            rate,
            pending: None,
        }
    }

    pub(in crate::playback) fn record(
        &mut self,
        completed: Instant,
        elapsed: Duration,
        payload_bytes: usize,
        pcm_frames: u32,
        target_kbps: u32,
    ) -> Option<TrendSample> {
        let second = (completed - self.started).as_secs();
        if let Some(window) = &mut self.pending
            && window.second == second
        {
            window.submit_peak = window.submit_peak.max(elapsed);
            window.payload_bytes += payload_bytes as u64;
            window.pcm_frames += u64::from(pcm_frames);
            return None;
        }
        self.pending
            .replace(Window {
                second,
                submit_peak: elapsed,
                payload_bytes: payload_bytes as u64,
                pcm_frames: u64::from(pcm_frames),
            })
            .map(|window| window.sample(target_kbps, self.rate))
    }

    pub(in crate::playback) fn finish(&mut self, target_kbps: u32) -> Option<TrendSample> {
        self.pending
            .take()
            .map(|window| window.sample(target_kbps, self.rate))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_audio_duration_to_weight_bitrate_and_preserves_the_submit_peak() {
        let start = Instant::now();
        let mut trends = StreamTrends::new(start, SampleRate::Hz48000);
        let mut record = |at_ms, elapsed_ms, payload_bytes, frames, target| {
            trends.record(
                start + Duration::from_millis(at_ms),
                Duration::from_millis(elapsed_ms),
                payload_bytes,
                frames,
                target,
            )
        };
        // One LDAC frame at 660 kbps, then three at 492 kbps.
        assert!(record(20, 24, 220, 128, 660).is_none());
        assert!(record(999, 1, 492, 384, 492).is_none());
        let Some(first) = record(1000, 7, 164, 128, 492) else {
            panic!("expected the first completed second");
        };
        assert_eq!(first.second, 0);
        assert_eq!(first.media_submit_peak, Duration::from_millis(24));
        assert_eq!(first.target_kbps, 492);
        assert!((first.payload_kbps - (660.0 + 3.0 * 492.0) / 4.0).abs() < 1e-9);

        let Some(second) = record(3500, 4, 660, 384, 492) else {
            panic!("expected a sample before the gap");
        };
        assert_eq!(second.second, 1);
        assert!((second.payload_kbps - 492.0).abs() < 1e-9);
        let Some(last) = trends.finish(660) else {
            panic!("expected the final partial second");
        };
        assert_eq!(last.second, 3);
        assert!((last.payload_kbps - 660.0).abs() < 1e-9);
        assert!(trends.finish(660).is_none());
    }
}
