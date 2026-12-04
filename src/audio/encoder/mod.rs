pub mod abr;

use serde::{Deserialize, Serialize};
use std::{
    ffi::{c_int, c_void},
    io,
    ptr::NonNull,
};

pub const SAMPLE_RATE: u32 = 48_000;
pub const FRAMES_PER_BLOCK: usize = 128;
pub const SAMPLES_PER_BLOCK: usize = FRAMES_PER_BLOCK * 2;
/// Interleaved F32 stereo samples at the encoder's sample rate.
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

    pub const fn frame_samples(self) -> u32 {
        match self {
            Self::Hz44100 | Self::Hz48000 => FRAMES_PER_BLOCK as u32,
            Self::Hz88200 | Self::Hz96000 => 2 * FRAMES_PER_BLOCK as u32,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize, clap::ValueEnum)]
pub enum BitDepth {
    #[value(name = "16")]
    S16 = 0x02,
    #[value(name = "24")]
    S24 = 0x03,
    #[default]
    #[value(name = "float32")]
    Float32 = 0x05,
}

impl BitDepth {
    pub const OPTIONS: [Self; 3] = [Self::S16, Self::S24, Self::Float32];

    pub fn label(self) -> &'static str {
        match self {
            Self::S16 => "16-bit",
            Self::S24 => "24-bit",
            Self::Float32 => "Float32",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize, clap::ValueEnum)]
pub enum ChannelMode {
    #[default]
    #[value(name = "stereo")]
    Stereo = 0x01,
    #[value(name = "dual")]
    DualChannel = 0x02,
}

impl ChannelMode {
    pub const OPTIONS: [Self; 2] = [Self::Stereo, Self::DualChannel];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Stereo => "Stereo",
            Self::DualChannel => "Dual",
        }
    }
}

const MAX_ENCODED_BYTES: usize = 1024; // LDACBT_MAX_NBYTES
const MEDIA_HEADER_BYTES: usize = 13; // RTP plus one LDAC frame-count octet.

unsafe extern "C" {
    fn ldacBT_get_handle() -> *mut c_void;
    fn ldacBT_free_handle(handle: *mut c_void);
    fn ldacBT_set_eqmid(handle: *mut c_void, quality: c_int) -> c_int;
    fn ldacBT_init_handle_encode(
        handle: *mut c_void,
        mtu: c_int,
        quality: c_int,
        mode: c_int,
        format: c_int,
        rate: c_int,
    ) -> c_int;
    fn ldacBT_encode(
        handle: *mut c_void,
        pcm: *mut c_void,
        consumed: *mut c_int,
        output: *mut u8,
        length: *mut c_int,
        frames: *mut c_int,
    ) -> c_int;
    fn ldacBT_get_error_code(handle: *mut c_void) -> c_int;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "u32", into = "u32")]
pub struct Bitrate {
    kbps: u32,
    eqmid: c_int,
}

impl Bitrate {
    pub const SQ: Self = Self::preset(660, 1);
    pub const Q0: Self = Self::preset(492, 3);
    pub const DEFAULT: Self = Self::SQ;

    // EQMIDs in ldacBT.h and ldacBT_ex.h, ordered by the vendored preset table.
    // These bitrates are for 48 kHz stereo.
    const PRESETS: [Self; 13] = [
        Self::preset(990, 0), // HQ
        Self::SQ,
        Self::Q0,              // Q0
        Self::preset(396, 4),  // Q1
        Self::preset(330, 2),  // MQ
        Self::preset(282, 5),  // Q2
        Self::preset(246, 6),  // Q3
        Self::preset(216, 7),  // Q4
        Self::preset(198, 8),  // Q5
        Self::preset(180, 9),  // Q6
        Self::preset(162, 10), // Q7
        Self::preset(150, 11), // Q8
        Self::preset(138, 12), // Q9 (EQMID_END)
    ];

    const fn preset(kbps: u32, eqmid: c_int) -> Self {
        Self { kbps, eqmid }
    }

