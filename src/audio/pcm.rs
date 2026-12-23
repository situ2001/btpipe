use serde::{Deserialize, Serialize};

pub const SAMPLE_RATE: u32 = 48_000;
pub const FRAMES_PER_BLOCK: usize = 128;
pub const SAMPLES_PER_BLOCK: usize = FRAMES_PER_BLOCK * 2;
/// Interleaved stereo samples at the playback sample rate.
pub type PcmBlock = [f32; SAMPLES_PER_BLOCK];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize, clap::ValueEnum)]
pub enum SampleRate {
    #[value(name = "44100")]
    Hz44100,
    #[default]
    #[value(name = "48000")]
    Hz48000,
    #[value(name = "88200")]
    Hz88200,
    #[value(name = "96000")]
    Hz96000,
}

impl SampleRate {
    pub const OPTIONS: [Self; 4] = [Self::Hz44100, Self::Hz48000, Self::Hz88200, Self::Hz96000];

    pub const fn hz(self) -> u32 {
        match self {
            Self::Hz44100 => 44_100,
            Self::Hz48000 => SAMPLE_RATE,
            Self::Hz88200 => 88_200,
            Self::Hz96000 => 96_000,
        }
    }

    pub const fn from_hz(hz: u32) -> Option<Self> {
        match hz {
            44_100 => Some(Self::Hz44100),
            48_000 => Some(Self::Hz48000),
            88_200 => Some(Self::Hz88200),
            96_000 => Some(Self::Hz96000),
            _ => None,
        }
    }
}

pub(crate) struct CapturedBlock<'a> {
    pub samples: &'a mut PcmBlock,
    pub discontinuity: bool,
}

pub(super) struct BlockBuffer {
    discontinuity: bool,
    block: PcmBlock,
    frames: usize,
}

impl BlockBuffer {
    pub(super) fn new() -> Self {
        Self {
            block: [0.0; SAMPLES_PER_BLOCK],
            frames: 0,
            discontinuity: false,
        }
    }

    pub(super) fn remaining_frames(&self) -> usize {
        FRAMES_PER_BLOCK - self.frames
    }

    pub(super) fn remaining(&mut self) -> &mut [f32] {
        &mut self.block[self.frames * 2..]
    }

    pub(super) fn mark_discontinuity(&mut self) {
        self.discontinuity = true;
        self.frames = 0;
    }

    pub(super) fn finish_read(&mut self, frames: u32) -> Option<CapturedBlock<'_>> {
        self.frames += frames as usize;
        if self.frames < FRAMES_PER_BLOCK {
            return None;
        }
        self.frames = 0;
        Some(CapturedBlock {
            samples: &mut self.block,
            discontinuity: std::mem::take(&mut self.discontinuity),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_block_is_discarded_on_discontinuity() {
        let mut buffer = BlockBuffer::new();
        buffer.remaining()[..4].fill(1.0);
        assert!(buffer.finish_read(2).is_none());

        buffer.mark_discontinuity();
        buffer.remaining()[..2].fill(2.0);
        assert!(buffer.finish_read(1).is_none());
        assert_eq!(buffer.remaining_frames(), FRAMES_PER_BLOCK - 1);
        buffer.remaining().fill(3.0);

        let mut expected = [3.0; SAMPLES_PER_BLOCK];
        expected[..2].fill(2.0);
        assert_eq!(
            buffer
                .finish_read((FRAMES_PER_BLOCK - 1) as u32)
                .map(|block| (*block.samples, block.discontinuity)),
            Some((expected, true))
        );
        assert!(
            buffer
                .finish_read(FRAMES_PER_BLOCK as u32)
                .is_some_and(|block| !block.discontinuity)
        );
    }
}
