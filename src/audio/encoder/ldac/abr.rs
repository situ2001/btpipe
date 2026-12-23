use super::{Bitrate, Encoder};
use std::{
    io,
    time::{Duration, Instant},
};

const PAUSE_GAP: Duration = Duration::from_millis(250);
const MAX_LAG: Duration = Duration::from_millis(40);
const SEVERE_LAG: Duration = Duration::from_millis(120);
const REPEATED_DROP: Duration = Duration::from_millis(500);
const LOAD_WINDOW: Duration = Duration::from_millis(100);
const RECOVERY_LOAD: f64 = 0.60;
const RECOVERY_TIME: Duration = Duration::from_secs(2);
const STEP_TIME: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(16);

/// Adapts LDAC bitrate between MQ and the selected ceiling using local send
/// backpressure. The audio duration of each packet (`period`) sets the time
/// budget for submitting it. Both lag and load use this budget.
///
/// # Drop on accumulated lag
///
/// Each successful send adds its elapsed time to a leaky bucket and drains
/// one packet's worth of audio time.
///
/// ```text
///          submit                         period = 5 ms per packet
///             |                           packet       1   2   3   4   5
///             v                           submit (ms) 20   1   1   1   1
///       |           |                     lag    (ms) 15  11   7   3   0
///       | - - - - - | --> drop at MAX_LAG
///       |~~~~~~~~~~~|
///       |    lag    |     lag = max(0, lag + submit - period)
///       +-----+-----+
///             v
///          period
/// ```
///
/// Fast sends drain earlier stalls but cannot bank time against future ones.
/// Check [`MAX_LAG`] after every packet, even mid-window. Drop one preset,
/// or two for [`SEVERE_LAG`] or another drop within [`REPEATED_DROP`].
///
/// # Raise only with sustained headroom
///
/// Over [`LOAD_WINDOW`] of audio, `load = sum(submit) / sum(period)`. This
/// measures how much of the playback budget submission consumed. A single
/// stall can trigger a drop even when average load is below 100%.
/// Lag carries across windows until a drop or gap resets it.
///
/// Windows at or below [`RECOVERY_LOAD`] add their audio duration to
/// `healthy`. Busier windows subtract it.
/// [`Recovery`] uses this balance to probe one higher preset at a time.
pub(super) struct Abr {
    ceiling: Bitrate,
    last_completed: Option<Instant>,
    lag: Duration,
    healthy: Duration,
    window: Window,
    recovery: Recovery,
    // Each entry is the healthy audio required to retry that preset.
    backoff: [Duration; Bitrate::PRESETS.len()],
}

/// An upgrade starts a probe. Only [`STEP_TIME`] of healthy audio validates
/// the new preset, so a slow overload can still fail a long-running probe.
///
/// ```text
/// Waiting / Dropped / Stable
///           | enough healthy audio to step up
///           v
///        Probing
///           +-- lag >= MAX_LAG -------> Dropped  (double retry delay)
///           +-- healthy >= STEP_TIME -> Stable   (clear retry delay)
/// ```
///
/// The first step after a gap or drop needs [`RECOVERY_TIME`]. Later steps
/// reuse the healthy time that validated the probe. Each step also respects
/// the target preset's retry delay, capped at [`MAX_BACKOFF`]. A failed
/// 990 kbps probe therefore leaves recovery from 768 to 882 kbps unaffected.
enum Recovery {
    Waiting,
    Dropped(Instant),
    Probing,
    Stable,
}

#[derive(Default)]
struct Window {
    submit: Duration,
    audio: Duration,
}

impl Abr {
    pub(super) fn new(max_bitrate: Bitrate) -> Self {
        Self {
            ceiling: max_bitrate,
            last_completed: None,
            lag: Duration::ZERO,
            healthy: Duration::ZERO,
            window: Window::default(),
            recovery: Recovery::Waiting,
            backoff: [Duration::ZERO; Bitrate::PRESETS.len()],
        }
    }

