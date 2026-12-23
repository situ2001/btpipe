use super::{
    Control, Event, OutputOptions, StreamConfig, VolumeState,
    lifecycle::{Idle, Lifecycle},
    telemetry::{LevelMeter, StreamTrends},
};
use crate::{
    audio::{
        capture::{Input, SystemAudio},
        dsp::DspProcessor,
        encoder::ldac::{ChannelMode, Packet, StreamEncoder},
        pcm::{PcmBlock, SampleRate},
    },
    bluetooth::avdtp::{Driver, InputWait, Media, Submission},
    stream_wake::StreamWake,
    workarounds::awdl::Suppressor,
};
use std::{
    io,
    sync::mpsc::Receiver,
    time::{Duration, Instant},
};
use tracing::{Level, enabled, info, trace};

pub(super) struct Output<'a> {
    lifecycle: &'a mut Lifecycle,
    awdl: Option<Suppressor>,
    pause_awdl: bool,
    encoder: StreamEncoder,
    config: StreamConfig,
    sent_samples: u64,
    report: &'a mut dyn FnMut(Event),
    sent_before: Duration,
    meter: Option<Box<LevelMeter>>,
    trends: Option<StreamTrends>,
    dsp: DspProcessor,
}

pub(super) struct StreamInputs<'a> {
    pub(super) input: Input,
    pub(super) controls: &'a Receiver<Control>,
    pub(super) remote: Option<&'a Receiver<VolumeState>>,
    pub(super) rates: &'a [SampleRate],
    pub(super) modes: &'a [ChannelMode],
    pub(super) follow_rate: bool,
}

impl StreamInputs<'_> {
    pub(super) fn follow_source(
        &self,
        config: StreamConfig,
        source_rate_hz: u32,
    ) -> Option<StreamConfig> {
        let target = SampleRate::from_hz(source_rate_hz)?;
        if !self.follow_rate || target == config.sample_rate || !self.rates.contains(&target) {
            return None;
        }
        info!(source_rate_hz, "Following source sample rate");
        Some(StreamConfig {
            sample_rate: target,
            ..config
        })
    }
}

struct SubmittedPacket {
    sent: io::Result<bool>,
    samples: u32,
    payload_bytes: usize,
    started: Instant,
    completed: Instant,
}

#[derive(Default)]
pub(super) struct DelayReport(Option<u16>);

impl DelayReport {
    pub(super) fn flush(
        &mut self,
        pending: Option<u16>,
        capture: Option<&SystemAudio>,
        report: &mut dyn FnMut(Event),
    ) {
        // Approximate local HAL fetch and LDAC packetization latency.
        const LOCAL_PIPELINE_LATENCY_TENTHS_MS: u16 = 200;
        if let Some(delay_tenths_ms) = pending {
            self.0 = Some(delay_tenths_ms);
            report(Event::DelayReported { delay_tenths_ms });
        }
        if let Some(capture) = capture
            && let Some(delay_tenths_ms) = self.0.take()
        {
            capture.set_reported_latency_tenths_ms(
                delay_tenths_ms.saturating_add(LOCAL_PIPELINE_LATENCY_TENTHS_MS),
            );
        }
    }
}

impl<'a> Output<'a> {
    pub(super) fn new(
        config: StreamConfig,
        encoder: StreamEncoder,
        report: &'a mut dyn FnMut(Event),
        sent_before: Duration,
        options: OutputOptions,
        trends: Option<StreamTrends>,
        lifecycle: &'a mut Lifecycle,
    ) -> Self {
        lifecycle.output_ready(Instant::now());
        let mut output = Self {
            lifecycle,
            awdl: None,
            pause_awdl: false,
            encoder,
            config,
            sent_samples: 0,
            report,
            sent_before,
            meter: options
                .telemetry
                .then(|| Box::new(LevelMeter::new(config.sample_rate))),
            trends,
            dsp: DspProcessor::new(config.sample_rate, config.crossfeed),
        };
        output.set_pause_awdl(options.pause_awdl);
        output
    }

