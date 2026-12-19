mod core;
mod crossfeed;

pub use self::{core::DspProcessor, crossfeed::CrossfeedMode};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::pcm::{SAMPLES_PER_BLOCK, SampleRate};

    #[test]
    fn non_finite_samples_do_not_poison_crossfeed() {
        let mut dsp = DspProcessor::new(SampleRate::Hz48000, CrossfeedMode::Bs2b);
        let mut block = [0.25; SAMPLES_PER_BLOCK];
        block[..4].copy_from_slice(&[f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.0]);
        dsp.process(&mut block);
        assert_eq!(&block[..4], &[0.0; 4]);
        assert!(block[4..].iter().all(|&sample| sample == 0.25));
    }

    #[test]
    fn bs2b_crossfeed_is_unity_on_mono_and_feeds_low_frequencies_across_channels() {
        let mut mono_dsp = DspProcessor::new(SampleRate::Hz48000, CrossfeedMode::Bs2b);
        let mut mono = [0.5_f32; SAMPLES_PER_BLOCK];
        mono_dsp.process(&mut mono);
        assert_eq!(mono, [0.5; SAMPLES_PER_BLOCK]);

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