    pub fn from_kbps(kbps: u32) -> Option<Self> {
        Self::PRESETS.into_iter().find(|preset| preset.kbps == kbps)
    }

    #[cfg(test)]
    pub fn supported_kbps() -> impl Iterator<Item = u32> {
        Self::PRESETS.into_iter().map(Self::kbps)
    }

    pub fn kbps(self) -> u32 {
        self.kbps
    }

    pub fn kbps_at(self, rate: SampleRate) -> u32 {
        let numerator = self.kbps * rate.hz();
        let denominator = SAMPLE_RATE * (rate.frame_samples() / FRAMES_PER_BLOCK as u32);
        numerator / denominator
    }

    pub fn presets() -> impl DoubleEndedIterator<Item = Self> {
        Self::PRESETS.into_iter()
    }
}

impl TryFrom<u32> for Bitrate {
    type Error = &'static str;

    fn try_from(kbps: u32) -> Result<Self, Self::Error> {
        Self::from_kbps(kbps).ok_or("invalid LDAC bitrate preset")
    }
}

impl From<Bitrate> for u32 {
    fn from(bitrate: Bitrate) -> Self {
        bitrate.kbps()
    }
}

pub struct Encoder {
    handle: NonNull<c_void>,
    buffer: [u8; MEDIA_HEADER_BYTES + MAX_ENCODED_BYTES],
    mtu: usize,
    sequence: u16,
    timestamp: u32,
    sample_rate: SampleRate,
    depth: BitDepth,
    channel_mode: ChannelMode,
    dither_state: u64,
}

impl Encoder {
    #[cfg(test)]
    pub fn new(mtu: u16, bitrate: Bitrate) -> io::Result<Self> {
        Self::with_format(
            mtu,
            bitrate,
            SampleRate::default(),
            BitDepth::default(),
            ChannelMode::default(),
        )
    }

    pub fn with_format(
        mtu: u16,
        bitrate: Bitrate,
        sample_rate: SampleRate,
        depth: BitDepth,
        channel_mode: ChannelMode,
    ) -> io::Result<Self> {
        // SAFETY: The allocator takes no arguments and transfers ownership on success.
        let handle = NonNull::new(unsafe { ldacBT_get_handle() })
            .ok_or_else(|| io::Error::other("could not allocate libldac encoder"))?;
        let encoder = Self {
            handle,
            buffer: [0; MEDIA_HEADER_BYTES + MAX_ENCODED_BYTES],
            mtu: usize::from(mtu),
            sequence: 0,
            timestamp: 0,
            sample_rate,
            depth,
            channel_mode,
            dither_state: 0x9e37_79b9_7f4a_7c15,
        };
        // SAFETY: handle was just allocated, and the settings use libldac's supported types.
        let status = unsafe {
            ldacBT_init_handle_encode(
                handle.as_ptr(),
                mtu.into(),
                bitrate.eqmid,
                channel_mode as c_int,
                depth as c_int,
                sample_rate.hz() as c_int,
            )
        };
        if status != 0 {
            return Err(encoder.error(&format!("initialize LDAC at MTU {mtu}")));
        }
        Ok(encoder)
    }

    pub fn sample_rate(&self) -> SampleRate {
        self.sample_rate
    }

    pub fn set_bitrate(&mut self, bitrate: Bitrate) -> io::Result<()> {
        // SAFETY: This is the exclusively owned encoder handle.
        if unsafe { ldacBT_set_eqmid(self.handle.as_ptr(), bitrate.eqmid) } != 0 {
            return Err(self.error("set LDAC bitrate"));
        }
        Ok(())
    }

    pub fn set_depth(&mut self, depth: BitDepth, bitrate: Bitrate) -> io::Result<()> {
        let mut encoder = Self::with_format(
            self.mtu as u16,
            bitrate,
            self.sample_rate,
            depth,
            self.channel_mode,
        )?;
        encoder.sequence = self.sequence;
        encoder.timestamp = self.timestamp;
        encoder.dither_state = self.dither_state;
        *self = encoder;
        Ok(())
    }