    pub(super) fn pause_awdl(&self) -> bool {
        self.pause_awdl
    }

    fn set_pause_awdl(&mut self, enabled: bool) {
        self.pause_awdl = enabled;
        self.awdl = if enabled {
            match Suppressor::connect() {
                Ok(client) => Some(client),
                Err(error) => {
                    tracing::debug!(%error, "AWDL helper unavailable");
                    (self.report)(Event::AwdlUnavailable);
                    None
                }
            }
        } else {
            None
        };
    }

    fn suppress_awdl(&mut self, playing: bool) {
        if let Some(client) = &mut self.awdl
            && let Err(error) = client.set_suppressed(playing)
        {
            tracing::debug!(%error, "Lost connection to AWDL helper");
            self.awdl = None;
            (self.report)(Event::AwdlUnavailable);
        }
    }

    pub(super) fn config(&self) -> StreamConfig {
        self.config
    }

    pub(super) fn run(
        &mut self,
        media: &mut Media<'_>,
        capture: &mut SystemAudio,
        mut delay: DelayReport,
        wake: &StreamWake,
        inputs: &StreamInputs<'_>,
    ) -> io::Result<Option<StreamConfig>> {
        self.flush_volume_state(inputs.remote);
        let result = media
            .drive(wake)
            .and_then(|mut driver| self.stream(&mut driver, capture, &mut delay, inputs));
        self.flush_trends();
        result
    }

    fn stream(
        &mut self,
        driver: &mut Driver<'_, '_>,
        capture: &mut SystemAudio,
        delay: &mut DelayReport,
        inputs: &StreamInputs<'_>,
    ) -> io::Result<Option<StreamConfig>> {
        let mut wait = InputWait::Ready;
        loop {
            if !driver.wait_for_input(wait, |pending| {
                delay.flush(pending, Some(capture), self.report);
                self.flush_volume_state(inputs.remote);
            })? {
                return Ok(None);
            }
            if let Some(next) = self.apply_controls(inputs) {
                return Ok(Some(next));
            }

            self.sync_endpoint(driver.is_suspended(), inputs.input, || {
                capture.mark_discontinuity()
            })?;

            let block = capture.read_block()?;
            let has_block = block.is_some();
            if let Some(block) = block {
                if block.discontinuity {
                    self.discontinuity();
                }
                if driver.is_suspended() {
                    driver.resume()?;
                }
                self.pcm_received(inputs.input);
                if let Some(packet) = self.submit(driver, block.samples)? {
                    delay.flush(driver.take_delay_report(), Some(capture), self.report);
                    if !self.record_sent(packet)? {
                        if !driver.is_suspended() {
                            return Ok(None);
                        }
                        capture.mark_discontinuity()?;
                        self.mark_suspended();
                    }
                }
            }
            if let Some(next) = self.handle_source_rate(capture, inputs) {
                return Ok(Some(next));
            }
            wait = if has_block {
                InputWait::Ready
            } else {
                let idle = self.input_idle_deadline(
                    inputs.input,
                    Instant::now(),
                    || driver.suspend(),
                    || capture.mark_discontinuity(),
                )?;
                let deadline = [capture.next_read_deadline(), idle]
                    .into_iter()
                    .flatten()
                    .min();
                InputWait::Idle { deadline }
            };
        }
    }

    fn flush_volume_state(&mut self, volume_rx: Option<&Receiver<VolumeState>>) {
        if let Some(state) = volume_rx.and_then(|receiver| receiver.try_iter().last()) {
            (self.report)(Event::VolumeChanged(state));
        }
    }

    fn process_pcm(&mut self, block: &mut PcmBlock) {
        self.dsp.process(block);
        if let Some(meter) = &mut self.meter
            && let Some(reading) = meter.observe(block)
        {
            (self.report)(Event::AudioLevel(reading));
        }
    }

