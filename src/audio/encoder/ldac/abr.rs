use super::{Bitrate, Encoder};
use std::{
    io,
    time::{Duration, Instant},
};

const PAUSE_GAP: Duration = Duration::from_millis(250);
const MAX_LAG: Duration = Duration::from_millis(40);
const LOAD_WINDOW: Duration = Duration::from_millis(100);
const RECOVERY_LOAD: f64 = 0.60;
const RECOVERY_TIME: Duration = Duration::from_secs(2);
const STEP_TIME: Duration = Duration::from_millis(600);

pub(super) struct Abr {
    floor: Bitrate,
    ceiling: Bitrate,
    last_completed: Option<Instant>,
    lag: Duration,
    healthy: Duration,
    window: Window,
}

#[derive(Default)]
struct Window {
    submit: Duration,
    audio: Duration,
}

impl Abr {
    pub(super) fn new(min_bitrate: Option<Bitrate>, max_bitrate: Bitrate) -> Self {
        Self {
            floor: min_bitrate.unwrap_or(Bitrate::MQ),
            ceiling: max_bitrate,
            last_completed: None,
            lag: Duration::ZERO,
            healthy: Duration::ZERO,
            window: Window::default(),
        }
    }

    pub(super) fn observe_send(
        &mut self,
        encoder: &mut Encoder,
        current: Bitrate,
        started: Instant,
        completed: Instant,
        packet_samples: u32,
    ) -> io::Result<Option<Bitrate>> {
        if self
            .last_completed
            .is_some_and(|last| started - last >= PAUSE_GAP)
        {
            self.lag = Duration::ZERO;
            self.healthy = Duration::ZERO;
            self.window = Window::default();
        }
        self.last_completed = Some(completed);

        let rate = encoder.sample_rate();
        let period = Duration::from_secs_f64(f64::from(packet_samples) / f64::from(rate.hz()));
        let submit = completed - started;
        // Fast submits repay a burst, but cannot bank credit against a future stall.
        self.lag = (self.lag + submit).saturating_sub(period);
        self.window.submit += submit;
        self.window.audio += period;
        if self.lag < MAX_LAG && self.window.audio < LOAD_WINDOW {
            return Ok(None);
        }

        let window = std::mem::take(&mut self.window);
        let load = window.submit.div_duration_f64(window.audio);
        let lag = self.lag;
        let target = self.next_bitrate(current, load, window.audio);
        tracing::trace!(
            load,
            submit_ratio = submit.div_duration_f64(period),
            lag_ms = lag.as_secs_f64() * 1000.0,
            healthy_ms = self.healthy.as_millis(),
            current_kbps = current.kbps_at(rate),
            target_kbps = target.unwrap_or(current).kbps_at(rate),
            "LDAC ABR sample"
        );
        if let Some(preset) = target {
            encoder.set_bitrate(preset)?;
        }
        Ok(target)
    }

    fn next_bitrate(&mut self, current: Bitrate, load: f64, audio: Duration) -> Option<Bitrate> {
        if self.lag >= MAX_LAG {
            self.lag = Duration::ZERO;
            self.healthy = Duration::ZERO;
            return Bitrate::presets().find(|preset| {
                preset.kbps() < current.kbps() && preset.kbps() >= self.floor.kbps()
            });
        }

        if current.kbps() >= self.ceiling.kbps() {
            return None;
        }
        if load > RECOVERY_LOAD {
            self.healthy = self.healthy.saturating_sub(audio);
            return None;
        }
        self.healthy += audio;
        if self.healthy < RECOVERY_TIME {
            return None;
        }
        // Keep part of a sustained recovery, but sample each higher rate before climbing again.
        self.healthy -= STEP_TIME;
        Bitrate::presets()
            .rev()
            .find(|preset| preset.kbps() > current.kbps() && preset.kbps() <= self.ceiling.kbps())
    }
}

#[cfg(test)]
#[expect(
    clippy::unwrap_used,
    reason = "the ABR fixtures must produce valid encoder state and packets"
)]
mod tests {
    use super::super::{BitDepth, BitrateMode, ChannelMode, StreamEncoder};
    use super::*;
    use crate::audio::pcm::{SAMPLES_PER_BLOCK, SampleRate};

    const RATE: SampleRate = SampleRate::Hz96000;
    const READY: Duration = Duration::from_micros(400);

    struct Link {
        stream: StreamEncoder,
        clock: Instant,
        sequence: u16,
        timestamp: u32,
        payload_kbps: u32,
    }

    impl Link {
        fn new(mode: BitrateMode) -> Self {
            let stream =
                StreamEncoder::new(895, RATE, ChannelMode::Stereo, BitDepth::Float32, mode)
                    .unwrap();
            Self {
                stream,
                clock: Instant::now(),
                sequence: 0,
                timestamp: 0,
                payload_kbps: 0,
            }
        }

        fn send(&mut self, cost: impl FnOnce(Duration) -> Duration) -> Option<u32> {
            let mut pcm = [0.0; SAMPLES_PER_BLOCK];
            let packet = loop {
                if let Some(packet) = self.stream.packet(&mut pcm).unwrap() {
                    break packet;
                }
            };
            assert_eq!(&packet.bytes[2..4], &self.sequence.to_be_bytes());
            assert_eq!(&packet.bytes[4..8], &self.timestamp.to_be_bytes());
            let samples = packet.samples;
            assert_eq!(samples, u32::from(packet.bytes[12]) * 256);
            self.sequence += 1;
            self.timestamp += samples;
            self.payload_kbps = packet.payload_len() as u32 * 8 * RATE.hz() / samples / 1000;

            let period = Duration::from_secs_f64(f64::from(samples) / f64::from(RATE.hz()));
            let submit = cost(period);
            let started = self.clock;
            self.clock += period.max(submit);
            self.stream
                .observe_send(started, started + submit, samples)
                .unwrap()
        }

