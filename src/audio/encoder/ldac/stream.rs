use super::{BitDepth, Bitrate, ChannelMode, Encoder, Packet, abr::Abr};
use crate::audio::pcm::{PcmBlock, SampleRate};
use serde::{Deserialize, Serialize};
use std::{io, time::Instant};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) enum BitrateMode {
    Fixed(Bitrate),
    #[default]
    Auto,
    AutoMin(Bitrate),
}

impl BitrateMode {
    pub(crate) fn is_auto(self) -> bool {
        matches!(self, Self::Auto | Self::AutoMin(_))
    }

    pub(crate) fn label(self, rate: SampleRate) -> String {
        match self {
            Self::Auto => "Auto".to_owned(),
            Self::AutoMin(floor) => format!("Auto ≥ {}", floor.kbps_at(rate)),
            Self::Fixed(bitrate) => format!("{} kbps", bitrate.kbps_at(rate)),
        }
    }

    fn start(self) -> io::Result<(Bitrate, Option<Abr>)> {
        let floor = match self {
            Self::Fixed(bitrate) => return Ok((bitrate, None)),
            Self::Auto => None,
            Self::AutoMin(floor) => Some(floor),
        };
        let (abr, target) = Abr::new(floor)?;
        Ok((target, Some(abr)))
    }
}

pub(crate) struct StreamEncoder {
    encoder: Encoder,
    abr: Option<Abr>,
    mode: BitrateMode,
    target: Bitrate,
}

impl StreamEncoder {
    pub(crate) fn new(
        mtu: u16,
        rate: SampleRate,
        channel_mode: ChannelMode,
        depth: BitDepth,
        mode: BitrateMode,
    ) -> io::Result<Self> {
        let (target, abr) = mode.start()?;
        let encoder = Encoder::with_format(mtu, target, rate, depth, channel_mode)?;
        Ok(Self {
            encoder,
            abr,
            mode,
            target,
        })
    }

    pub(crate) fn target_kbps(&self) -> u32 {
        self.target.kbps_at(self.encoder.sample_rate())
    }

    pub(crate) fn set_quality(&mut self, depth: BitDepth, mode: BitrateMode) -> io::Result<()> {
        let changed_mode = mode != self.mode;
        let (target, abr) = if changed_mode {
            mode.start()?
        } else {
            (self.target, None)
        };
        if depth != self.encoder.depth {
            self.encoder.set_depth(depth, target)?;
        } else if changed_mode {
            self.encoder.set_bitrate(target)?;
        }
        if changed_mode {
            self.mode = mode;
            self.abr = abr;
            self.target = target;
        }
        Ok(())
    }

    pub(crate) fn packet(&mut self, pcm: &mut PcmBlock) -> io::Result<Option<Packet<'_>>> {
        self.encoder.packet(pcm)
    }

    pub(crate) fn observe_send(
        &mut self,
        started: Instant,
        completed: Instant,
        samples: u32,
    ) -> io::Result<Option<u32>> {
        let Some(abr) = &mut self.abr else {
            return Ok(None);
        };
        let Some(target) = abr.observe_send(&mut self.encoder, started, completed, samples)? else {
            return Ok(None);
        };
        self.target = target;
        Ok(Some(self.target_kbps()))
    }
}

#[cfg(test)]
#[expect(
    clippy::unwrap_used,
    reason = "the LDAC stream fixtures must initialize and encode"
)]
mod tests {
    use super::*;
    use crate::audio::pcm::{SAMPLE_RATE, SAMPLES_PER_BLOCK};

    #[test]
    fn switching_auto_floor_and_fixed_bitrate_preserves_rtp() {
        let fixed = Bitrate::Q0;
        let floor = Bitrate::from_kbps(990).unwrap();
        let mut stream = StreamEncoder::new(
            895,
            SampleRate::default(),
            ChannelMode::Stereo,
            BitDepth::Float32,
            BitrateMode::Auto,
        )
        .unwrap();
        let mut sequence = 0u16;
        let mut timestamp = 0u32;
        let mut pcm = [0.2; SAMPLES_PER_BLOCK];

        for (depth, mode, bitrate) in [
            (BitDepth::Float32, BitrateMode::Auto, Bitrate::SQ),
            (BitDepth::S24, BitrateMode::AutoMin(floor), floor),
            (BitDepth::S24, BitrateMode::Fixed(fixed), fixed),
        ] {
            stream.set_quality(depth, mode).unwrap();
            assert_eq!(stream.target_kbps(), bitrate.kbps());

            let mut actual_kbps = None;
            for _ in 0..64 {
                let Some(packet) = stream.packet(&mut pcm).unwrap() else {
                    continue;
                };
                assert_eq!(&packet.bytes[2..4], &sequence.to_be_bytes());
                assert_eq!(&packet.bytes[4..8], &timestamp.to_be_bytes());
                sequence += 1;
                timestamp += packet.samples;
                actual_kbps =
                    Some(packet.payload_len() as u32 * 8 * SAMPLE_RATE / packet.samples / 1000);
            }
            assert_eq!(actual_kbps, Some(bitrate.kbps()));
        }
    }
}