    fn handle_source_rate(
        &mut self,
        capture: &mut SystemAudio,
        inputs: &StreamInputs<'_>,
    ) -> Option<StreamConfig> {
        let source_rate_hz = capture.take_source_rate_change()?;
        (self.report)(Event::SourceRateChanged { source_rate_hz });
        inputs.follow_source(self.config, source_rate_hz)
    }

    fn apply_controls(&mut self, inputs: &StreamInputs<'_>) -> Option<StreamConfig> {
        let mut config = None;
        for control in inputs.controls.try_iter() {
            match control {
                Control::Configure(next) => config = Some(next),
                Control::PauseAwdl(enabled) => self.set_pause_awdl(enabled),
            }
        }
        let next = config?;
        if !inputs.rates.contains(&next.sample_rate) {
            (self.report)(Event::SettingsRejected(format!(
                "Headset does not support {} Hz LDAC",
                next.sample_rate.hz()
            )));
            return None;
        }
        if !inputs.modes.contains(&next.channel_mode) {
            (self.report)(Event::SettingsRejected(format!(
                "Headset does not support {} LDAC",
                next.channel_mode.label()
            )));
            return None;
        }
        if next.sample_rate != self.config.sample_rate
            || next.channel_mode != self.config.channel_mode
        {
            return Some(next);
        }
        if let Err(error) = self.set_encoder_settings(next) {
            (self.report)(Event::SettingsRejected(error.to_string()));
            return None;
        }
        (self.report)(Event::SettingsChanged {
            config: self.config,
            target_kbps: self.encoder.target_kbps(),
        });
        None
    }

    fn set_encoder_settings(&mut self, next: StreamConfig) -> io::Result<()> {
        self.encoder.set_quality(next.bit_depth, next.bitrate)?;
        if next.crossfeed != self.config.crossfeed {
            self.dsp = DspProcessor::new(self.config.sample_rate, next.crossfeed);
        } else if next.bit_depth != self.config.bit_depth {
            self.dsp.discontinuity();
        }
        self.config = next;
        Ok(())
    }

    pub(super) fn sent_duration(&self) -> Duration {
        self.sent_before + time_for_samples(self.sent_samples, self.config.sample_rate)
    }

    pub(super) fn send_tone_block(
        &mut self,
        driver: &mut Driver<'_, '_>,
        block: &mut PcmBlock,
    ) -> io::Result<()> {
        if driver.is_suspended() {
            driver.resume()?;
        }
        self.suppress_awdl(true);
        if let Some(packet) = self.submit(driver, block)? {
            self.record_sent(packet)?;
        }
        Ok(())
    }

    fn sync_endpoint(
        &mut self,
        suspended: bool,
        input: Input,
        discard: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        match (suspended, self.lifecycle.is_suspended()) {
            (true, false) => {
                discard()?;
                self.mark_suspended();
            }
            (false, true) => {
                self.lifecycle.peer_started(Instant::now());
                self.wait_for_audio(input);
            }
            _ => {}
        }
        Ok(())
    }

    fn pcm_received(&mut self, input: Input) {
        self.suppress_awdl(true);
        if self.lifecycle.pcm_received() {
            (self.report)(Event::WaitingForAudio(input));
        }
    }

    fn submit(
        &mut self,
        driver: &mut Driver<'_, '_>,
        block: &mut PcmBlock,
    ) -> io::Result<Option<SubmittedPacket>> {
        self.process_pcm(block);
        let Some(packet) = encode_packet(&mut self.encoder, self.sent_samples, block)? else {
            return Ok(None);
        };
        let samples = packet.samples;
        let payload_bytes = packet.payload_len();
        let Submission {
            started,
            sent,
            gate_missed,
        } = driver.submit(packet.bytes);
        let completed = Instant::now();
        trace!(
            sample_start = self.sent_samples,
            pcm_frames = samples,
            packet_bytes = packet.bytes.len(),
            elapsed_us = (completed - started).as_micros(),
            gate_missed,
            submitted = matches!(sent, Ok(true)),
            "LDAC media send"
        );
        Ok(Some(SubmittedPacket {
            sent,
            samples,
            payload_bytes,
            started,
            completed,
        }))
    }