    pub(super) fn discontinuity(&mut self) {
        // A gap invalidates timing samples, but does not prove a failed tier is usable.
        self.last_completed = None;
        self.lag = Duration::ZERO;
        self.healthy = Duration::ZERO;
        self.window = Window::default();
        self.recovery = Recovery::Waiting;
    }

    /// Account for a successfully submitted packet and return any new target.
    ///
    /// ```text
    /// encode PCM --> wait for writable socket --> write --> ... --> playback
    ///                |<------------ submit ----------->|
    ///             started                          completed
    /// ```
    ///
    /// The timestamps include local waiting and scheduling delays. The socket
    /// accepts the packet before the headset plays it, so lag cannot tell us
    /// how much audio remains buffered at the headset.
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
            self.discontinuity();
        }
        self.last_completed = Some(completed);

        let rate = encoder.sample_rate();
        let period = Duration::from_secs_f64(f64::from(packet_samples) / f64::from(rate.hz()));
        let submit = completed - started;
        self.lag = (self.lag + submit).saturating_sub(period);
        self.window.submit += submit;
        self.window.audio += period;
        if self.lag < MAX_LAG && self.window.audio < LOAD_WINDOW {
            return Ok(None);
        }

        let window = std::mem::take(&mut self.window);
        let load = window.submit.div_duration_f64(window.audio);
        let lag = self.lag;
        let target = self.next_bitrate(current, load, window.audio, completed);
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

    fn next_bitrate(
        &mut self,
        current: Bitrate,
        load: f64,
        audio: Duration,
        completed: Instant,
    ) -> Option<Bitrate> {
        let Some(index) = Bitrate::presets().position(|preset| preset == current) else {
            unreachable!("ABR always selects a configured LDAC preset");
        };
        if self.lag >= MAX_LAG {
            return self.lower_bitrate(index, completed);
        }

        if load > RECOVERY_LOAD {
            self.healthy = self.healthy.saturating_sub(audio);
            return None;
        }
        self.healthy += audio;

        // Healthy playback also validates a tier after a gap interrupted its probe.
        if self.healthy >= STEP_TIME {
            self.backoff[index] = Duration::ZERO;
            if matches!(self.recovery, Recovery::Probing) {
                self.recovery = Recovery::Stable;
            }
        }
        if current == self.ceiling {
            return None;
        }
        let wait = match self.recovery {
            Recovery::Probing | Recovery::Stable => STEP_TIME,
            Recovery::Waiting | Recovery::Dropped(_) => RECOVERY_TIME,
        };
        let higher = index - 1;
        if self.healthy < wait.max(self.backoff[higher]) {
            return None;
        }
        self.healthy = Duration::ZERO;
        self.recovery = Recovery::Probing;
        Some(Bitrate::PRESETS[higher])
    }

    fn lower_bitrate(&mut self, index: usize, completed: Instant) -> Option<Bitrate> {
        let repeated =
            matches!(self.recovery, Recovery::Dropped(last) if completed - last <= REPEATED_DROP);
        let steps = if self.lag >= SEVERE_LAG || repeated {
            2
        } else {
            1
        };
        if matches!(self.recovery, Recovery::Probing) {
            self.backoff[index] = (self.backoff[index].max(RECOVERY_TIME) * 2).min(MAX_BACKOFF);
        }
        self.recovery = Recovery::Dropped(completed);
        self.lag = Duration::ZERO;
        self.healthy = Duration::ZERO;
        let lower = (index + steps).min(Bitrate::PRESETS.len() - 1);
        (lower != index).then_some(Bitrate::PRESETS[lower])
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

    const READY: Duration = Duration::from_micros(400);

    struct Link {
        rate: SampleRate,
        stream: StreamEncoder,
        clock: Instant,
        sequence: u16,
        timestamp: u32,
        payload_kbps: u32,
    }

    impl Link {
        fn new(mode: BitrateMode) -> Self {
            Self::with_format(mode, SampleRate::Hz96000, ChannelMode::Stereo)
        }

        fn with_format(mode: BitrateMode, rate: SampleRate, channels: ChannelMode) -> Self {
            let stream = StreamEncoder::new(679, rate, channels, BitDepth::Float32, mode).unwrap();
            Self {
                rate,
                stream,
                clock: Instant::now(),
                sequence: 0,
                timestamp: 0,
                payload_kbps: 0,
            }
        }

        fn send(&mut self, cost: impl FnOnce(Duration) -> Duration) -> Option<u32> {
            let target = self.stream.target_kbps();
            let mut pcm = [0.0; SAMPLES_PER_BLOCK];
            let packet = loop {
                if let Some(packet) = self.stream.packet(&mut pcm).unwrap() {
                    break packet;
                }
            };
            assert_eq!(&packet.bytes[2..4], &self.sequence.to_be_bytes());
            assert_eq!(&packet.bytes[4..8], &self.timestamp.to_be_bytes());
            assert!(packet.bytes.len() <= 679);
            let samples = packet.samples;
            assert_eq!(
                samples,
                u32::from(packet.bytes[12]) * super::super::frame_samples(self.rate)
            );
            self.sequence += 1;
            self.timestamp += samples;
            self.payload_kbps = packet.payload_len() as u32 * 8 * self.rate.hz() / samples / 1000;

            assert_eq!(self.payload_kbps, target);
            let period = Duration::from_secs_f64(f64::from(samples) / f64::from(self.rate.hz()));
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
    fn sustained_overload_skips_steps_and_recovery_visits_every_preset_without_resetting_rtp() {
        for rate in SampleRate::OPTIONS {
            let descending = match rate {
                SampleRate::Hz44100 | SampleRate::Hz88200 => {
                    [909, 810, 705, 606, 529, 452, 363, 303]
                }
                SampleRate::Hz48000 | SampleRate::Hz96000 => {
                    [990, 882, 768, 660, 576, 492, 396, 330]
                }
            };
            let mut ascending = descending;
            ascending.reverse();
            for channels in ChannelMode::OPTIONS {
                let mut link = Link::with_format(BitrateMode::Auto, rate, channels);
                let overloaded = |period: Duration| period * 7 / 4;
                assert_eq!(link.play(150, overloaded), [descending[1]]);
                assert_eq!(
                    link.play(1000, overloaded),
                    [descending[3], descending[5], descending[7]]
                );
                assert_eq!(link.payload_kbps, ascending[0]);

                let mut recovering = occasional_jitter();
                assert!(link.play(1800, &mut recovering).is_empty());
                assert_eq!(link.play(600, &mut recovering), [ascending[1]]);
                assert!(link.play(500, &mut recovering).is_empty());
                assert_eq!(link.play(9000, recovering), ascending[2..]);
                assert_eq!(link.payload_kbps, descending[0]);
            }
        }
    }

    #[test]
    fn a_long_submit_drops_two_steps_and_marginal_capacity_holds_it() {
        let mut link = Link::new(BitrateMode::Auto);
        assert_eq!(link.send(|_| Duration::from_millis(300)), Some(768));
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
        assert_eq!(link.payload_kbps, 768);
        assert_eq!(link.play(2500, occasional_jitter()), [882]);
        assert_eq!(link.play(1500, occasional_jitter()), [990]);
    }

    #[test]
    fn failed_probes_back_off_until_the_higher_tier_holds() {
        let mut link = Link::new(BitrateMode::Auto);
        for wait_ms in [2000, 4000, 8000, 16000, 16000] {
            assert_eq!(
                link.send(|period| period + Duration::from_millis(40)),
                Some(882)
            );
            assert!(link.play(wait_ms - 100, |_| READY).is_empty());
            assert_eq!(link.play(250, |_| READY), [990]);
        }
        assert!(link.play(1200, |_| READY).is_empty());
        assert_eq!(
            link.send(|period| period + Duration::from_millis(40)),
            Some(882)
        );
        assert_eq!(link.play(2200, |_| READY), [990]);
    }

    #[test]
    fn slow_overload_still_counts_as_a_failed_probe() {
        let mut link = Link::new(BitrateMode::Auto);
        assert_eq!(
            link.send(|period| period + Duration::from_millis(40)),
            Some(882)
        );
        assert_eq!(link.play(2200, |_| READY), [990]);

        // At 103% load, lag crosses 40 ms only after more than a second.
        assert_eq!(link.play(1500, |period| period * 103 / 100), [882]);
        assert!(link.play(3800, |_| READY).is_empty());
        assert_eq!(link.play(400, |_| READY), [990]);
    }

    #[test]
    fn healthy_playback_after_a_pause_clears_ceiling_backoff() {
        let mut link = Link::new(BitrateMode::Auto);
        let stall = |period: Duration| period + Duration::from_millis(40);
        assert_eq!(link.send(stall), Some(882));
        assert_eq!(link.play(2200, |_| READY), [990]);
        assert_eq!(link.send(stall), Some(882));
        assert_eq!(link.play(4200, |_| READY), [990]);

        link.stream.discontinuity();
        assert!(link.play(1200, |_| READY).is_empty());
        assert_eq!(link.send(stall), Some(882));
        assert_eq!(link.play(2200, |_| READY), [990]);
    }

    #[test]
    fn severe_probe_failure_only_delays_retrying_that_tier() {
        let mut link = Link::new(BitrateMode::Auto);
        assert_eq!(
            link.send(|period| period + Duration::from_millis(40)),
            Some(882)
        );
        assert_eq!(link.play(2200, |_| READY), [990]);
        assert_eq!(
            link.send(|period| period + Duration::from_millis(120)),
            Some(768)
        );
        assert_eq!(link.play(2200, |_| READY), [882]);
        assert!(link.play(3500, |_| READY).is_empty());
        assert_eq!(link.play(600, |_| READY), [990]);
    }

    #[test]
    fn pauses_and_explicit_gaps_discard_lag_and_recovery_progress() {
        for gap in [
            |link: &mut Link| link.clock += Duration::from_secs(5),
            |link: &mut Link| link.stream.discontinuity(),
        ] {
            let mut link = Link::new(BitrateMode::Auto);
            let burst = |period| period + Duration::from_millis(25);
            assert_eq!(link.send(burst), None);
            gap(&mut link);
            assert_eq!(link.send(burst), None);
            assert_eq!(link.send(burst), Some(882));

            assert!(link.play(1500, |_| READY).is_empty());
            gap(&mut link);
            assert!(link.play(1000, |_| READY).is_empty());
            assert_eq!(link.play(1500, |_| READY), [990]);
        }
    }

    #[test]
    fn auto_max_caps_start_and_recovery_while_preserving_mq_floor() {
        let mut sq = Link::new(BitrateMode::AutoSq);
        assert_eq!(sq.stream.target_kbps(), 660);
        assert_eq!(sq.send(|_| READY), None);
        assert_eq!(sq.payload_kbps, 660);
        assert!(sq.play(3000, |_| READY).is_empty());
        assert_eq!(sq.payload_kbps, 660);

        let overloaded = |period: Duration| period * 7 / 4;
        assert_eq!(sq.play(600, overloaded), [576, 396, 330]);
        assert_eq!(sq.payload_kbps, 330);
        assert_eq!(sq.play(5500, |_| READY), [396, 492, 576, 660]);
        assert!(sq.play(3000, |_| READY).is_empty());
        assert_eq!(sq.payload_kbps, 660);

        let mut mq = Link::new(BitrateMode::Fixed(Bitrate::MQ));
        assert_eq!(mq.stream.target_kbps(), 330);
        assert!(mq.play(1000, overloaded).is_empty());
        assert!(mq.play(3000, |_| READY).is_empty());
        assert_eq!(mq.payload_kbps, 330);
    }
}
