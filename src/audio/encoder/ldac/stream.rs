use super::{BitDepth, Bitrate, ChannelMode, Encoder, Packet, abr::Abr};
use crate::audio::pcm::{PcmBlock, SampleRate};
use serde::{Deserialize, Serialize};
use std::{io, time::Instant};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(from = "StoredMode", into = "StoredMode")]
pub(crate) enum BitrateMode {
    Fixed(Bitrate),
    Auto,
    #[default]
    AutoSq,
}

// Keep the existing profile and worker protocol representation.
#[derive(Deserialize, Serialize)]
enum StoredMode {
    Fixed(Bitrate),
    Auto,
    AutoMax(Bitrate),
}

impl From<StoredMode> for BitrateMode {
    fn from(mode: StoredMode) -> Self {
        match mode {
            StoredMode::Fixed(rate) => Self::Fixed(rate),
            StoredMode::AutoMax(Bitrate::MQ) => Self::Fixed(Bitrate::MQ),
            StoredMode::AutoMax(Bitrate::SQ) => Self::AutoSq,
            StoredMode::Auto | StoredMode::AutoMax(_) => Self::Auto,
        }
    }
}

impl From<BitrateMode> for StoredMode {
    fn from(mode: BitrateMode) -> Self {
        match mode {
            BitrateMode::Fixed(rate) => Self::Fixed(rate),
            BitrateMode::Auto => Self::Auto,
            BitrateMode::AutoSq => Self::AutoMax(Bitrate::SQ),
        }
    }
}

impl BitrateMode {
    pub(crate) const ADAPTIVE: [Self; 2] = [Self::AutoSq, Self::Auto];

    pub(crate) fn choices() -> impl Iterator<Item = Self> {
        Self::ADAPTIVE
            .into_iter()
            .chain(Bitrate::TIERS.into_iter().map(Self::Fixed))
    }

    pub(crate) fn is_auto(self) -> bool {
        !matches!(self, Self::Fixed(_))
    }

    pub(crate) fn ceiling(self) -> Bitrate {
        match self {
            Self::Auto => Bitrate::HQ,
            Self::AutoSq => Bitrate::SQ,
            Self::Fixed(bitrate) => bitrate,
        }
    }

    pub(crate) fn label(self, rate: SampleRate) -> String {
        let kbps = self.ceiling().kbps_at(rate);
        if self.is_auto() {
            format!("Auto ≤ {kbps}")
        } else {
            format!("{kbps} kbps")
        }
    }

    fn start(self) -> (Bitrate, Option<Abr>) {
        let target = self.ceiling();
        (target, self.is_auto().then(|| Abr::new(target)))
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
        if let Some(abr) = &mut self.abr {
            abr.discontinuity();
        }
        // Waiting and SUSPEND can describe the same gap. Discard libldac's
        // buffered PCM and encoded frames once, before the next input block.
        self.reset_pending = true;
    }

    pub(crate) fn discard_packet(&mut self, samples: u32) {
        // Encoding advances RTP before the socket accepts the packet.
        self.encoder.sequence = self.encoder.sequence.wrapping_sub(1);
        self.encoder.timestamp = self.encoder.timestamp.wrapping_sub(samples);
        self.discontinuity();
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
    fn cancelled_packet_does_not_advance_rtp_on_resume() {
        let mut stream = StreamEncoder::new(
            895,
            SampleRate::Hz48000,
            ChannelMode::Stereo,
            BitDepth::Float32,
            BitrateMode::Auto,
        )
        .unwrap();
        let mut next = |level| {
            loop {
                if let Some(packet) = stream.packet(&mut [level; SAMPLES_PER_BLOCK]).unwrap() {
                    return (packet.bytes[2..8].to_vec(), packet.samples);
                }
            }
        };
        let (_, first) = next(0.0);
        let (header, samples) = next(0.75);
        assert_eq!(header[2..], first.to_be_bytes());
        stream.discard_packet(samples);
        loop {
            if let Some(packet) = stream.packet(&mut [0.0; SAMPLES_PER_BLOCK]).unwrap() {
                assert_eq!(packet.bytes[2..8], header);
                break;
            }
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
            (BitDepth::S24, BitrateMode::AutoSq, ceiling),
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
