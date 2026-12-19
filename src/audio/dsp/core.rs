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
            *frame = crossfeed.process(*frame);
        }
    }
}
