use super::{
    FLOOR_DB, SPECTRUM_BANDS,
    spectrum::{FFT_SIZE, SpectrumAnalyzer},
};
use crate::audio::pcm::{FRAMES_PER_BLOCK, PcmBlock, SampleRate};
use serde::{Deserialize, Serialize};

const EMIT_RATE_HZ: u32 = 20;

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

pub(in crate::playback) struct LevelMeter {
    left_peak: f32,
    right_peak: f32,
    left_sum_sq: f64,
    right_sum_sq: f64,
    frames: usize,
    window_frames: usize,
    clipped: u32,
    spectrum: SpectrumAnalyzer,
}

impl LevelMeter {
    pub(in crate::playback) fn new(rate: SampleRate) -> Self {
        // Emit after a whole encoder block, including the last partial period.
        let window_frames =
            ((rate.hz() / EMIT_RATE_HZ) as usize).next_multiple_of(FRAMES_PER_BLOCK);
        Self {
            left_peak: 0.0,
            right_peak: 0.0,
            left_sum_sq: 0.0,
            right_sum_sq: 0.0,
            frames: 0,
            clipped: 0,
            window_frames,
            spectrum: SpectrumAnalyzer::new(rate),
        }
    }

    pub(in crate::playback) fn observe(&mut self, block: &PcmBlock) -> Option<LevelReading> {
        let spectrum_offset = self.frames.checked_sub(self.window_frames - FFT_SIZE);
        let (frames, _) = block.as_chunks::<2>();
        for (index, &[left, right]) in frames.iter().enumerate() {
            let (left_abs, left) = measure_sample(left, &mut self.clipped);
            let (right_abs, right) = measure_sample(right, &mut self.clipped);
            if let Some(offset) = spectrum_offset {
                self.spectrum.push(offset + index, 0.5 * (left + right));
            }
            self.left_peak = self.left_peak.max(left_abs);
            self.right_peak = self.right_peak.max(right_abs);
            self.left_sum_sq += f64::from(left_abs) * f64::from(left_abs);
            self.right_sum_sq += f64::from(right_abs) * f64::from(right_abs);
        }
        self.frames += frames.len();

        if self.frames < self.window_frames {
            return None;
        }
        let count = self.frames as f64;
        let (spectrum_db, ultrasonic_db) = self.spectrum.compute();
        let reading = LevelReading {
            left_peak_db: linear_to_db(self.left_peak),
            right_peak_db: linear_to_db(self.right_peak),
            left_rms_db: linear_to_db((self.left_sum_sq / count).sqrt() as f32),
            right_rms_db: linear_to_db((self.right_sum_sq / count).sqrt() as f32),
            clipped: self.clipped,
            spectrum_db,
            ultrasonic_db,
        };
        self.reset();
        Some(reading)
    }

    pub(in crate::playback) fn reset(&mut self) {
        self.left_peak = 0.0;
        self.right_peak = 0.0;
        self.left_sum_sq = 0.0;
        self.right_sum_sq = 0.0;
        self.frames = 0;
        self.clipped = 0;
    }
}

// Count invalid samples as full-scale clips but keep them out of the FFT.
fn measure_sample(sample: f32, clipped: &mut u32) -> (f32, f32) {
    if !sample.is_finite() {
        *clipped += 1;
        return (1.0, 0.0);
    }
    let abs = sample.abs();
    if abs > 1.0 {
        *clipped += 1;
        return (1.0, sample.signum());
    }
    (abs, sample)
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
    use crate::audio::pcm::SAMPLES_PER_BLOCK;

    #[test]
    fn spectrum_uses_the_last_fft_size_frames_of_each_complete_window() {
        for rate in SampleRate::OPTIONS {
            let mut meter = LevelMeter::new(rate);
            let blocks = (rate.hz() as usize / 20).div_ceil(FRAMES_PER_BLOCK);
            let tone = std::array::from_fn(|index| if index / 2 % 8 < 4 { 1.0 } else { -1.0 });
            let silence = [0.0; SAMPLES_PER_BLOCK];
            for tone_at_end in [true, false] {
                for index in 0..blocks {
                    let at_end = (blocks - index) * FRAMES_PER_BLOCK <= FFT_SIZE;
                    let block = if tone_at_end == at_end {
                        &tone
                    } else {
                        &silence
                    };
                    let reading = meter.observe(block);
                    if index + 1 < blocks {
                        assert!(reading.is_none());
                        continue;
                    }
                    let Some(reading) = reading else {
                        panic!("missing reading")
                    };
                    assert_eq!(reading.left_peak_db, 0.0);
                    assert_eq!(reading.spectrum_db != default_spectrum(), tone_at_end);
                }
            }
        }
    }

    #[test]
    fn measures_stereo_peak_rms_and_clip_count() {
        let mut meter = LevelMeter::new(SampleRate::Hz48000);
        let mut block = [0.0; SAMPLES_PER_BLOCK];
        for frame in block.as_chunks_mut::<2>().0 {
            frame[0] = 0.5;
            frame[1] = 0.25;
        }
        block[1] = 1.5;
        block[3] = f32::NAN;

        // 48 kHz / 20 Hz = 2400 frames; 18 * 128 = 2304 < 2400, 19th block emits.
        for _ in 0..18 {
            assert!(meter.observe(&block).is_none());
        }
        let Some(reading) = meter.observe(&block) else {
            panic!("expected level reading once frame window completes");
        };
        assert!((reading.left_peak_db - (-6.02)).abs() < 0.05);
        assert!((reading.left_rms_db - (-6.02)).abs() < 0.05);
        assert!((reading.right_peak_db - 0.0).abs() < 0.01);
        assert_eq!(reading.clipped, 19 * 2);
    }
}
