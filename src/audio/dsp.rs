use super::encoder::{PcmBlock, SampleRate};
use serde::{Deserialize, Serialize};
use std::f64::consts::TAU;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize, clap::ValueEnum)]
pub enum CrossfeedMode {
    #[default]
    #[value(name = "off")]
    Off,
    #[value(name = "bs2b")]
    Bs2b,
}

impl CrossfeedMode {
    pub const OPTIONS: [Self; 2] = [Self::Off, Self::Bs2b];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Bs2b => "BS2B",
        }
    }
}

/// Unity-mono complementary BS2B crossfeed (700 Hz cutoff, 4.5 dB low-frequency feed).
#[derive(Clone, Copy)]
struct Bs2bCrossfeed {
    input_gain: f64,
    pole: f64,
    lp_left: f64,
    lp_right: f64,
}

impl Bs2bCrossfeed {
    fn new(sample_rate: f64) -> Self {
        const CUTOFF_HZ: f64 = 700.0;
        const FEED_DB: f64 = 4.5;
        let ratio = 10_f64.powf(-FEED_DB / 20.0);
        let dc_cross = ratio / (1.0 + ratio);
        let pole = (-TAU * CUTOFF_HZ / sample_rate).exp();
        Self {
            input_gain: dc_cross * (1.0 - pole),
            pole,
            lp_left: 0.0,
            lp_right: 0.0,
        }
    }

    fn process(&mut self, left: f64, right: f64) -> (f64, f64) {
        self.lp_left = self.input_gain * left + self.pole * self.lp_left;
        self.lp_right = self.input_gain * right + self.pole * self.lp_right;
        (
            left - self.lp_left + self.lp_right,
            right - self.lp_right + self.lp_left,
        )
    }
}

pub struct DspProcessor {
    crossfeed: Option<Bs2bCrossfeed>,
}

impl DspProcessor {
    pub fn new(sample_rate: SampleRate, crossfeed: CrossfeedMode) -> Self {
        let rate = f64::from(sample_rate.hz());
        let crossfeed = matches!(crossfeed, CrossfeedMode::Bs2b).then(|| Bs2bCrossfeed::new(rate));
        Self { crossfeed }
    }

    pub fn process(&mut self, block: &mut PcmBlock) {
        let Some(crossfeed) = &mut self.crossfeed else {
            return;
        };
        let (frames, _) = block.as_chunks_mut::<2>();
        for frame in frames {
            let (left, right) = crossfeed.process(f64::from(frame[0]), f64::from(frame[1]));
            frame[0] = left as f32;
            frame[1] = right as f32;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::encoder::SAMPLES_PER_BLOCK;

    #[test]
    fn bs2b_crossfeed_is_unity_on_mono_and_feeds_low_frequencies_across_channels() {
        let mut mono_dsp = DspProcessor::new(SampleRate::Hz48000, CrossfeedMode::Bs2b);
        let mut mono = [0.5_f32; SAMPLES_PER_BLOCK];
        mono_dsp.process(&mut mono);
        assert!(mono.iter().all(|&sample| (sample - 0.5).abs() < 1e-5));

        let mut stereo_dsp = DspProcessor::new(SampleRate::Hz48000, CrossfeedMode::Bs2b);
        let mut block = [0.0_f32; SAMPLES_PER_BLOCK];
        for _ in 0..8 {
            for frame in block.as_chunks_mut::<2>().0 {
                frame[0] = 1.0;
                frame[1] = 0.0;
            }
            stereo_dsp.process(&mut block);
        }
        let last_left = block[SAMPLES_PER_BLOCK - 2];
        let last_right = block[SAMPLES_PER_BLOCK - 1];
        let separation_db = 20.0 * (last_left / last_right).log10();
        assert!(
            (separation_db - 4.5).abs() < 0.2,
            "expected ~4.5 dB DC separation, got {separation_db:.2} dB"
        );
    }
}
