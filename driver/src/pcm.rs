use crate::hal_protocol::{CHANNELS, ChunkHeader, FRAME_BYTES, MAX_CHUNK_FRAMES, SAMPLE_RATE};
use std::sync::atomic::{
    AtomicU64,
    Ordering::{Acquire, Relaxed, Release},
    fence,
};

pub const RING_FRAMES: usize = 32_768;

pub struct PcmRing {
    sequence: AtomicU64,
    generation: AtomicU64,
    sample_rate_bits: AtomicU64,
    end_sample: AtomicU64,
    samples: [AtomicU64; RING_FRAMES],
}

pub struct Snapshot {
    sequence: u64,
    generation: u64,
    sample_rate: f64,
    start: u64,
    end: u64,
}

impl PcmRing {
    pub const fn new() -> Self {
        Self {
            sequence: AtomicU64::new(0),
            generation: AtomicU64::new(0),
            sample_rate_bits: AtomicU64::new(SAMPLE_RATE.to_bits()),
            end_sample: AtomicU64::new(0),
            samples: [const { AtomicU64::new(0) }; RING_FRAMES],
        }
    }

    pub fn reset(&self, sample_rate: f64) {
        self.sequence.fetch_add(1, Relaxed);
        fence(Release);
        self.end_sample.store(0, Relaxed);
        self.sample_rate_bits.store(sample_rate.to_bits(), Relaxed);
        self.generation.fetch_add(1, Relaxed);
        self.sequence.fetch_add(1, Release);
    }

    // Core Audio calls WriteMix once per device cycle. StartIO resets the ring before
    // it starts delivering those cycles. Readers can take snapshots concurrently.
    pub fn write(
        &self,
        start: u64,
        frames: &[[f32; 2]],
        start_gain: f32,
        target_gain: f32,
        sample_rate: f64,
    ) -> (bool, f32) {
        self.sequence.fetch_add(1, Relaxed);
        fence(Release);
        let previous_end = self.end_sample.load(Relaxed);
        let end = start + frames.len() as u64;
        let gap_start = previous_end.max(end.saturating_sub(RING_FRAMES as u64));
        for sample in gap_start..start {
            self.slot(sample).store(0, Relaxed);
        }

        // 10 ms full-scale ramp eliminates zipper noise on software volume and mute changes.
        let gain_step = 1.0 / (sample_rate * 0.01) as f32;
        let mut audible = false;
        let mut gain = start_gain;
        for (offset, &[left, right]) in frames.iter().enumerate() {
            gain = step_gain(gain, target_gain, gain_step);
            let left = left * gain;
            let right = right * gain;
            audible |= left != 0.0 || right != 0.0;
            // Both macOS architectures store the left sample in the low word.
            let packed = u64::from(left.to_bits()) | (u64::from(right.to_bits()) << 32);
            self.slot(start + offset as u64).store(packed, Relaxed);
        }
        self.end_sample.store(previous_end.max(end), Relaxed);
        self.sequence.fetch_add(1, Release);
        (audible, gain)
    }

    pub fn snapshot(&self, cursor: i64) -> Option<Snapshot> {
        let sequence = self.sequence.load(Acquire);
        if !sequence.is_multiple_of(2) {
            return None;
        }
        let generation = self.generation.load(Relaxed);
        let sample_rate = f64::from_bits(self.sample_rate_bits.load(Relaxed));
        let end = self.end_sample.load(Relaxed);
        fence(Acquire);
        if self.sequence.load(Relaxed) != sequence {
            return None;
        }
        let start = match u64::try_from(cursor) {
            Ok(sample) if sample <= end => sample.max(end.saturating_sub(MAX_CHUNK_FRAMES)),
            _ => end,
        };
        Some(Snapshot {
            sequence,
            generation,
            sample_rate,
            start,
            end,
        })
    }

