use super::{Bitrate, Encoder};
use std::{
    ffi::{c_int, c_uint, c_void},
    io,
    ptr::NonNull,
    time::{Duration, Instant},
};

// Android's A2DP encoder calls the same controller at 20 ms intervals.
const INTERVAL: Duration = Duration::from_millis(20);

unsafe extern "C" {
    fn ldac_ABR_get_handle() -> *mut c_void;
    fn ldac_ABR_free_handle(handle: *mut c_void);
    fn ldac_ABR_Init(handle: *mut c_void, interval_ms: c_uint) -> c_int;
    fn ldac_ABR_Proc(
        encoder: *mut c_void,
        handle: *mut c_void,
        tx_queue_depth: c_uint,
        enabled: c_uint,
    ) -> c_int;
}

pub(super) struct Abr {
    handle: NonNull<c_void>,
    target_eqmid: c_int,
    min_bitrate: Option<Bitrate>,
    next_sample: Option<Instant>,
    peak_depth: u8,
}

impl Abr {
    pub const START_BITRATE: Bitrate = Bitrate::SQ;

    pub(super) fn new(min_bitrate: Option<Bitrate>) -> io::Result<(Self, Bitrate)> {
        let initial = match min_bitrate {
            Some(floor) if floor.kbps() > Self::START_BITRATE.kbps() => floor,
            _ => Self::START_BITRATE,
        };
        // SAFETY: The allocator takes no arguments and transfers ownership on success.
        let handle = NonNull::new(unsafe { ldac_ABR_get_handle() })
            .ok_or_else(|| io::Error::other("could not allocate libldac ABR"))?;
        let abr = Self {
            handle,
            target_eqmid: initial.eqmid,
            min_bitrate,
            next_sample: None,
            peak_depth: 0,
        };
        // SAFETY: handle was just allocated, and INTERVAL is a supported tick interval.
        if unsafe { ldac_ABR_Init(handle.as_ptr(), INTERVAL.as_millis() as c_uint) } != 0 {
            return Err(io::Error::other("could not initialize libldac ABR"));
        }
        Ok((abr, initial))
    }

    pub(super) fn observe_send(
        &mut self,
        encoder: &mut Encoder,
        started: Instant,
        completed: Instant,
        packet_samples: u32,
    ) -> io::Result<Option<Bitrate>> {
        // Estimate transmit queue pressure from the time spent submitting the packet.
        let elapsed_samples =
            (completed - started).as_nanos() * u128::from(encoder.sample_rate().hz());
        let packet_period = Duration::from_secs(1).as_nanos() * u128::from(packet_samples);
        let depth = (elapsed_samples + packet_period / 2) / packet_period;
        // Upstream stores each queue sample in an unsigned char.
        self.peak_depth = self.peak_depth.max(depth.min(u128::from(u8::MAX)) as u8);

        let due = *self.next_sample.get_or_insert(started + INTERVAL);
        if completed < due {
            return Ok(None);
        }
        let next = due + INTERVAL;
        // A blocked send can miss ticks; do not feed ABR invented samples.
        self.next_sample = Some(if next <= completed {
            completed + INTERVAL
        } else {
            next
        });
        let depth = std::mem::take(&mut self.peak_depth);
        // SAFETY: Both initialized handles are exclusively borrowed for this call.
        let eqmid = unsafe {
            ldac_ABR_Proc(
                encoder.handle.as_ptr(),
                self.handle.as_ptr(),
                depth.into(),
                1,
            )
        };
        if eqmid < 0 {
            return Err(encoder.error("adjust LDAC bitrate"));
        }
        tracing::trace!(
            estimated_tx_packets = depth,
            previous_eqmid = self.target_eqmid,
            target_eqmid = eqmid,
            "LDAC ABR sample"
        );
        let Some(mut preset) = Bitrate::PRESETS
            .into_iter()
            .find(|preset| preset.eqmid == eqmid)
        else {
            panic!("ABR returned an unknown EQMID: {eqmid}");
        };
        if let Some(floor) = self.min_bitrate
            && preset.kbps() < floor.kbps()
        {
            encoder.set_bitrate(floor)?;
            preset = floor;
        }
        if preset.eqmid == self.target_eqmid {
            return Ok(None);
        }
        self.target_eqmid = preset.eqmid;
        Ok(Some(preset))
    }
}

impl Drop for Abr {
    fn drop(&mut self) {
        // SAFETY: This instance owns the ABR handle and frees it once.
        unsafe { ldac_ABR_free_handle(self.handle.as_ptr()) }
    }
}

#[cfg(test)]
#[expect(
    clippy::unwrap_used,
    reason = "the ABR fixtures must produce valid encoder state and packets"
)]
mod tests {
    use super::super::{FRAMES_PER_BLOCK, MEDIA_HEADER_BYTES, SAMPLE_RATE, SAMPLES_PER_BLOCK};
    use super::*;