    pub fn packet(&mut self, pcm: &mut PcmBlock) -> io::Result<Option<Packet<'_>>> {
        let (mut consumed, mut length, mut frames) = (0, 0, 0);
        let mut signed16 = [0_i16; SAMPLES_PER_BLOCK];
        let mut signed24 = [[0_u8; 3]; SAMPLES_PER_BLOCK];
        let (input, input_bytes) = match self.depth {
            BitDepth::S16 => {
                for (out, &sample) in signed16.iter_mut().zip(pcm.iter()) {
                    let scaled = sanitize_sample(sample) * 32768.0 + self.next_tpdf_lsb();
                    *out = scaled.round().clamp(-32768.0, 32767.0) as i16;
                }
                (signed16.as_mut_ptr().cast(), size_of_val(&signed16))
            }
            BitDepth::S24 => {
                for (out, &sample) in signed24.iter_mut().zip(pcm.iter()) {
                    let value = (sanitize_sample(sample) * 8388608.0)
                        .round()
                        .clamp(-8388608.0, 8388607.0) as i32;
                    out.copy_from_slice(&value.to_le_bytes()[..3]);
                }
                (signed24.as_mut_ptr().cast(), size_of_val(&signed24))
            }
            BitDepth::Float32 => {
                for sample in pcm.iter_mut() {
                    *sample = sanitize_sample(*sample);
                }
                (pcm.as_mut_ptr().cast(), size_of_val(pcm))
            }
        };
        // SAFETY: pcm points to a complete PCM block.
        // The output slice holds LDACBT_MAX_NBYTES, and all counters are writable.
        let status = unsafe {
            ldacBT_encode(
                self.handle.as_ptr(),
                input,
                &mut consumed,
                self.buffer[MEDIA_HEADER_BYTES..].as_mut_ptr(),
                &mut length,
                &mut frames,
            )
        };
        if status != 0 || consumed != input_bytes as c_int {
            return Err(self.error("encode PCM"));
        }
        if length == 0 {
            return Ok(None);
        }
        let length = usize::try_from(length)
            .map_err(|_| io::Error::other("libldac returned a negative packet length"))?;
        let packet_len = MEDIA_HEADER_BYTES + length;
        if !(1..=15).contains(&frames) || packet_len > self.mtu || packet_len > self.buffer.len() {
            return Err(io::Error::other("libldac returned an invalid media packet"));
        }
        let samples = frames as u32 * self.sample_rate.frame_samples();
        self.buffer[..2].copy_from_slice(&[0x80, 96]);
        self.buffer[2..4].copy_from_slice(&self.sequence.to_be_bytes());
        self.buffer[4..8].copy_from_slice(&self.timestamp.to_be_bytes());
        self.buffer[8..12].copy_from_slice(&1u32.to_be_bytes());
        self.buffer[12] = frames as u8;
        self.sequence = self.sequence.wrapping_add(1);
        self.timestamp = self.timestamp.wrapping_add(samples);
        Ok(Some(Packet {
            bytes: &self.buffer[..packet_len],
            samples,
        }))
    }

    fn next_tpdf_lsb(&mut self) -> f32 {
        self.next_unit_uniform() - self.next_unit_uniform()
    }

    fn next_unit_uniform(&mut self) -> f32 {
        self.dither_state ^= self.dither_state >> 12;
        self.dither_state ^= self.dither_state << 25;
        self.dither_state ^= self.dither_state >> 27;
        let bits = (self.dither_state.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 40) as u32;
        bits as f32 * (1.0 / 16_777_216.0)
    }

    fn error(&self, operation: &str) -> io::Error {
        // SAFETY: The owned encoder handle remains live even after a failed encode or init.
        let code = unsafe { ldacBT_get_error_code(self.handle.as_ptr()) };
        io::Error::other(format!("{operation}: libldac error {code:#x}"))
    }
}

