use super::FLOOR_DB;
use crate::audio::pcm::SampleRate;
use rustfft::{Fft, FftPlanner, num_complex::Complex32};
use std::{array, f32::consts::TAU, ops::Range, sync::Arc};

pub(crate) const SPECTRUM_BANDS: usize = 24;
pub(crate) const AUDIBLE_HI_RES_SPLIT: usize = 20;
pub(super) const FFT_SIZE: usize = 1024;
const HALF: usize = FFT_SIZE / 2;
const MIN_FREQ_HZ: f32 = 30.0;
const AUDIBLE_MAX_HZ: f32 = 20_000.0;
const ULTRASONIC_START_HZ: f32 = 20_500.0;

pub(super) struct SpectrumAnalyzer {
    fft: Arc<dyn Fft<f32>>,
    buffer: [Complex32; FFT_SIZE],
    scratch: Vec<Complex32>,
    hann: [f32; FFT_SIZE],
    bands: [Range<usize>; SPECTRUM_BANDS],
    ultrasonic: Option<Range<usize>>,
}

impl SpectrumAnalyzer {
    pub(super) fn new(rate: SampleRate) -> Self {
        let bin_hz = rate.hz() as f32 / FFT_SIZE as f32;
        let mut bands = array::from_fn(|_| 0..0);
        let ultrasonic = if rate.hz() > 48_000 {
            let (audible, high) = bands.split_at_mut(AUDIBLE_HI_RES_SPLIT);
            log_bands(audible, bin_hz, MIN_FREQ_HZ, AUDIBLE_MAX_HZ);
            log_bands(high, bin_hz, AUDIBLE_MAX_HZ, rate.hz() as f32 * 0.5);
            Some((ULTRASONIC_START_HZ / bin_hz).ceil() as usize..HALF)
        } else {
            log_bands(&mut bands, bin_hz, MIN_FREQ_HZ, AUDIBLE_MAX_HZ);
            None
        };
        let fft = FftPlanner::<f32>::new().plan_fft_forward(FFT_SIZE);
        Self {
            scratch: vec![Complex32::default(); fft.get_inplace_scratch_len()],
            fft,
            buffer: [Complex32::default(); FFT_SIZE],
            hann: array::from_fn(|index| {
                0.5 * (1.0 - (TAU * index as f32 / FFT_SIZE as f32).cos())
            }),
            bands,
            ultrasonic,
        }
    }

    pub(super) fn push(&mut self, index: usize, mono: f32) {
        self.buffer[index] = Complex32::new(mono * self.hann[index], 0.0);
    }

    pub(super) fn compute(&mut self) -> ([i8; SPECTRUM_BANDS], Option<i8>) {
        self.fft
            .process_with_scratch(&mut self.buffer, &mut self.scratch);
        let mag_sq: [f32; HALF] = array::from_fn(|bin| self.buffer[bin].norm_sqr());
        let peak_db = |bins: &Range<usize>| {
            let peak = mag_sq[bins.clone()].iter().copied().fold(0.0_f32, f32::max);
            // Hann coherent gain is 0.5 and single-sided scaling is 2/N.
            const SCALE: f32 = 4.0 / FFT_SIZE as f32;
            (10.0 * (peak * SCALE * SCALE).log10())
                .clamp(FLOOR_DB, 0.0)
                .round() as i8
        };
        (
            self.bands.each_ref().map(peak_db),
            self.ultrasonic.as_ref().map(peak_db),
        )
    }
}

fn log_bands(bands: &mut [Range<usize>], bin_hz: f32, low_hz: f32, high_hz: f32) {
    let count = bands.len();
    let ratio = high_hz / low_hz;
    let mut edge = low_hz / bin_hz;
    for (index, bins) in bands.iter_mut().enumerate() {
        let start = (edge.floor() as usize).max(1);
        edge = low_hz * ratio.powf((index + 1) as f32 / count as f32) / bin_hz;
        *bins = start..(edge.ceil() as usize + 1).min(HALF);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine_spectrum(rate: SampleRate, freq_hz: f32) -> ([i8; SPECTRUM_BANDS], Option<i8>) {
        let mut analyzer = SpectrumAnalyzer::new(rate);
        for index in 0..FFT_SIZE {
            let sample = (index as f32 * TAU * freq_hz / rate.hz() as f32).sin();
            analyzer.push(index, sample);
        }
        analyzer.compute()
    }

    #[test]
    fn detects_audible_sine_and_ultrasonic_hi_res_energy_at_96khz() {
        let (bands, ultrasonic) = sine_spectrum(SampleRate::Hz96000, 1_000.0);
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

        let (hi_bands, hi_ultrasonic) = sine_spectrum(SampleRate::Hz96000, 28_000.0);
        assert!(
            hi_ultrasonic.is_some_and(|db| db >= -3),
            "expected 28 kHz ultrasonic peak near 0 dB, got {hi_ultrasonic:?}"
        );
        assert!(
            hi_bands[AUDIBLE_HI_RES_SPLIT..].iter().any(|&db| db >= -3),
            "expected energy in ultrasonic bands: {:?}",
            &hi_bands[AUDIBLE_HI_RES_SPLIT..]
        );
    }

    #[test]
    fn omits_ultrasonic_reading_at_48khz() {
        let (_, ultrasonic) = sine_spectrum(SampleRate::Hz48000, 440.0);
        assert_eq!(ultrasonic, None);
    }
}
