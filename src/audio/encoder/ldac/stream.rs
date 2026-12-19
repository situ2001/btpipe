use super::{BitDepth, Bitrate, ChannelMode, Encoder, Packet, abr::Abr};
use crate::audio::pcm::{PcmBlock, SampleRate};
use serde::{Deserialize, Serialize};
use std::{io, time::Instant};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) enum BitrateMode {
    Fixed(Bitrate),
    #[default]
    Auto,
    AutoMax(Bitrate),
}

impl BitrateMode {
    pub(crate) fn auto_max(ceiling: Bitrate) -> Self {
        if ceiling == Bitrate::HQ {
            Self::Auto
        } else {
            Self::AutoMax(ceiling)
        }
    }

    pub(crate) fn choices() -> impl Iterator<Item = Self> {
        Bitrate::TIERS
            .into_iter()
            .map(Self::auto_max)
            .chain(Bitrate::TIERS.into_iter().map(Self::Fixed))
    }

    pub(crate) fn is_auto(self) -> bool {
        matches!(self, Self::Auto | Self::AutoMax(_))
    }

    pub(crate) fn is_turbo(self) -> bool {
        matches!(self, Self::Auto)
            || matches!(self, Self::AutoMax(ceiling) if ceiling == Bitrate::HQ)
    }

    pub(crate) fn label(self, rate: SampleRate) -> String {
        match self {
            Self::Auto => format!("Auto ≤ {}", Bitrate::HQ.kbps_at(rate)),
            Self::AutoMax(ceiling) => format!("Auto ≤ {}", ceiling.kbps_at(rate)),
            Self::Fixed(bitrate) => format!("{} kbps", bitrate.kbps_at(rate)),
        }
    }

    fn start(self) -> (Bitrate, Option<Abr>) {
        match self {
            Self::Fixed(bitrate) => (bitrate, None),
            Self::Auto => (Bitrate::HQ, Some(Abr::new(Bitrate::HQ))),
            Self::AutoMax(ceiling) => (ceiling, Some(Abr::new(ceiling))),
        }
    }
}

pub(crate) struct StreamEncoder {
    encoder: Encoder,
    abr: Option<Abr>,
    mode: BitrateMode,
    target: Bitrate,
    reset_pending: bool,
}

impl StreamEncoder {
    pub(crate) fn new(
        mtu: u16,
        rate: SampleRate,
        channel_mode: ChannelMode,
        depth: BitDepth,
        mode: BitrateMode,
    ) -> io::Result<Self> {
        let (target, abr) = mode.start();
        let encoder = Encoder::with_format(mtu, target, rate, depth, channel_mode)?;
        Ok(Self {
            encoder,
            abr,
            mode,
            target,
            reset_pending: false,
        })
    }

    pub(crate) fn target_kbps(&self) -> u32 {
        self.target.kbps_at(self.encoder.sample_rate())
    }

    pub(crate) fn set_quality(&mut self, depth: BitDepth, mode: BitrateMode) -> io::Result<()> {
        let changed_mode = mode != self.mode;
        let (target, abr) = if changed_mode {
            mode.start()
        } else {
            (self.target, None)
        };
        if depth != self.encoder.depth {
            self.encoder.reset(depth, target)?;
            self.reset_pending = false;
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

    pub(crate) fn discontinuity(&mut self) {
        // Waiting and SUSPEND can describe the same gap. Discard libldac's
        // buffered PCM and encoded frames once, before the next input block.
        self.reset_pending = true;
    }

    pub(crate) fn packet(&mut self, pcm: &mut PcmBlock) -> io::Result<Option<Packet<'_>>> {
        if self.reset_pending {
            self.encoder.reset(self.encoder.depth, self.target)?;
            self.reset_pending = false;
        }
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
        let Some(target) =
            abr.observe_send(&mut self.encoder, self.target, started, completed, samples)?
        else {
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
    fn auto_starts_at_hq_on_both_sample_rate_families() {
        for (rate, expected) in [
            (SampleRate::Hz44100, 909),
            (SampleRate::Hz48000, 990),
            (SampleRate::Hz88200, 909),
            (SampleRate::Hz96000, 990),
        ] {
            let mut stream = StreamEncoder::new(
                895,
                rate,
                ChannelMode::Stereo,
                BitDepth::Float32,
                BitrateMode::Auto,
            )
            .unwrap();
            assert_eq!(stream.target_kbps(), expected);
            let mut pcm = [0.0; SAMPLES_PER_BLOCK];
            let first_kbps = (0..16).find_map(|_| {
                let packet = stream.packet(&mut pcm).unwrap()?;
                Some(packet.payload_len() as u32 * 8 * rate.hz() / packet.samples / 1000)
            });
            assert_eq!(first_kbps, Some(expected));
        }
    }

    #[test]
    fn switching_auto_ceiling_and_fixed_bitrate_preserves_rtp() {
        let fixed = Bitrate::Q0;
        let ceiling = Bitrate::SQ;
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
            (BitDepth::Float32, BitrateMode::Auto, Bitrate::HQ),
            (BitDepth::S24, BitrateMode::AutoMax(ceiling), ceiling),
            (BitDepth::S24, BitrateMode::Fixed(fixed), fixed),
            (BitDepth::S24, BitrateMode::Auto, Bitrate::HQ),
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