    fn record_sent(&mut self, packet: SubmittedPacket) -> io::Result<bool> {
        if !packet.sent? {
            self.encoder.discard_packet(packet.samples);
            return Ok(false);
        }
        let SubmittedPacket {
            samples,
            payload_bytes,
            started,
            completed,
            ..
        } = packet;
        // Close the previous second before this packet can change the ABR target.
        if let Some(trends) = &mut self.trends
            && let Some(sample) = trends.record(
                completed,
                completed - started,
                payload_bytes,
                samples,
                self.encoder.target_kbps(),
            )
        {
            (self.report)(Event::TrendSample(sample));
        }
        if let Some(target_kbps) = self.encoder.observe_send(started, completed, samples)? {
            info!(target_kbps, "LDAC ABR: targeting {target_kbps} kbps");
            (self.report)(Event::BitrateChanged { target_kbps });
        }
        let previous = self.sent_duration();
        self.sent_samples += u64::from(samples);
        let sent = self.sent_duration();
        if self.lifecycle.packet_sent(completed) || sent.as_secs() > previous.as_secs() {
            (self.report)(Event::Progress { sent });
        }
        Ok(true)
    }

    fn flush_trends(&mut self) {
        if let Some(trends) = &mut self.trends
            && let Some(sample) = trends.finish(self.encoder.target_kbps())
        {
            (self.report)(Event::TrendSample(sample));
        }
    }

    fn wait_for_audio(&mut self, input: Input) {
        // The headset may reject the later SUSPEND, leaving us waiting indefinitely.
        self.suppress_awdl(false);
        self.discontinuity();
        (self.report)(Event::WaitingForAudio(input));
    }

    fn mark_suspended(&mut self) {
        self.suppress_awdl(false);
        self.lifecycle.mark_suspended();
        self.discontinuity();
        (self.report)(Event::Suspended);
    }

    fn discontinuity(&mut self) {
        self.encoder.discontinuity();
        self.dsp.discontinuity();
        if let Some(meter) = &mut self.meter {
            meter.reset();
        }
        self.flush_trends();
    }

    fn input_idle_deadline(
        &mut self,
        input: Input,
        now: Instant,
        suspend: impl FnOnce() -> io::Result<bool>,
        discard: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<Option<Instant>> {
        match self.lifecycle.idle(now) {
            Idle::Sleep(deadline) => Ok(deadline),
            Idle::WaitForAudio(suspend_at) => {
                discard()?;
                self.wait_for_audio(input);
                Ok(Some(suspend_at))
            }
            Idle::RequestSuspend => {
                let suspended = suspend()?;
                discard()?;
                if suspended {
                    self.mark_suspended();
                } else {
                    self.lifecycle.suspend_rejected();
                    self.discontinuity();
                }
                Ok(None)
            }
        }
    }
}

fn encode_packet<'a>(
    encoder: &'a mut StreamEncoder,
    sent_samples: u64,
    block: &mut PcmBlock,
) -> io::Result<Option<Packet<'a>>> {
    let started = enabled!(Level::TRACE).then(Instant::now);
    let packet = encoder.packet(block);
    if let Some(started) = started {
        let output = packet.as_ref().ok().and_then(Option::as_ref);
        trace!(
            sample_start = sent_samples,
            pcm_frames = output.map_or(0, |packet| packet.samples),
            packet_bytes = output.map_or(0, |packet| packet.bytes.len()),
            elapsed_us = started.elapsed().as_micros(),
            ok = packet.is_ok(),
            "LDAC encode"
        );
    }
    packet
}