    pub fn copy(&self, snapshot: &Snapshot, bytes: &mut [u8]) -> bool {
        for (sample, frame) in
            (snapshot.start..snapshot.end).zip(bytes.as_chunks_mut::<FRAME_BYTES>().0)
        {
            frame.copy_from_slice(&self.slot(sample).load(Relaxed).to_ne_bytes());
        }
        // A writer that ran during the copy may have reused some of the copied slots.
        fence(Acquire);
        self.sequence.load(Relaxed) == snapshot.sequence
    }

    fn slot(&self, sample: u64) -> &AtomicU64 {
        &self.samples[(sample % RING_FRAMES as u64) as usize]
    }
}

fn step_gain(current: f32, target: f32, step: f32) -> f32 {
    if current == target {
        target
    } else if current < target {
        (current + step).min(target)
    } else {
        (current - step).max(target)
    }
}

impl Snapshot {
    pub fn header(&self) -> ChunkHeader {
        ChunkHeader {
            generation: self.generation,
            start_sample: self.start,
            frames: (self.end - self.start) as u32,
            channels: CHANNELS,
            sample_rate: self.sample_rate,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_ramps_gain_smoothly_and_reaches_target() {
        let ring = PcmRing::new();
        let input = [[1.0_f32, -1.0_f32]; 600];
        let (audible, end_gain) = ring.write(0, &input, 0.0, 1.0, SAMPLE_RATE);
        assert!(audible);
        assert_eq!(end_gain, 1.0);

        let Some(snapshot) = ring.snapshot(0) else {
            panic!("expected stable snapshot")
        };
        let header = snapshot.header();
        assert_eq!(header.start_sample, 0);
        assert_eq!(header.frames, 600);
        assert_eq!(header.sample_rate, SAMPLE_RATE);

        let mut bytes = vec![0_u8; 600 * FRAME_BYTES];
        assert!(ring.copy(&snapshot, &mut bytes));
        let frames: Vec<[f32; 2]> = bytes
            .as_chunks::<FRAME_BYTES>()
            .0
            .iter()
            .map(|chunk| {
                [
                    f32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]),
                    f32::from_ne_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]),
                ]
            })
            .collect();
        // Gain starts near 0 and reaches 1.0 by 480 frames (10 ms at 48 kHz).
        assert!(frames[0][0] > 0.0 && frames[0][0] < 0.01);
        assert!(frames[239][0] > 0.45 && frames[239][0] < 0.55);
        assert_eq!(frames[479][0], 1.0);
        assert_eq!(frames[599][1], -1.0);
    }

    #[test]
    fn snapshot_rejects_an_active_writer_and_copy_rejects_stale_metadata() {
        let ring = PcmRing::new();
        ring.sequence.store(1, Relaxed);
        assert!(ring.snapshot(0).is_none());
        ring.sequence.store(2, Release);
        let Some(empty) = ring.snapshot(0) else {
            panic!("expected stable snapshot")
        };
        ring.write(0, &[[0.25, 0.5]], 1.0, 1.0, SAMPLE_RATE);
        assert!(!ring.copy(&empty, &mut []));
        let Some(written) = ring.snapshot(0) else {
            panic!("expected stable snapshot")
        };
        ring.reset(96_000.0);
        assert!(!ring.copy(&written, &mut [0; FRAME_BYTES]));
    }

    #[test]
    fn reset_bumps_generation_and_updates_sample_rate() {
        let ring = PcmRing::new();
        ring.write(0, &[[0.5, 0.5]; 16], 1.0, 1.0, SAMPLE_RATE);
        let Some(snapshot) = ring.snapshot(0) else {
            panic!("expected stable snapshot")
        };
        let first = snapshot.header();
        assert_eq!(first.generation, 0);
        assert_eq!(first.frames, 16);
        assert_eq!(first.sample_rate, 48_000.0);

        ring.reset(96_000.0);
        let Some(snapshot) = ring.snapshot(16) else {
            panic!("expected stable snapshot")
        };
        let after = snapshot.header();
        assert_eq!(after.generation, 1);
        assert_eq!(after.start_sample, 0);
        assert_eq!(after.frames, 0);
        assert_eq!(after.sample_rate, 96_000.0);
    }
}
