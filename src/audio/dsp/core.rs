use super::crossfeed::{Crossfeed, CrossfeedMode};
use crate::audio::pcm::{PcmBlock, SampleRate};

pub struct DspProcessor {
    crossfeed: Option<Crossfeed>,
}

impl DspProcessor {
    pub fn new(sample_rate: SampleRate, crossfeed: CrossfeedMode) -> Self {
        let rate = f64::from(sample_rate.hz());
        let crossfeed = Crossfeed::from_mode(crossfeed, rate);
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