    #[test]
    fn aosp_abr_changes_payload_rate_without_resetting_rtp() {
        let mut encoder = Encoder::new(895, Abr::START_BITRATE).unwrap();
        let (mut abr, _) = Abr::new(None).unwrap();
        let mut pcm = [0.0; SAMPLES_PER_BLOCK];
        let mut clock = Instant::now();
        let (mut sequence, mut timestamp) = (0u16, 0u32);
        let mut encode_phase = |blocks, send_time: Duration| {
            let mut changes = Vec::new();
            let mut last_packet_kbps = 0;
            for _ in 0..blocks {
                let Some(packet) = encoder.packet(&mut pcm).unwrap() else {
                    continue;
                };
                assert_eq!(&packet.bytes[2..4], &sequence.to_be_bytes());
                assert_eq!(&packet.bytes[4..8], &timestamp.to_be_bytes());
                assert_eq!(
                    packet.samples,
                    u32::from(packet.bytes[12]) * FRAMES_PER_BLOCK as u32
                );
                sequence = sequence.wrapping_add(1);
                let samples = packet.samples;
                timestamp += samples;
                let payload_bytes = (packet.bytes.len() - MEDIA_HEADER_BYTES) as u32;
                last_packet_kbps = payload_bytes * 8 * SAMPLE_RATE / samples / 1000;
                if let Some(bitrate) = abr
                    .observe_send(&mut encoder, clock, clock + send_time, samples)
                    .unwrap()
                {
                    changes.push(bitrate.kbps());
                }
                let packet_period = Duration::from_nanos(
                    u64::from(samples) * 1_000_000_000 / u64::from(SAMPLE_RATE),
                );
                clock += packet_period.max(send_time);
            }
            (changes, last_packet_kbps)
        };

        let ready = Duration::from_micros(400);
        assert_eq!(encode_phase(375, ready), (vec![], 660));
        assert_eq!(
            encode_phase(240, Duration::from_millis(70)),
            (vec![396, 330], 330)
        );
        assert_eq!(encode_phase(22_500, ready), (vec![396, 492, 660, 990], 990));
    }

    #[test]
    fn sustained_sub_double_period_congestion_steps_down_bitrate() {
        let mut encoder = Encoder::new(895, Abr::START_BITRATE).unwrap();
        let (mut abr, _) = Abr::new(None).unwrap();
        let mut pcm = [0.0; SAMPLES_PER_BLOCK];
        let mut clock = Instant::now();
        let mut stepped_down = false;
        for _ in 0..400 {
            let Some(packet) = encoder.packet(&mut pcm).unwrap() else {
                continue;
            };
            let samples = packet.samples;
            let period_ns = u64::from(samples) * 1_000_000_000 / u64::from(SAMPLE_RATE);
            // 1.75x packet period falls behind real time and rounds to depth 2.
            let send_time = Duration::from_nanos(period_ns * 7 / 4);
            if let Some(bitrate) = abr
                .observe_send(&mut encoder, clock, clock + send_time, samples)
                .unwrap()
                && bitrate.kbps() < Abr::START_BITRATE.kbps()
            {
                stepped_down = true;
                break;
            }
            clock += send_time;
        }
        assert!(stepped_down);
    }

    #[test]
    fn abr_floor_prevents_dropping_below_configured_minimum_and_still_ramps_up() {
        let floor = Bitrate::SQ;
        let mut encoder = Encoder::new(895, floor).unwrap();
        let (mut abr, _) = Abr::new(Some(floor)).unwrap();
        let mut pcm = [0.0; SAMPLES_PER_BLOCK];
        let mut clock = Instant::now();

        // Heavy congestion should never push bitrate below the 660 kbps floor.
        for _ in 0..240 {
            let Some(packet) = encoder.packet(&mut pcm).unwrap() else {
                continue;
            };
            let samples = packet.samples;
            let payload_bytes = (packet.bytes.len() - MEDIA_HEADER_BYTES) as u32;
            let send_time = Duration::from_millis(70);
            if let Some(bitrate) = abr
                .observe_send(&mut encoder, clock, clock + send_time, samples)
                .unwrap()
            {
                assert!(bitrate.kbps() >= floor.kbps());
            }
            let kbps = payload_bytes * 8 * SAMPLE_RATE / samples / 1000;
            assert!(kbps >= floor.kbps());
            clock += send_time;
        }

        // Once healthy, ABR should still climb to 990 kbps.
        let mut reached_hq = false;
        let ready = Duration::from_micros(400);
        for _ in 0..22_500 {
            let Some(packet) = encoder.packet(&mut pcm).unwrap() else {
                continue;
            };
            let samples = packet.samples;
            if let Some(bitrate) = abr
                .observe_send(&mut encoder, clock, clock + ready, samples)
                .unwrap()
                && bitrate.kbps() == 990
            {
                reached_hq = true;
                break;
            }
            let period =
                Duration::from_nanos(u64::from(samples) * 1_000_000_000 / u64::from(SAMPLE_RATE));
            clock += period;
        }
        assert!(reached_hq);
    }
}