pub(super) fn time_for_samples(samples: u64, rate: SampleRate) -> Duration {
    Duration::from_secs_f64(samples as f64 / f64::from(rate.hz()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        audio::{
            dsp::CrossfeedMode,
            encoder::ldac::{BitDepth, Bitrate, BitrateMode},
            pcm::{FRAMES_PER_BLOCK, SAMPLES_PER_BLOCK},
        },
        playback::{
            lifecycle::{SUSPEND_AFTER_WAIT, WAIT_AFTER},
            telemetry::FLOOR_DB,
        },
    };
    use std::sync::mpsc;

    fn connected() -> Lifecycle {
        let mut lifecycle = Lifecycle::new();
        lifecycle.connected();
        lifecycle
    }

    fn output<'a>(
        report: &'a mut dyn FnMut(Event),
        lifecycle: &'a mut Lifecycle,
    ) -> io::Result<Output<'a>> {
        let config = StreamConfig::default();
        let encoder = StreamEncoder::new(
            895,
            config.sample_rate,
            config.channel_mode,
            config.bit_depth,
            config.bitrate,
        )?;
        Ok(Output::new(
            config,
            encoder,
            report,
            Duration::ZERO,
            OutputOptions::default(),
            None,
            lifecycle,
        ))
    }

    fn sent_packet(now: Instant) -> SubmittedPacket {
        SubmittedPacket {
            sent: Ok(true),
            samples: 128,
            payload_bytes: 330,
            started: now,
            completed: now,
        }
    }

    #[test]
    fn awdl_follows_pcm_idle_peer_suspend_and_output_drop() -> io::Result<()> {
        use std::{io::Read, os::unix::net::UnixStream};

        let mut report = |_| {};
        let mut lifecycle = connected();
        let mut output = output(&mut report, &mut lifecycle)?;
        let (client, mut helper) = UnixStream::pair()?;
        helper.set_nonblocking(true)?;
        output.awdl = Some(Suppressor::from_stream(client));

        let mut next_command = || -> io::Result<u8> {
            let mut byte = [0];
            helper.read_exact(&mut byte)?;
            Ok(byte[0])
        };
        let now = Instant::now();
        output.pcm_received(Input::Hal);
        output.record_sent(sent_packet(now))?;
        output.pcm_received(Input::Hal);
        assert_eq!(next_command()?, b'1');

        output.input_idle_deadline(
            Input::Hal,
            now + WAIT_AFTER,
            || panic!("early suspend"),
            || Ok(()),
        )?;
        assert_eq!(next_command()?, b'0');

        output.pcm_received(Input::Hal);
        assert_eq!(next_command()?, b'1');
        output.sync_endpoint(true, Input::Hal, || Ok(()))?;
        assert_eq!(next_command()?, b'0');

        output.pcm_received(Input::Hal);
        assert_eq!(next_command()?, b'1');
        drop(output);
        assert_eq!(next_command()?, b'0');
        assert_eq!(helper.read(&mut [0])?, 0);
        Ok(())
    }

    #[test]
    fn live_awdl_toggle_releases_the_helper_without_restarting_playback() -> io::Result<()> {
        use std::{io::Read, os::unix::net::UnixStream};

        let mut report = |_| {};
        let mut lifecycle = connected();
        let mut output = output(&mut report, &mut lifecycle)?;
        let (client, mut helper) = UnixStream::pair()?;
        helper.set_nonblocking(true)?;
        output.awdl = Some(Suppressor::from_stream(client));
        output.pause_awdl = true;
        output.pcm_received(Input::Hal);
        let (sender, controls) = mpsc::channel();
        let inputs = StreamInputs {
            input: Input::Hal,
            controls: &controls,
            remote: None,
            rates: &SampleRate::OPTIONS,
            modes: &ChannelMode::OPTIONS,
            follow_rate: false,
        };
        assert!(sender.send(Control::PauseAwdl(false)).is_ok());
        assert_eq!(output.apply_controls(&inputs), None);
        assert!(!output.pause_awdl());
        output.pcm_received(Input::Hal);
        let mut commands = Vec::new();
        helper.read_to_end(&mut commands)?;
        assert_eq!(commands, b"10");
        Ok(())
    }

    #[test]
    fn tone_reports_levels_and_spectrum_only_for_tui_without_stream_trends() -> io::Result<()> {
        let config = StreamConfig {
            bitrate: BitrateMode::Fixed(Bitrate::DEFAULT),
            ..StreamConfig::default()
        };
        for metering in [false, true] {
            let encoder = StreamEncoder::new(
                895,
                config.sample_rate,
                config.channel_mode,
                config.bit_depth,
                config.bitrate,
            )?;
            let mut reading = None;
            let mut report = |event| {
                if let Event::AudioLevel(level) = event {
                    reading = Some(level);
                }
            };
            let mut lifecycle = connected();
            let mut output = Output::new(
                config,
                encoder,
                &mut report,
                Duration::ZERO,
                OutputOptions {
                    telemetry: metering,
                    ..OutputOptions::default()
                },
                None,
                &mut lifecycle,
            );
            let rate = config.sample_rate.hz() as usize;
            for start in (0..rate / 20).step_by(FRAMES_PER_BLOCK) {
                let mut block = std::array::from_fn(|i| {
                    let phase =
                        std::f32::consts::TAU * 440.0 * (start + i / 2) as f32 / rate as f32;
                    phase.sin() * 0.2
                });
                output.process_pcm(&mut block);
            }
            assert_eq!(reading.is_some(), metering);
            if let Some(level) = reading {
                assert!(level.left_rms_db > FLOOR_DB && level.right_rms_db > FLOOR_DB);
                assert!(level.spectrum_db.iter().any(|&db| f32::from(db) > FLOOR_DB));
            }
        }
        Ok(())
    }

    #[test]
    fn resume_discards_pending_audio_and_preserves_rtp_and_abr() -> io::Result<()> {
        fn packet(encoder: &mut StreamEncoder, level: f32) -> io::Result<(Vec<u8>, u32)> {
            loop {
                if let Some(packet) = encoder.packet(&mut [level; SAMPLES_PER_BLOCK])? {
                    return Ok((packet.bytes.to_vec(), packet.samples));
                }
            }
        }

        for rate in [SampleRate::Hz48000, SampleRate::Hz96000] {
            let config = StreamConfig {
                sample_rate: rate,
                ..StreamConfig::default()
            };
            let encoder =
                |mode| StreamEncoder::new(895, rate, config.channel_mode, config.bit_depth, mode);
            let mut report = |_| {};
            let mut lifecycle = connected();
            let mut output = Output::new(
                config,
                encoder(BitrateMode::Auto)?,
                &mut report,
                Duration::ZERO,
                OutputOptions::default(),
                None,
                &mut lifecycle,
            );
            let (_, samples) = packet(&mut output.encoder, 0.75)?;
            let now = Instant::now();
            output.record_sent(SubmittedPacket {
                samples,
                started: now - Duration::from_millis(100),
                ..sent_packet(now)
            })?;
            assert_eq!(output.encoder.target_kbps(), 882);
            let target = Bitrate::from_kbps(882).ok_or(io::ErrorKind::InvalidData)?;
            // Leave an encoded frame at 48 kHz or half a PCM frame at 96 kHz.
            assert!(
                output
                    .encoder
                    .packet(&mut [0.75; SAMPLES_PER_BLOCK])?
                    .is_none()
            );
            output.input_idle_deadline(
                Input::Tap,
                now + WAIT_AFTER,
                || panic!("early suspend"),
                || Ok(()),
            )?;
            output.input_idle_deadline(
                Input::Tap,
                now + WAIT_AFTER + SUSPEND_AFTER_WAIT,
                || Ok(true),
                || Ok(()),
            )?;

            let (resumed, _) = packet(&mut output.encoder, 0.0)?;
            let (silent, _) = packet(&mut encoder(BitrateMode::Fixed(target))?, 0.0)?;
            assert_eq!(&resumed[2..4], &1u16.to_be_bytes());
            assert_eq!(&resumed[4..8], &samples.to_be_bytes());
            assert_eq!(&resumed[12..], &silent[12..]);
        }
        Ok(())
    }

    #[test]
    fn idle_deadlines_suspend_once_and_first_packet_reports_progress_without_telemetry()
    -> io::Result<()> {
        let mut events = Vec::new();
        let mut report = |event| events.push(event);
        let mut lifecycle = connected();
        let mut output = output(&mut report, &mut lifecycle)?;
        let start = Instant::now();
        output.record_sent(sent_packet(start))?;
        let waiting = start + WAIT_AFTER;
        let suspend_at = waiting + SUSPEND_AFTER_WAIT;
        let mut calls = 0;
        let mut idle = |now| {
            output.input_idle_deadline(
                Input::Tap,
                now,
                || {
                    calls += 1;
                    Ok(true)
                },
                || Ok(()),
            )
        };
        assert_eq!(idle(start)?, Some(waiting));
        assert_eq!(idle(waiting)?, Some(suspend_at));
        assert_eq!(
            idle(suspend_at - Duration::from_millis(1))?,
            Some(suspend_at)
        );
        assert_eq!(idle(suspend_at)?, None);
        assert_eq!(idle(suspend_at + WAIT_AFTER)?, None);
        assert_eq!(calls, 1);
        output.record_sent(sent_packet(suspend_at + WAIT_AFTER))?;
        assert!(matches!(
            events.as_slice(),
            [
                Event::Progress { .. },
                Event::WaitingForAudio(Input::Tap),
                Event::Suspended,
                Event::Progress { .. }
            ]
        ));
        Ok(())
    }

    #[test]
    fn short_resume_exits_suspended_and_discards_pcm_even_if_suspend_is_rejected() -> io::Result<()>
    {
        let mut events = Vec::new();
        let mut report = |event| events.push(event);
        let mut lifecycle = connected();
        let mut output = output(&mut report, &mut lifecycle)?;
        output.mark_suspended();
        output.pcm_received(Input::Hal);
        let now = Instant::now();
        let mut pcm = [0.75; SAMPLES_PER_BLOCK];
        output.process_pcm(&mut pcm);
        assert!(output.encoder.packet(&mut pcm)?.is_none());
        let mut gaps = 0;
        let mut discard = || {
            gaps += 1;
            Ok(())
        };
        let idle = now + WAIT_AFTER;
        let deadline = output.input_idle_deadline(
            Input::Hal,
            idle,
            || panic!("early suspend"),
            &mut discard,
        )?;
        assert_eq!(deadline, Some(idle + SUSPEND_AFTER_WAIT));
        output.input_idle_deadline(Input::Hal, idle + SUSPEND_AFTER_WAIT, || Ok(false), discard)?;
        assert_eq!(gaps, 2);
        let mut fresh = [0.5; SAMPLES_PER_BLOCK];
        output.process_pcm(&mut fresh);
        assert_eq!(fresh[0], 0.0);
        assert!(output.encoder.packet(&mut fresh)?.is_none());
        assert!(matches!(
            events.as_slice(),
            [Event::Suspended, Event::WaitingForAudio(Input::Hal), ..]
        ));
        Ok(())
    }

    #[test]
    fn peer_start_without_pcm_rearms_idle_suspend() -> io::Result<()> {
        let mut events = Vec::new();
        let mut report = |event| events.push(event);
        let mut lifecycle = connected();
        let mut output = output(&mut report, &mut lifecycle)?;
        let mut gaps = 0;
        for suspended in [true, true, false, false] {
            output.sync_endpoint(suspended, Input::Tap, || {
                gaps += 1;
                Ok(())
            })?;
        }
        assert_eq!(gaps, 1);
        output.input_idle_deadline(
            Input::Tap,
            Instant::now() + SUSPEND_AFTER_WAIT,
            || Ok(true),
            || Ok(()),
        )?;
        assert!(matches!(
            events.as_slice(),
            [
                Event::Suspended,
                Event::WaitingForAudio(Input::Tap),
                Event::Suspended,
            ]
        ));
        Ok(())
    }

    #[test]
    fn initial_idle_wait_stops_scheduling_after_rejection() -> io::Result<()> {
        let mut report = |_| {};
        let mut lifecycle = connected();
        let mut output = output(&mut report, &mut lifecycle)?;
        let now = Instant::now();
        let Some(deadline) =
            output.input_idle_deadline(Input::Hal, now, || panic!("early SUSPEND"), || Ok(()))?
        else {
            panic!("initial capture must have an idle deadline");
        };
        assert!(deadline <= now + SUSPEND_AFTER_WAIT);
        assert_eq!(
            output.input_idle_deadline(Input::Hal, deadline, || Ok(false), || Ok(()))?,
            None
        );
        assert_eq!(
            output.input_idle_deadline(
                Input::Hal,
                deadline + WAIT_AFTER,
                || panic!("repeated SUSPEND"),
                || Ok(())
            )?,
            None
        );
        Ok(())
    }

    #[test]
    fn suspended_settings_only_rebuild_for_rate_or_channel_changes() -> io::Result<()> {
        let mut report = |_| {};
        let mut lifecycle = connected();
        let mut output = output(&mut report, &mut lifecycle)?;
        output.mark_suspended();
        let (sender, controls) = mpsc::channel();
        let inputs = StreamInputs {
            input: Input::Hal,
            controls: &controls,
            remote: None,
            rates: &SampleRate::OPTIONS,
            modes: &ChannelMode::OPTIONS,
            follow_rate: false,
        };
        let local = StreamConfig {
            bit_depth: BitDepth::S16,
            bitrate: BitrateMode::Fixed(Bitrate::SQ),
            crossfeed: CrossfeedMode::Bs2b,
            ..output.config
        };
        assert!(sender.send(Control::Configure(local)).is_ok());
        assert_eq!(output.apply_controls(&inputs), None);
        assert_eq!(output.config, local);
        assert!(output.lifecycle.is_suspended());
        for next in [
            StreamConfig {
                sample_rate: SampleRate::Hz96000,
                ..local
            },
            StreamConfig {
                channel_mode: ChannelMode::DualChannel,
                ..local
            },
        ] {
            assert!(sender.send(Control::Configure(next)).is_ok());
            assert_eq!(output.apply_controls(&inputs), Some(next));
        }
        Ok(())
    }

    #[test]
    fn only_discontinuous_live_changes_restart_the_fade_even_without_telemetry() -> io::Result<()> {
        let mut config = StreamConfig::default();
        let encoder = StreamEncoder::new(
            895,
            config.sample_rate,
            config.channel_mode,
            config.bit_depth,
            config.bitrate,
        )?;
        let mut report = |_| {};
        let mut lifecycle = connected();
        let mut output = Output::new(
            config,
            encoder,
            &mut report,
            Duration::ZERO,
            OutputOptions::default(),
            None,
            &mut lifecycle,
        );
        let check_fade = |output: &mut Output<'_>| {
            let mut block = [0.5; SAMPLES_PER_BLOCK];
            output.process_pcm(&mut block);
            assert_eq!(block[0], 0.0);
            assert!(block[SAMPLES_PER_BLOCK - 1] > 0.0);
            block.fill(0.5);
            output.process_pcm(&mut block);
            assert_eq!(block[SAMPLES_PER_BLOCK - 1], 0.5);
        };
        check_fade(&mut output);
        config.bitrate = BitrateMode::Fixed(Bitrate::SQ);
        output.set_encoder_settings(config)?;
        let mut block = [0.5; SAMPLES_PER_BLOCK];
        output.process_pcm(&mut block);
        assert_eq!(block, [0.5; SAMPLES_PER_BLOCK]);

        config.bit_depth = BitDepth::S24;
        output.set_encoder_settings(config)?;
        check_fade(&mut output);
        for mode in [CrossfeedMode::Bs2b, CrossfeedMode::Off] {
            config.crossfeed = mode;
            output.set_encoder_settings(config)?;
            check_fade(&mut output);
        }
        let now = Instant::now();
        output.record_sent(sent_packet(now - WAIT_AFTER))?;
        assert!(
            output
                .input_idle_deadline(Input::Hal, now, || Ok(false), || Ok(()))?
                .is_some()
        );
        check_fade(&mut output);
        Ok(())
    }
}
