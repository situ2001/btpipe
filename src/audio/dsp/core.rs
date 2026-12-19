use super::crossfeed::{Crossfeed, CrossfeedMode};
use crate::audio::pcm::{PcmBlock, SampleRate};

pub struct DspProcessor {
    crossfeed: Option<Crossfeed>,
    fade: FadeIn,
}

impl DspProcessor {
    pub fn new(sample_rate: SampleRate, crossfeed: CrossfeedMode) -> Self {
        Self {
            crossfeed: Crossfeed::from_mode(crossfeed, f64::from(sample_rate.hz())),
            fade: FadeIn::new(sample_rate),
        }
    }

    pub fn discontinuity(&mut self) {
        if let Some(crossfeed) = &mut self.crossfeed {
            crossfeed.reset();
        }
        self.fade.position = 0;
    }

    pub fn process(&mut self, block: &mut PcmBlock) {
        let (frames, _) = block.as_chunks_mut::<2>();
        if let Some(crossfeed) = &mut self.crossfeed {
            for frame in &mut *frames {
                *frame = crossfeed.process(*frame);
            }
        }
        self.fade.apply(frames);
    }
}

struct FadeIn {
    position: usize,
    unity_frame: usize,
}

impl FadeIn {
    fn new(rate: SampleRate) -> Self {
        // Four milliseconds, including both the silent and unity endpoints.
        let frames = (rate.hz() * 4 + 500) / 1000;
        Self {
            position: 0,
            unity_frame: frames as usize - 1,
        }
    }

    fn apply(&mut self, frames: &mut [[f32; 2]]) {
        if self.position == self.unity_frame {
            return;
        }
        for frame in frames.iter_mut().take(self.unity_frame - self.position) {
            let phase = self.position as f32 / self.unity_frame as f32;
            let gain = 0.5 - 0.5 * (std::f32::consts::PI * phase).cos();
            frame[0] *= gain;
            frame[1] *= gain;
            self.position += 1;
        }
    }
}
