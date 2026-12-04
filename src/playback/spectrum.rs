use crate::audio::encoder::PcmBlock;
use std::f32::consts::TAU;

pub(crate) const SPECTRUM_BANDS: usize = 24;
pub(crate) const AUDIBLE_HI_RES_SPLIT: usize = 20;
const FFT_SIZE: usize = 1024;
const FLOOR_DB: f32 = -60.0;
const MIN_FREQ_HZ: f32 = 30.0;
const AUDIBLE_MAX_HZ: f32 = 20_000.0;
const ULTRASONIC_START_HZ: f32 = 20_500.0;

pub(super) struct SpectrumAnalyzer {
    ring: [f32; FFT_SIZE],
    cursor: usize,
    filled: usize,
    window: [f32; FFT_SIZE],
}

impl SpectrumAnalyzer {
    pub(super) fn new() -> Self {
        let mut window = [0.0_f32; FFT_SIZE];
        for (index, slot) in window.iter_mut().enumerate() {
            *slot = 0.5 * (1.0 - (TAU * index as f32 / FFT_SIZE as f32).cos());
        }
        Self {
            ring: [0.0; FFT_SIZE],
            cursor: 0,
            filled: 0,
            window,
        }
    }

    pub(super) fn reset(&mut self) {
        self.ring.fill(0.0);
        self.cursor = 0;
        self.filled = 0;
    }