fn sanitize_sample(sample: f32) -> f32 {
    if sample.is_finite() {
        sample.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: This instance owns the encoder handle and frees it once.
        unsafe { ldacBT_free_handle(self.handle.as_ptr()) }
    }
}

pub struct Packet<'a> {
    pub bytes: &'a [u8],
    pub samples: u32,
}

impl Packet<'_> {
    pub fn payload_len(&self) -> usize {
        self.bytes.len() - MEDIA_HEADER_BYTES
    }
}

#[cfg(test)]
#[expect(
    clippy::unwrap_used,
    reason = "the encoder fixtures must initialize and encode successfully"
)]
mod tests {
    use super::*;

    #[test]
    fn encodes_real_ldac_frames_into_rtp_packets() {
        // 679 bytes is the minimum transport MTU accepted by libldac.
        let mut encoder = Encoder::new(679, Bitrate::DEFAULT).unwrap();
        let mut pcm = [0.0; SAMPLES_PER_BLOCK];
        let mut packets = 0u16;
        let mut timestamp = 0u32;
        for _ in 0..24 {
            let Some(packet) = encoder.packet(&mut pcm).unwrap() else {
                continue;
            };
            assert_eq!(&packet.bytes[..2], &[0x80, 96]);
            assert_eq!(&packet.bytes[2..4], &packets.to_be_bytes());
            assert_eq!(&packet.bytes[4..8], &timestamp.to_be_bytes());
            assert_eq!(packet.samples, u32::from(packet.bytes[12]) * 128);
            assert_eq!(packet.bytes[13], 0xaa); // LDAC transport sync word.
            assert_eq!(packet.payload_len() + 13, packet.bytes.len());
            assert!(packet.bytes.len() <= 679);
            packets += 1;
            timestamp += packet.samples;
        }
        assert!(packets > 1);
    }

