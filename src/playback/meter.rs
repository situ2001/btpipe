use super::spectrum::{SPECTRUM_BANDS, SpectrumAnalyzer};
use crate::audio::encoder::PcmBlock;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

pub(crate) const FLOOR_DB: f32 = -60.0;
const EMIT_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
pub(crate) struct LevelReading {
    pub left_peak_db: f32,
    pub right_peak_db: f32,
    pub left_rms_db: f32,
    pub right_rms_db: f32,
    pub clipped: u32,
    #[serde(default = "default_spectrum")]
    pub spectrum_db: [i8; SPECTRUM_BANDS],
    #[serde(default)]
    pub ultrasonic_db: Option<i8>,
}

const fn default_spectrum() -> [i8; SPECTRUM_BANDS] {
    [FLOOR_DB as i8; SPECTRUM_BANDS]
}

impl Default for LevelReading {
    fn default() -> Self {
        Self {
            left_peak_db: FLOOR_DB,
            right_peak_db: FLOOR_DB,
            left_rms_db: FLOOR_DB,
            right_rms_db: FLOOR_DB,
            clipped: 0,
            spectrum_db: default_spectrum(),
            ultrasonic_db: None,
        }
    }
}

pub(super) struct LevelMeter {
    left_peak: f32,
    right_peak: f32,
    left_sum_sq: f64,
    right_sum_sq: f64,
    frames: u32,
    clipped: u32,
    next_emit: Option<Instant>,
    spectrum: SpectrumAnalyzer,
}

impl LevelMeter {
    pub(super) fn new() -> Self {
        Self {
            left_peak: 0.0,
            right_peak: 0.0,
            left_sum_sq: 0.0,
            right_sum_sq: 0.0,
            frames: 0,
            clipped: 0,
            next_emit: None,
            spectrum: SpectrumAnalyzer::new(),
        }
    }

    pub(super) fn reset(&mut self) {
        self.clear_window();
        self.next_emit = None;
        self.spectrum.reset();
    }

    pub(super) fn observe(
        &mut self,
        block: &PcmBlock,
        sample_rate_hz: u32,
        now: Instant,
    ) -> Option<LevelReading> {
        self.spectrum.push(block);
        let (frames, _) = block.as_chunks::<2>();
        for &[left, right] in frames {
            let left_abs = sample_amplitude(left, &mut self.clipped);
            let right_abs = sample_amplitude(right, &mut self.clipped);
            self.left_peak = self.left_peak.max(left_abs);
            self.right_peak = self.right_peak.max(right_abs);
            self.left_sum_sq += f64::from(left_abs) * f64::from(left_abs);
            self.right_sum_sq += f64::from(right_abs) * f64::from(right_abs);
        }
        self.frames += frames.len() as u32;

        let due = *self.next_emit.get_or_insert(now + EMIT_INTERVAL);
        if now < due {
            return None;
        }
        let next = due + EMIT_INTERVAL;
        self.next_emit = Some(if next <= now {
            now + EMIT_INTERVAL
        } else {
            next
        });
        let count = f64::from(self.frames.max(1));
        let (spectrum_db, ultrasonic_db) = self.spectrum.compute(sample_rate_hz);
        let reading = LevelReading {
            left_peak_db: linear_to_db(self.left_peak),
            right_peak_db: linear_to_db(self.right_peak),
            left_rms_db: linear_to_db((self.left_sum_sq / count).sqrt() as f32),
            right_rms_db: linear_to_db((self.right_sum_sq / count).sqrt() as f32),
            clipped: self.clipped,
            spectrum_db,
            ultrasonic_db,
        };
        self.clear_window();
        Some(reading)
    }

    fn clear_window(&mut self) {
        self.left_peak = 0.0;
        self.right_peak = 0.0;
        self.left_sum_sq = 0.0;
        self.right_sum_sq = 0.0;
        self.frames = 0;
        self.clipped = 0;
    }
}

fn sample_amplitude(sample: f32, clipped: &mut u32) -> f32 {
    if !sample.is_finite() {
        *clipped += 1;
        return 1.0;
    }
    let abs = sample.abs();
    if abs > 1.0 {
        *clipped += 1;
        return 1.0;
    }
    abs
}

fn linear_to_db(amplitude: f32) -> f32 {
    if amplitude <= 0.0 {
        FLOOR_DB
    } else {
        (20.0 * amplitude.log10()).max(FLOOR_DB)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::encoder::SAMPLES_PER_BLOCK;

    #[test]
    fn measures_stereo_peak_rms_and_clip_count() {
        let mut meter = LevelMeter::new();
        let start = Instant::now();
        let mut block = [0.0; SAMPLES_PER_BLOCK];
        for frame in block.as_chunks_mut::<2>().0 {
            frame[0] = 0.5;
            frame[1] = 0.25;
        }
        block[1] = 1.5;
        block[3] = f32::NAN;

        assert!(meter.observe(&block, 48_000, start).is_none());
        let Some(reading) = meter.observe(&block, 48_000, start + EMIT_INTERVAL) else {
            panic!("expected level reading once emit interval elapses");
        };
        assert!((reading.left_peak_db - (-6.02)).abs() < 0.05);
        assert!((reading.left_rms_db - (-6.02)).abs() < 0.05);
        assert!((reading.right_peak_db - 0.0).abs() < 0.01);
        assert_eq!(reading.clipped, 4);
    }
}