    pub(super) fn push(&mut self, block: &PcmBlock) {
        for &[left, right] in block.as_chunks::<2>().0 {
            let left = if left.is_finite() {
                left.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            let right = if right.is_finite() {
                right.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            self.ring[self.cursor] = 0.5 * (left + right);
            self.cursor = (self.cursor + 1) & (FFT_SIZE - 1);
            self.filled = (self.filled + 1).min(FFT_SIZE);
        }
    }

    pub(super) fn compute(&self, sample_rate_hz: u32) -> ([i8; SPECTRUM_BANDS], Option<i8>) {
        if self.filled < FFT_SIZE / 2 {
            let ultrasonic = (sample_rate_hz > 48_000).then_some(FLOOR_DB as i8);
            return ([FLOOR_DB as i8; SPECTRUM_BANDS], ultrasonic);
        }
        let mut real = [0.0_f32; FFT_SIZE];
        let mut imag = [0.0_f32; FFT_SIZE];
        for (offset, slot) in real.iter_mut().enumerate() {
            let sample = self.ring[(self.cursor + offset) & (FFT_SIZE - 1)];
            *slot = sample * self.window[offset];
        }
        fft_in_place(&mut real, &mut imag);

        // Hann coherent gain is 0.5 and single-sided scaling is 2/N -> 4/N total.
        let scale = 4.0 / FFT_SIZE as f32;
        let half = FFT_SIZE / 2;
        let mut magnitudes = [0.0_f32; FFT_SIZE / 2];
        for bin in 1..half {
            magnitudes[bin] = real[bin].hypot(imag[bin]) * scale;
        }

        let sample_rate = sample_rate_hz as f32;
        let nyquist = sample_rate * 0.5;
        let bin_hz = sample_rate / FFT_SIZE as f32;
        let hi_res = sample_rate_hz > 48_000;
        let mut bands = [FLOOR_DB as i8; SPECTRUM_BANDS];

        if hi_res {
            fill_log_bands(
                &magnitudes,
                bin_hz,
                MIN_FREQ_HZ,
                AUDIBLE_MAX_HZ,
                &mut bands[..AUDIBLE_HI_RES_SPLIT],
            );
            fill_log_bands(
                &magnitudes,
                bin_hz,
                AUDIBLE_MAX_HZ,
                nyquist,
                &mut bands[AUDIBLE_HI_RES_SPLIT..],
            );
            let start_bin = ((ULTRASONIC_START_HZ / bin_hz).ceil() as usize).clamp(1, half - 1);
            let peak = magnitudes[start_bin..half]
                .iter()
                .copied()
                .fold(0.0_f32, f32::max);
            (bands, Some(amplitude_to_db_i8(peak)))
        } else {
            fill_log_bands(
                &magnitudes,
                bin_hz,
                MIN_FREQ_HZ,
                AUDIBLE_MAX_HZ.min(nyquist),
                &mut bands,
            );
            (bands, None)
        }
    }
}

fn fill_log_bands(
    magnitudes: &[f32],
    bin_hz: f32,
    low_hz: f32,
    high_hz: f32,
    output: &mut [i8],
) {
    let count = output.len();
    let max_bin = magnitudes.len() - 1;
    let ratio = high_hz / low_hz;
    for (index, slot) in output.iter_mut().enumerate() {
        let start_hz = low_hz * ratio.powf(index as f32 / count as f32);
        let end_hz = low_hz * ratio.powf((index + 1) as f32 / count as f32);
        let start_bin = ((start_hz / bin_hz).floor() as usize).clamp(1, max_bin);
        let end_bin = ((end_hz / bin_hz).ceil() as usize).clamp(start_bin, max_bin);
        let peak = magnitudes[start_bin..=end_bin]
            .iter()
            .copied()
            .fold(0.0_f32, f32::max);
        *slot = amplitude_to_db_i8(peak);
    }
}

fn amplitude_to_db_i8(amplitude: f32) -> i8 {
    if amplitude <= 0.0 {
        return FLOOR_DB as i8;
    }
    (20.0 * amplitude.log10()).clamp(FLOOR_DB, 0.0).round() as i8
}

fn fft_in_place(real: &mut [f32; FFT_SIZE], imag: &mut [f32; FFT_SIZE]) {
    // Bit-reversal permutation.
    let mut rev = 0usize;
    for index in 1..FFT_SIZE {
        let mut bit = FFT_SIZE >> 1;
        while rev & bit != 0 {
            rev ^= bit;
            bit >>= 1;
        }
        rev ^= bit;
        if index < rev {
            real.swap(index, rev);
            imag.swap(index, rev);
        }
    }

    // Iterative radix-2 butterflies.
    let mut len = 2usize;
    while len <= FFT_SIZE {
        let half = len >> 1;
        let angle_step = -TAU / len as f32;
        let step_re = angle_step.cos();
        let step_im = angle_step.sin();
        let mut start = 0usize;
        while start < FFT_SIZE {
            let mut twiddle_re = 1.0_f32;
            let mut twiddle_im = 0.0_f32;
            for offset in 0..half {
                let even = start + offset;
                let odd = even + half;
                let prod_re = real[odd] * twiddle_re - imag[odd] * twiddle_im;
                let prod_im = real[odd] * twiddle_im + imag[odd] * twiddle_re;
                real[odd] = real[even] - prod_re;
                imag[odd] = imag[even] - prod_im;
                real[even] += prod_re;
                imag[even] += prod_im;
                let next_re = twiddle_re * step_re - twiddle_im * step_im;
                twiddle_im = twiddle_re * step_im + twiddle_im * step_re;
                twiddle_re = next_re;
            }
            start += len;
        }
        len <<= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::encoder::SAMPLES_PER_BLOCK;

    fn feed_sine(analyzer: &mut SpectrumAnalyzer, sample_rate_hz: u32, freq_hz: f32) {
        let mut block = [0.0_f32; SAMPLES_PER_BLOCK];
        for block_index in 0..10 {
            for (frame_offset, frame) in block.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let sample = ((block_index * 128 + frame_offset) as f32 * TAU * freq_hz
                    / sample_rate_hz as f32)
                    .sin();
                *frame = [sample, sample];
            }
            analyzer.push(&block);
        }
    }

    #[test]
    fn detects_audible_sine_and_ultrasonic_hi_res_energy_at_96khz() {
        let mut audible = SpectrumAnalyzer::new();
        feed_sine(&mut audible, 96_000, 1_000.0);
        let (bands, ultrasonic) = audible.compute(96_000);
        let peak_band = bands
            .iter()
            .enumerate()
            .max_by_key(|&(_, value)| value)
            .map(|(index, &value)| (index, value));
        assert!(
            matches!(peak_band, Some((index, value)) if (8..=13).contains(&index) && value >= -3),
            "expected 1 kHz peak near 0 dB in mid band, got {peak_band:?}"
        );
        assert!(
            ultrasonic.is_some_and(|db| db <= -55),
            "expected no ultrasonic energy for 1 kHz sine, got {ultrasonic:?}"
        );

        let mut hi_res = SpectrumAnalyzer::new();
        feed_sine(&mut hi_res, 96_000, 28_000.0);
        let (hi_bands, hi_ultrasonic) = hi_res.compute(96_000);
        assert!(
            hi_ultrasonic.is_some_and(|db| db >= -3),
            "expected 28 kHz ultrasonic peak near 0 dB, got {hi_ultrasonic:?}"
        );
        assert!(
            hi_bands[AUDIBLE_HI_RES_SPLIT..]
                .iter()
                .any(|&db| db >= -3),
            "expected energy in ultrasonic bands: {:?}",
            &hi_bands[AUDIBLE_HI_RES_SPLIT..]
        );
    }

    #[test]
    fn omits_ultrasonic_reading_at_48khz() {
        let mut analyzer = SpectrumAnalyzer::new();
        feed_sine(&mut analyzer, 48_000, 440.0);
        let (_, ultrasonic) = analyzer.compute(48_000);
        assert_eq!(ultrasonic, None);
    }
}