    #[test]
    fn every_preset_encodes_at_its_selected_bitrate() {
        let expected = [
            990, 660, 492, 396, 330, 282, 246, 216, 198, 180, 162, 150, 138,
        ];
        assert!(Bitrate::supported_kbps().eq(expected));

        let mut pcm = [0.0; SAMPLES_PER_BLOCK];
        for (index, frame) in pcm.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let phase = index as f32 * std::f32::consts::TAU / FRAMES_PER_BLOCK as f32;
            frame[0] = phase.sin() * 0.25;
            frame[1] = (2.0 * phase).sin() * 0.125;
        }
        for kbps in expected {
            let mut encoder = Encoder::new(895, Bitrate::from_kbps(kbps).unwrap())
                .unwrap_or_else(|error| panic!("{kbps} kbps: {error}"));
            let (mut payload_bytes, mut samples) = (0, 0);
            for _ in 0..64 {
                if let Some(packet) = encoder
                    .packet(&mut pcm)
                    .unwrap_or_else(|error| panic!("{kbps} kbps: {error}"))
                {
                    payload_bytes += packet.payload_len() as u64;
                    samples += u64::from(packet.samples);
                }
            }
            assert!(samples > 0, "no output at {kbps} kbps");
            assert_eq!(
                payload_bytes * 8 * u64::from(SAMPLE_RATE),
                u64::from(kbps) * 1000 * samples,
                "unexpected output bitrate for {kbps} kbps"
            );
        }
    }

    #[test]
    fn formats_report_the_sample_count_and_payload_rate_of_the_selected_clock() {
        for rate in SampleRate::OPTIONS {
            for depth in BitDepth::OPTIONS {
                let mut encoder = Encoder::with_format(
                    895,
                    Bitrate::DEFAULT,
                    rate,
                    depth,
                    ChannelMode::Stereo,
                )
                .unwrap();
                let mut pcm = [0.25; SAMPLES_PER_BLOCK];
                let packet = (0..32)
                    .find_map(|_| {
                        let packet = encoder.packet(&mut pcm).unwrap()?;
                        Some((packet.payload_len(), packet.samples, packet.bytes[12]))
                    })
                    .unwrap();
                let frames_per_ldac_frame = match rate.hz() {
                    44_100 | 48_000 => 128,
                    88_200 | 96_000 => 256,
                    _ => unreachable!(),
                };
                assert_eq!(packet.1, u32::from(packet.2) * frames_per_ldac_frame);
                assert_eq!(
                    (packet.0 as u64 * 8 * u64::from(rate.hz()) / (u64::from(packet.1) * 1000))
                        as u32,
                    if matches!(rate, SampleRate::Hz44100 | SampleRate::Hz88200) {
                        606
                    } else {
                        660
                    },
                );
            }
        }
    }

    #[test]
    fn changing_bitrate_and_depth_keeps_rtp_continuous() {
        let mut encoder = Encoder::new(895, Bitrate::DEFAULT).unwrap();
        let mut pcm = [0.2; SAMPLES_PER_BLOCK];
        let (mut sequence, mut timestamp) = (0u16, 0u32);
        for bitrate in Bitrate::presets().chain(Bitrate::presets().rev()) {
            encoder.set_bitrate(bitrate).unwrap();
            let mut last_kbps = None;
            for _ in 0..64 {
                let Some(packet) = encoder.packet(&mut pcm).unwrap() else {
                    continue;
                };
                assert_eq!(&packet.bytes[2..4], &sequence.to_be_bytes());
                assert_eq!(&packet.bytes[4..8], &timestamp.to_be_bytes());
                sequence += 1;
                timestamp += packet.samples;
                last_kbps =
                    Some(packet.payload_len() as u32 * 8 * SAMPLE_RATE / packet.samples / 1000);
            }
            assert_eq!(last_kbps, Some(bitrate.kbps()));
        }
        encoder.set_depth(BitDepth::S24, Bitrate::DEFAULT).unwrap();
        let (next_sequence, next_timestamp) = (0..24)
            .find_map(|_| {
                let packet = encoder.packet(&mut pcm).unwrap()?;
                Some((
                    [packet.bytes[2], packet.bytes[3]],
                    [
                        packet.bytes[4],
                        packet.bytes[5],
                        packet.bytes[6],
                        packet.bytes[7],
                    ],
                ))
            })
            .unwrap();
        assert_eq!(next_sequence, sequence.to_be_bytes());
        assert_eq!(next_timestamp, timestamp.to_be_bytes());
    }

    #[test]
    fn sanitizes_out_of_range_and_non_finite_pcm_across_all_bit_depths() {
        assert_eq!(sanitize_sample(f32::NAN), 0.0);
        assert_eq!(sanitize_sample(f32::INFINITY), 0.0);
        assert_eq!(sanitize_sample(f32::NEG_INFINITY), 0.0);
        assert_eq!(sanitize_sample(2.5), 1.0);
        assert_eq!(sanitize_sample(-2.5), -1.0);

        for depth in BitDepth::OPTIONS {
            let mut encoder = Encoder::with_format(
                895,
                Bitrate::DEFAULT,
                SampleRate::Hz48000,
                depth,
                ChannelMode::DualChannel,
            )
            .unwrap();
            let mut pcm = [0.0; SAMPLES_PER_BLOCK];
            for (index, sample) in pcm.iter_mut().enumerate() {
                *sample = match index % 4 {
                    0 => f32::NAN,
                    1 => f32::INFINITY,
                    2 => 2.5,
                    _ => -2.5,
                };
            }
            let produced = (0..16)
                .filter_map(|_| encoder.packet(&mut pcm).unwrap().map(|packet| packet.samples))
                .count();
            assert!(produced > 0);
            if depth == BitDepth::Float32 {
                assert!(pcm.iter().all(|sample| sample.is_finite() && sample.abs() <= 1.0));
            }
        }
    }
}