        fn play(&mut self, millis: u64, mut cost: impl FnMut(Duration) -> Duration) -> Vec<u32> {
            let end = self.clock + Duration::from_millis(millis);
            let mut changes = Vec::new();
            while self.clock < end {
                if let Some(kbps) = self.send(&mut cost) {
                    changes.push(kbps);
                }
            }
            changes
        }
    }

    fn occasional_jitter() -> impl FnMut(Duration) -> Duration {
        let mut packets = 0u32;
        move |period| {
            packets += 1;
            if packets.is_multiple_of(41) {
                period * 3
            } else if packets.is_multiple_of(17) {
                Duration::from_micros(2700)
            } else {
                READY
            }
        }
    }

    #[test]
    fn healthy_link_and_isolated_bursts_stay_at_hq() {
        let mut link = Link::new(BitrateMode::Auto);
        assert_eq!(link.send(|_| READY), None);
        assert_eq!(link.payload_kbps, 990);
        assert!(link.play(3000, |_| READY).is_empty());
        assert!(link.play(3000, occasional_jitter()).is_empty());
        assert_eq!(link.payload_kbps, 990);
    }

    #[test]
    fn sustained_overload_and_recovery_step_through_presets_without_resetting_rtp() {
        let mut link = Link::new(BitrateMode::Auto);
        let overloaded = |period: Duration| period * 7 / 4;
        assert_eq!(link.play(150, overloaded), [660]);
        assert_eq!(link.play(600, overloaded), [492, 396, 330]);
        assert_eq!(link.payload_kbps, 330);

        let mut recovering = occasional_jitter();
        assert!(link.play(1800, &mut recovering).is_empty());
        assert_eq!(link.play(600, &mut recovering), [396]);
        assert_eq!(link.play(2000, recovering), [492, 660, 990]);
        assert_eq!(link.payload_kbps, 990);
    }

    #[test]
    fn a_long_submit_drops_one_step_and_marginal_capacity_holds_it() {
        let mut link = Link::new(BitrateMode::Auto);
        assert_eq!(link.send(|_| Duration::from_millis(300)), Some(660));
        let mut slow = false;
        let changes = link.play(5000, |period| {
            slow = !slow;
            if slow {
                period * 11 / 10
            } else {
                period * 9 / 10
            }
        });
        assert!(changes.is_empty());
        assert_eq!(link.payload_kbps, 660);
        assert_eq!(link.play(2500, occasional_jitter()), [990]);
    }

    #[test]
    fn auto_min_respects_the_floor_and_recovers_even_below_mq() {
        for floor in [990, 660, 492, 282] {
            let preset = Bitrate::from_kbps(floor).unwrap();
            let mut link = Link::new(BitrateMode::AutoMin(preset));
            let changes = link.play(1000, |_| Duration::from_millis(70));
            assert!(changes.iter().all(|&kbps| kbps >= floor));
            assert_eq!(link.stream.target_kbps(), floor);
            assert_eq!(link.payload_kbps, floor);
            let recovery = link.play(5000, |_| READY);
            assert!(recovery.iter().all(|&kbps| kbps > floor));
            assert_eq!(link.stream.target_kbps(), 990);
            assert_eq!(link.payload_kbps, 990);
        }
    }

    #[test]
    fn a_pause_discards_both_lag_and_recovery_progress() {
        let mut link = Link::new(BitrateMode::Auto);
        let burst = |period| period + Duration::from_millis(25);
        assert_eq!(link.send(burst), None);
        link.clock += Duration::from_secs(5);
        assert_eq!(link.send(burst), None);
        assert_eq!(link.send(burst), Some(660));

        assert!(link.play(1500, |_| READY).is_empty());
        link.clock += Duration::from_secs(5);
        assert!(link.play(1000, |_| READY).is_empty());
        assert_eq!(link.play(1500, |_| READY), [990]);
    }

    #[test]
    fn auto_max_caps_start_and_recovery_while_preserving_mq_floor() {
        let mut sq = Link::new(BitrateMode::AutoMax(Bitrate::SQ));
        assert_eq!(sq.stream.target_kbps(), 660);
        assert_eq!(sq.send(|_| READY), None);
        assert_eq!(sq.payload_kbps, 660);
        assert!(sq.play(3000, |_| READY).is_empty());
        assert_eq!(sq.payload_kbps, 660);

        let overloaded = |period: Duration| period * 7 / 4;
        assert_eq!(sq.play(600, overloaded), [492, 396, 330]);
        assert_eq!(sq.payload_kbps, 330);
        assert_eq!(sq.play(4000, |_| READY), [396, 492, 660]);
        assert!(sq.play(3000, |_| READY).is_empty());
        assert_eq!(sq.payload_kbps, 660);

        let mut mq = Link::new(BitrateMode::AutoMax(Bitrate::MQ));
        assert_eq!(mq.stream.target_kbps(), 330);
        assert!(mq.play(1000, overloaded).is_empty());
        assert!(mq.play(3000, |_| READY).is_empty());
        assert_eq!(mq.payload_kbps, 330);
    }
}
