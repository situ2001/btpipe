use super::{
    Event, StreamConfig, VolumeState,
    telemetry::{LevelMeter, StreamTrends},
};
use crate::{
    audio::{
        capture::{Input, SystemAudio},
        dsp::DspProcessor,
        encoder::ldac::{ChannelMode, Packet, StreamEncoder},
        pcm::{FRAMES_PER_BLOCK, PcmBlock, SampleRate},
    },
    bluetooth::avdtp::{Driver, InputWait, Media, Submission},
    stream_wake::StreamWake,
};
use std::{
    io,
    sync::mpsc::Receiver,
    time::{Duration, Instant},
};
use tracing::{Level, enabled, info, trace};

pub(super) struct Output<'a> {
    encoder: StreamEncoder,
    config: StreamConfig,
    sent_samples: u64,
    report: &'a mut dyn FnMut(Event),
    sent_before: Duration,
    meter: Option<Box<LevelMeter>>,
    live: Option<LiveTelemetry>,
    dsp: DspProcessor,
}

pub(super) struct LiveTelemetry {
    input: Input,
    last_packet_at: Option<Instant>,
    trends: StreamTrends,
}

impl LiveTelemetry {
    pub(super) fn new(input: Input, started: Instant, rate: SampleRate) -> Self {
        Self {
            input,
            last_packet_at: None,
            trends: StreamTrends::new(started, rate),
        }
    }
}

pub(super) struct StreamInputs<'a> {
    pub(super) controls: &'a Receiver<StreamConfig>,
    pub(super) remote: Option<&'a Receiver<VolumeState>>,
    pub(super) rates: &'a [SampleRate],
    pub(super) modes: &'a [ChannelMode],
    pub(super) follow_rate: bool,
}

struct SubmittedPacket {
    sent: io::Result<bool>,
    serviced_signaling: bool,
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
        metering: bool,
        live: Option<LiveTelemetry>,
    ) -> Self {
        Self {
            encoder,
            config,
            sent_samples: 0,
            report,
            sent_before,
            meter: metering.then(|| Box::new(LevelMeter::new(config.sample_rate))),
            live,
            dsp: DspProcessor::new(config.sample_rate, config.crossfeed),
        }
    }

    pub(super) fn run(
        &mut self,
        media: &mut Media<'_>,
        capture: &mut SystemAudio,
        mut delay: DelayReport,
        wake: Option<&StreamWake>,
        inputs: &StreamInputs<'_>,
    ) -> io::Result<(Option<StreamConfig>, Duration)> {
        self.flush_volume_state(inputs.remote);
        let result = media
            .drive(wake)
            .and_then(|mut driver| self.stream(&mut driver, capture, &mut delay, inputs));
        self.flush_trends();
        Ok((result?, self.sent_duration()))
    }

    fn stream(
        &mut self,
        driver: &mut Driver<'_, '_>,
        capture: &mut SystemAudio,
        delay: &mut DelayReport,
        inputs: &StreamInputs<'_>,
    ) -> io::Result<Option<StreamConfig>> {
        let poll_interval = time_for_samples(FRAMES_PER_BLOCK as u64, self.config.sample_rate);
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

            let block = capture.read_block()?;
            let has_block = block.is_some();
            if let Some(block) = block
                && let Some(packet) = self.submit(driver, block)?
            {
                if packet.serviced_signaling {
                    delay.flush(driver.take_delay_report(), Some(capture), self.report);
                }
                if !self.record_sent(packet)? {
                    return Ok(None);
                }
            }
            if let Some(next) = self.handle_source_rate(capture, inputs) {
                return Ok(Some(next));
            }
            wait = if has_block {
                InputWait::Ready
            } else {
                let deadline = [capture.next_read_deadline(), self.input_idle_deadline()]
                    .into_iter()
                    .flatten()
                    .min();
                InputWait::Idle {
                    poll_interval,
                    deadline,
                }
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
        if !inputs.follow_rate {
            return None;
        }
        let target = SampleRate::from_hz(source_rate_hz)?;
        if target == self.config.sample_rate || !inputs.rates.contains(&target) {
            return None;
        }
        info!(source_rate_hz, "Following source sample rate");
        Some(StreamConfig {
            sample_rate: target,
            ..self.config
        })
    }

    fn apply_controls(&mut self, inputs: &StreamInputs<'_>) -> Option<StreamConfig> {
        let next = inputs.controls.try_iter().last()?;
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
        if let Some(packet) = self.submit(driver, block)? {
            self.record_sent(packet)?;
        }
        Ok(())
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
        let started = Instant::now();
        let submission = driver.submit(packet.bytes);
        let completed = Instant::now();
        let (sent, serviced_signaling) = match submission {
            Submission::Blocking(sent) => {
                trace!(
                    sample_start = self.sent_samples,
                    pcm_frames = samples,
                    packet_bytes = packet.bytes.len(),
                    elapsed_us = (completed - started).as_micros(),
                    ok = sent.is_ok(),
                    "LDAC media send"
                );
                (sent.map(|()| true), false)
            }
            Submission::Live { sent, gate_missed } => {
                trace!(
                    sample_start = self.sent_samples,
                    pcm_frames = samples,
                    packet_bytes = packet.bytes.len(),
                    elapsed_us = (completed - started).as_micros(),
                    gate_missed,
                    submitted = matches!(sent, Ok(true)),
                    "LDAC media send"
                );
                (sent, true)
            }
        };
        Ok(Some(SubmittedPacket {
            sent,
            serviced_signaling,
            samples,
            payload_bytes,
            started,
            completed,
        }))
    }

    fn record_sent(&mut self, packet: SubmittedPacket) -> io::Result<bool> {
        if !packet.sent? {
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
        if let Some(live) = &mut self.live
            && let Some(sample) = live.trends.record(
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
        let first = self.sent_samples == 0;
        self.sent_samples += u64::from(samples);
        let sent = self.sent_duration();
        let was_waiting = self
            .live
            .as_mut()
            .is_some_and(|live| live.last_packet_at.replace(completed).is_none());
        if was_waiting || first || sent.as_secs() > previous.as_secs() {
            (self.report)(Event::Progress { sent });
        }
        Ok(true)
    }

    fn flush_trends(&mut self) {
        if let Some(live) = &mut self.live
            && let Some(sample) = live.trends.finish(self.encoder.target_kbps())
        {
            (self.report)(Event::TrendSample(sample));
        }
    }

    fn input_idle_deadline(&mut self) -> Option<Instant> {
        let live = self.live.as_mut()?;
        // Short gaps between capture blocks are normal while audio is playing.
        let deadline = live.last_packet_at? + Duration::from_secs(1);
        if Instant::now() < deadline {
            return Some(deadline);
        }
        live.last_packet_at = None;
        let input = live.input;
        if let Some(meter) = &mut self.meter {
            meter.reset();
        }
        self.flush_trends();
        (self.report)(Event::WaitingForAudio(input));
        None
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
    use crate::audio::encoder::ldac::{Bitrate, BitrateMode};
    use crate::playback::telemetry::FLOOR_DB;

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
            let mut output =
                Output::new(config, encoder, &mut report, Duration::ZERO, metering, None);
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
}
