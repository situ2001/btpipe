mod live_pump;
pub(crate) mod meter;
pub(crate) mod spectrum;
mod stream_trends;
mod volume;

use crate::{
    audio::{
        capture::{CaptureOptions, Input, SystemAudio},
        dsp::{CrossfeedMode, DspProcessor, EqPreset, PeqSpec},
        encoder::{
            BitDepth, Bitrate, ChannelMode, Encoder, FRAMES_PER_BLOCK, Packet, PcmBlock,
            SAMPLE_RATE, SAMPLES_PER_BLOCK, SampleRate, abr::Abr,
        },
        wake::{self, CaptureWake},
    },
    bluetooth::{
        self, Backend, Channel, Device,
        avdtp::{Session, Sink},
    },
};
use serde::{Deserialize, Serialize};
use std::{
    f64::consts::TAU,
    io,
    sync::mpsc::Receiver,
    time::{Duration, Instant},
};
pub(crate) use meter::LevelReading;
use meter::LevelMeter;
use stream_trends::StreamTrends;
pub(crate) use stream_trends::TrendSample;
use tracing::{Level, debug, enabled, info, trace, warn};

// Approximate local HAL fetch + LDAC packetization latency added on top of headset delay.
const LOCAL_PIPELINE_LATENCY_TENTHS_MS: u16 = 200;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub enum BitrateMode {
    Fixed(Bitrate),
    #[default]
    Auto,
    AutoMin(Bitrate),
}

impl BitrateMode {
    pub fn is_auto(self) -> bool {
        matches!(self, Self::Auto | Self::AutoMin(_))
    }

    pub fn abr_floor(self) -> Option<Bitrate> {
        match self {
            Self::AutoMin(floor) => Some(floor),
            Self::Fixed(_) | Self::Auto => None,
        }
    }

    pub fn starting_bitrate(self) -> Bitrate {
        match self {
            Self::Fixed(rate) => rate,
            Self::Auto => Abr::START_BITRATE,
            Self::AutoMin(floor) => {
                if floor.kbps() > Abr::START_BITRATE.kbps() {
                    floor
                } else {
                    Abr::START_BITRATE
                }
            }
        }
    }

    pub fn label(self, rate: SampleRate) -> String {
        match self {
            Self::Auto => "Auto".to_owned(),
            Self::AutoMin(floor) => format!("Auto ≥ {}", floor.kbps_at(rate)),
            Self::Fixed(bitrate) => format!("{} kbps", bitrate.kbps_at(rate)),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct StreamConfig {
    pub sample_rate: SampleRate,
    pub bit_depth: BitDepth,
    pub bitrate: BitrateMode,
    #[serde(default)]
    pub channel_mode: ChannelMode,
    #[serde(default)]
    pub eq: EqPreset,
    #[serde(default)]
    pub crossfeed: CrossfeedMode,
}

#[derive(Clone, Debug, Default)]
pub struct StreamOptions {
    pub config: StreamConfig,
    pub follow_rate: bool,
    pub auto_output: bool,
    pub custom_eq: Option<PeqSpec>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) enum VolumeState {
    Hardware { level: u8 },
    Software,
}

#[derive(Deserialize, Serialize)]
pub(crate) enum Event {
    Connecting,
    Negotiating,
    Configured {
        device: String,
        target_kbps: u32,
        config: StreamConfig,
        endpoint: u8,
        media_mtu: u16,
    },
    AvailableRates(Vec<SampleRate>),
    AvailableChannelModes(Vec<ChannelMode>),
    StartingTap,
    CaptureReady {
        input: Input,
        source_rate_hz: u32,
    },
    SourceRateChanged {
        source_rate_hz: u32,
    },
    WaitingForAudio(Input),
    DelayReported {
        delay_tenths_ms: u16,
    },
    VolumeChanged(VolumeState),
    AudioLevel(LevelReading),
    Progress {
        sent: Duration,
    },
    SettingsChanged {
        config: StreamConfig,
        target_kbps: u32,
    },
    SettingsRejected(String),
    BitrateChanged {
        target_kbps: u32,
    },
    TrendSample(TrendSample),
    Closed {
        sent: Duration,
    },
}

pub fn play_test_tone(
    query: &str,
    backend: Backend,
    report: &mut dyn FnMut(Event),
) -> io::Result<()> {
    const TONE_FRAMES: usize = 2 * SAMPLE_RATE as usize;
    const TONE_HZ: f64 = 440.0;
    const AMPLITUDE: f32 = 0.2;

    let mut link = PlaybackLink::connect(query, backend, report)?;
    let config = StreamConfig {
        bitrate: BitrateMode::Fixed(Bitrate::DEFAULT),
        ..StreamConfig::default()
    };
    let ((), sent) = link.with_output(config, false, None, report, |output, _| {
        let phase_per_frame = TAU * TONE_HZ / f64::from(SAMPLE_RATE);
        let start = Instant::now();
        let mut block = [0.0; SAMPLES_PER_BLOCK];
        for first_frame in (0..TONE_FRAMES).step_by(FRAMES_PER_BLOCK) {
            for (offset, frame) in block.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let phase = (first_frame + offset) as f64 * phase_per_frame;
                *frame = [phase.sin() as f32 * AMPLITUDE; 2];
            }
            output
                .session
                .wait_until(start + time_for_samples(first_frame as u64, config.sample_rate))?;
            output.send_block(&mut block)?;
        }
        output
            .session
            .wait_until(start + time_for_samples(TONE_FRAMES as u64, config.sample_rate))
    })?;
    report(Event::Closed { sent });
    Ok(())
}

pub fn stream_system_audio(
    query: &str,
    backend: Backend,
    input: Input,
    options: StreamOptions,
    controls: &Receiver<StreamConfig>,
    report: &mut dyn FnMut(Event),
) -> io::Result<()> {
    input.preflight()?;
    raise_stream_thread_priority()?;
    let wake = wake::watch_stop(matches!(backend, Backend::ClassicXpc { .. }))?;
    stream(
        query,
        backend,
        input,
        options,
        controls,
        wake.as_ref(),
        report,
    )
    .or_else(|error| {
        if error.kind() == io::ErrorKind::Interrupted && wake::stopping() {
            Ok(())
        } else {
            Err(error)
        }
    })
}

fn stream(
    query: &str,
    backend: Backend,
    input: Input,
    options: StreamOptions,
    controls: &Receiver<StreamConfig>,
    wake: Option<&CaptureWake>,
    report: &mut dyn FnMut(Event),
) -> io::Result<()> {
    let mut link = PlaybackLink::connect(query, backend, report)?;
    let rates = link.available_rates();
    let modes = link.available_channel_modes();
    report(Event::AvailableRates(rates.clone()));
    report(Event::AvailableChannelModes(modes.clone()));
    let mut config = options.config;
    if !modes.is_empty() && !modes.contains(&config.channel_mode) {
        config.channel_mode = modes[0];
    }
    let follow_rate = options.follow_rate;
    let auto_output = options.auto_output;
    let custom_eq = options.custom_eq;
    let mut capture: Option<SystemAudio> = None;
    let mut _volume = None;
    let mut volume_rx: Option<Receiver<VolumeState>> = None;
    let mut trend_started: Option<Instant> = None;
    let mut sent = Duration::ZERO;
    let mut matched_initial_rate = false;
    loop {
        let (next, duration) =
            link.with_output(config, follow_rate, custom_eq.clone(), report, |output, device| {
                wake::check_stop()?;
                let starting_capture = capture.is_none();
                let capture = match capture.as_mut() {
                    Some(capture) => {
                        capture.set_rate(config.sample_rate, !follow_rate)?;
                        capture
                    }
                    None => {
                        if matches!(input, Input::Tap) {
                            (output.report)(Event::StartingTap);
                        }
                        capture.insert(SystemAudio::start(
                            input,
                            config.sample_rate,
                            CaptureOptions {
                                sync_hal_rate: !follow_rate,
                                auto_output,
                            },
                        )?)
                    }
                };
                if follow_rate && !matched_initial_rate {
                    matched_initial_rate = true;
                    if let Some(target) = SampleRate::from_hz(capture.source_rate_hz())
                        && target != config.sample_rate
                        && rates.contains(&target)
                    {
                        info!(
                            source_rate_hz = target.hz(),
                            "Matching initial source sample rate"
                        );
                        return Ok(Some(StreamConfig {
                            sample_rate: target,
                            ..config
                        }));
                    }
                }
                output.sent_before = sent;
                output.capture_activity = Some(CaptureActivity::Waiting(input));
                let started = *trend_started.get_or_insert_with(Instant::now);
                output.trends = Some(StreamTrends::new(started, config.sample_rate));
                (output.report)(Event::CaptureReady {
                    input,
                    source_rate_hz: capture.source_rate_hz(),
                });
                output.flush_delay_report(Some(capture));
                if let Some(wake) = wake {
                    if starting_capture {
                        match volume::VolumeSync::start(device, matches!(input, Input::Hal)) {
                            Ok((sync, rx)) => {
                                _volume = Some(sync);
                                volume_rx = Some(rx);
                            }
                            Err(error) => {
                                warn!(%error, "Could not start Bluetooth AVRCP worker");
                                if matches!(input, Input::Hal) {
                                    (output.report)(Event::VolumeChanged(VolumeState::Software));
                                }
                            }
                        }
                    }
                    output.flush_volume_state(volume_rx.as_ref());
                    return live_pump::run(
                        output,
                        capture,
                        wake,
                        controls,
                        volume_rx.as_ref(),
                        &rates,
                        &modes,
                    );
                }
                if starting_capture && matches!(input, Input::Hal) {
                    (output.report)(Event::VolumeChanged(VolumeState::Software));
                }
                stream_public(output, capture, controls, &rates, &modes)
            })?;
        sent = duration;
        let Some(next) = next else { break };
        config = next;
    }
    report(Event::Closed { sent });
    Ok(())
}

fn raise_stream_thread_priority() -> io::Result<()> {
    // SAFETY: SCHED_OTHER is a valid POSIX scheduler policy on macOS.
    let priority = unsafe { libc::sched_get_priority_max(libc::SCHED_OTHER) };
    if priority == -1 {
        return Err(io::Error::other(format!(
            "could not get the maximum time-sharing priority: {}",
            io::Error::last_os_error()
        )));
    }
    // SAFETY: sched_param contains an integer and reserved bytes, which may be zero.
    let mut params = unsafe { std::mem::zeroed::<libc::sched_param>() };
    params.sched_priority = priority;
    // SAFETY: The calling pthread is live, and params holds a valid SCHED_OTHER priority.
    let status =
        unsafe { libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_OTHER, &params) };
    if status != 0 {
        return Err(io::Error::other(format!(
            "could not set the stream thread's time-sharing priority: {}",
            io::Error::from_raw_os_error(status)
        )));
    }
    Ok(())
}

fn stream_public(
    output: &mut LdacOutput<'_>,
    capture: &mut SystemAudio,
    controls: &Receiver<StreamConfig>,
    rates: &[SampleRate],
    modes: &[ChannelMode],
) -> io::Result<Option<StreamConfig>> {
    let wait = time_for_samples(FRAMES_PER_BLOCK as u64, output.config.sample_rate);
    while !wake::stopping() {
        if let Some(next) = output.apply_controls(controls, rates, modes) {
            return Ok(Some(next));
        }
        if let Some(block) = capture.read_block()? {
            output.send_block(block)?;
            if let Some(next) = output.handle_source_rate(capture, rates) {
                return Ok(Some(next));
            }
        } else {
            if let Some(next) = output.handle_source_rate(capture, rates) {
                return Ok(Some(next));
            }
            output.input_idle_deadline();
            let started = enabled!(Level::TRACE).then(Instant::now);
            // IOBluetooth delivers its callbacks through the main run loop.
            let result = output.session.wait_until(Instant::now() + wait);
            if let Some(started) = started {
                trace!(
                    requested_us = wait.as_micros(),
                    elapsed_us = started.elapsed().as_micros(),
                    ok = result.is_ok(),
                    "PCM poll wait"
                );
            }
            result?;
            output.flush_delay_report(Some(capture));
        }
    }
    Ok(None)
}

struct LdacOutput<'session> {
    session: &'session mut Session,
    media: &'session Channel,
    encoder: Encoder,
    abr: Option<Abr>,
    target: Bitrate,
    config: StreamConfig,
    follow_rate: bool,
    sent_samples: u64,
    sent_before: Duration,
    report: &'session mut dyn FnMut(Event),
    capture_activity: Option<CaptureActivity>,
    trends: Option<StreamTrends>,
    meter: LevelMeter,
    dsp: DspProcessor,
    custom_eq: Option<PeqSpec>,
    last_delay_tenths_ms: Option<u16>,
}

#[derive(Clone, Copy)]
enum CaptureActivity {
    Waiting(Input),
    Sending {
        input: Input,
        last_packet_at: Instant,
    },
}

struct PlaybackLink {
    device: Device,
    session: Session,
    sinks: Vec<Sink>,
}

impl PlaybackLink {
    fn connect(query: &str, backend: Backend, report: &mut dyn FnMut(Event)) -> io::Result<Self> {
        report(Event::Connecting);
        let device = bluetooth::paired_device(query)?;
        wake::check_stop()?;
        let mut session = Session::connect(&device, backend)?;
        wake::check_stop()?;
        report(Event::Negotiating);
        let sinks = session.sinks()?;
        wake::check_stop()?;
        Ok(Self {
            device,
            session,
            sinks,
        })
    }

    fn available_rates(&self) -> Vec<SampleRate> {
        SampleRate::OPTIONS
            .into_iter()
            .filter(|&rate| {
                self.sinks
                    .iter()
                    .any(|sink| !sink.busy && sink.supports_stereo(rate))
            })
            .collect()
    }

    fn available_channel_modes(&self) -> Vec<ChannelMode> {
        ChannelMode::OPTIONS
            .into_iter()
            .filter(|&mode| {
                self.sinks
                    .iter()
                    .any(|sink| !sink.busy && sink.supports_mode(mode))
            })
            .collect()
    }

    fn with_output<T>(
        &mut self,
        config: StreamConfig,
        follow_rate: bool,
        custom_eq: Option<PeqSpec>,
        report: &mut dyn FnMut(Event),
        play: impl FnOnce(&mut LdacOutput<'_>, &Device) -> io::Result<T>,
    ) -> io::Result<(T, Duration)> {
        let rate = config.sample_rate;
        let channel_mode = config.channel_mode;
        let mut supported = self
            .sinks
            .iter()
            .filter(|sink| sink.supports(rate, channel_mode))
            .peekable();
        if supported.peek().is_none() {
            return Err(io::Error::other(format!(
                "headset did not advertise {} LDAC at {} Hz",
                channel_mode.label(),
                rate.hz()
            )));
        }
        let sink = supported.find(|sink| !sink.busy).ok_or_else(|| {
            io::Error::other("the LDAC endpoint is in use; stop other playback and try again")
        })?;
        let device = &self.device;
        self.session
            .with_media(sink, device, rate, channel_mode, |session, media| {
                let target = config.bitrate.starting_bitrate();
                let abr = config
                    .bitrate
                    .is_auto()
                    .then(|| Abr::new(config.bitrate.abr_floor()))
                    .transpose()?;
                let encoder = Encoder::with_format(
                    media.outgoing_mtu,
                    target,
                    rate,
                    config.bit_depth,
                    channel_mode,
                )?;
                session.start()?;
                debug!(
                    seid = sink.number(),
                    media_mtu = media.outgoing_mtu,
                    sample_rate = rate.hz(),
                    channel_mode = channel_mode.label(),
                    initial_kbps = target.kbps_at(rate),
                    adaptive = abr.is_some(),
                    "LDAC stream started"
                );
                report(Event::Configured {
                    device: device.name.clone(),
                    target_kbps: target.kbps_at(rate),
                    config,
                    endpoint: sink.number(),
                    media_mtu: media.outgoing_mtu,
                });
                let eq_spec = custom_eq.clone().or_else(|| config.eq.spec());
                let dsp = DspProcessor::new(rate, eq_spec.as_ref(), config.crossfeed);
                let mut output = LdacOutput {
                    session,
                    media,
                    encoder,
                    abr,
                    target,
                    config,
                    follow_rate,
                    sent_samples: 0,
                    sent_before: Duration::ZERO,
                    report,
                    capture_activity: None,
                    trends: None,
                    meter: LevelMeter::new(),
                    dsp,
                    custom_eq,
                    last_delay_tenths_ms: None,
                };
                output.flush_delay_report(None);
                let result = play(&mut output, device);
                output.flush_trends();
                Ok((result?, output.sent_duration()))
            })
    }
}

impl LdacOutput<'_> {
    pub(super) fn flush_delay_report(&mut self, capture: Option<&SystemAudio>) {
        if let Some(delay_tenths_ms) = self.session.take_delay_report() {
            self.last_delay_tenths_ms = Some(delay_tenths_ms);
            (self.report)(Event::DelayReported { delay_tenths_ms });
            if let Some(capture) = capture {
                capture.set_reported_latency_tenths_ms(
                    delay_tenths_ms.saturating_add(LOCAL_PIPELINE_LATENCY_TENTHS_MS),
                );
            }
        } else if let (Some(capture), Some(delay_tenths_ms)) = (capture, self.last_delay_tenths_ms)
        {
            capture.set_reported_latency_tenths_ms(
                delay_tenths_ms.saturating_add(LOCAL_PIPELINE_LATENCY_TENTHS_MS),
            );
            self.last_delay_tenths_ms = None;
        }
    }

    pub(super) fn flush_volume_state(&mut self, volume_rx: Option<&Receiver<VolumeState>>) {
        let Some(volume_rx) = volume_rx else { return };
        if let Some(state) = volume_rx.try_iter().last() {
            (self.report)(Event::VolumeChanged(state));
        }
    }

    pub(super) fn process_pcm(&mut self, block: &mut PcmBlock) {
        self.dsp.process(block);
        if let Some(reading) =
            self.meter
                .observe(block, self.config.sample_rate.hz(), Instant::now())
        {
            (self.report)(Event::AudioLevel(reading));
        }
    }

    pub(super) fn handle_source_rate(
        &mut self,
        capture: &mut SystemAudio,
        rates: &[SampleRate],
    ) -> Option<StreamConfig> {
        let source_rate_hz = capture.take_source_rate_change()?;
        (self.report)(Event::SourceRateChanged { source_rate_hz });
        if !self.follow_rate {
            return None;
        }
        let target = SampleRate::from_hz(source_rate_hz)?;
        if target == self.config.sample_rate || !rates.contains(&target) {
            return None;
        }
        info!(source_rate_hz, "Following source sample rate");
        Some(StreamConfig {
            sample_rate: target,
            ..self.config
        })
    }

    fn apply_controls(
        &mut self,
        controls: &Receiver<StreamConfig>,
        rates: &[SampleRate],
        modes: &[ChannelMode],
    ) -> Option<StreamConfig> {
        let next = controls.try_iter().last()?;
        if !rates.contains(&next.sample_rate) {
            (self.report)(Event::SettingsRejected(format!(
                "Headset does not support {} Hz LDAC",
                next.sample_rate.hz()
            )));
            return None;
        }
        if !modes.contains(&next.channel_mode) {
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
            target_kbps: self.target.kbps_at(self.config.sample_rate),
        });
        None
    }

    fn set_encoder_settings(&mut self, next: StreamConfig) -> io::Result<()> {
        let changed_mode = next.bitrate != self.config.bitrate;
        let target = if changed_mode {
            next.bitrate.starting_bitrate()
        } else {
            self.target
        };
        let abr = (changed_mode && next.bitrate.is_auto())
            .then(|| Abr::new(next.bitrate.abr_floor()))
            .transpose()?;
        if next.bit_depth != self.config.bit_depth {
            self.encoder.set_depth(next.bit_depth, target)?;
        } else if changed_mode {
            self.encoder.set_bitrate(target)?;
        }
        if changed_mode {
            self.abr = abr;
        }
        if next.eq != self.config.eq || next.crossfeed != self.config.crossfeed {
            if next.eq != self.config.eq {
                self.custom_eq = None;
            }
            let eq_spec = self.custom_eq.clone().or_else(|| next.eq.spec());
            self.dsp = DspProcessor::new(self.config.sample_rate, eq_spec.as_ref(), next.crossfeed);
        }
        self.config = next;
        self.target = target;
        Ok(())
    }

    fn sent_duration(&self) -> Duration {
        self.sent_before + time_for_samples(self.sent_samples, self.config.sample_rate)
    }

    fn send_block(&mut self, block: &mut PcmBlock) -> io::Result<()> {
        self.process_pcm(block);
        let packet = encode_packet(&mut self.encoder, self.sent_samples, block);
        let Some(packet) = packet? else {
            return Ok(());
        };
        let samples = packet.samples;
        let payload_bytes = packet.payload_len();
        let started = Instant::now();
        let send = self.media.send(packet.bytes);
        let completed = Instant::now();
        trace!(
            sample_start = self.sent_samples,
            pcm_frames = samples,
            packet_bytes = packet.bytes.len(),
            elapsed_us = (completed - started).as_micros(),
            ok = send.is_ok(),
            "LDAC media send"
        );
        send?;
        self.record_sent(samples, payload_bytes, started, completed)
    }

    fn record_sent(
        &mut self,
        samples: u32,
        payload_bytes: usize,
        started: Instant,
        completed: Instant,
    ) -> io::Result<()> {
        // Close the previous second before this packet can change the ABR target.
        if let Some(trends) = &mut self.trends
            && let Some(sample) = trends.record(
                completed,
                completed - started,
                payload_bytes,
                samples,
                self.target.kbps_at(self.config.sample_rate),
            )
        {
            (self.report)(Event::TrendSample(sample));
        }
        if let Some(abr) = &mut self.abr
            && let Some(bitrate) =
                abr.observe_send(&mut self.encoder, started, completed, samples)?
        {
            let target_kbps = bitrate.kbps_at(self.config.sample_rate);
            self.target = bitrate;
            info!(target_kbps, "LDAC ABR: targeting {target_kbps} kbps");
            (self.report)(Event::BitrateChanged { target_kbps });
        }
        let previous = self.sent_duration();
        let first = self.sent_samples == 0;
        self.sent_samples += u64::from(samples);
        let sent = self.sent_duration();
        let was_waiting = matches!(self.capture_activity, Some(CaptureActivity::Waiting(_)));
        if let Some(CaptureActivity::Waiting(input) | CaptureActivity::Sending { input, .. }) =
            self.capture_activity
        {
            self.capture_activity = Some(CaptureActivity::Sending {
                input,
                last_packet_at: completed,
            });
        }
        if was_waiting || first || sent.as_secs() > previous.as_secs() {
            (self.report)(Event::Progress { sent });
        }
        Ok(())
    }

    fn flush_trends(&mut self) {
        if let Some(trends) = &mut self.trends
            && let Some(sample) = trends.finish(self.target.kbps_at(self.config.sample_rate))
        {
            (self.report)(Event::TrendSample(sample));
        }
    }

    fn waiting_for_audio(&mut self, input: Input) {
        self.flush_trends();
        self.meter.reset();
        self.capture_activity = Some(CaptureActivity::Waiting(input));
        (self.report)(Event::WaitingForAudio(input));
    }

    fn input_idle_deadline(&mut self) -> Option<Instant> {
        let Some(CaptureActivity::Sending {
            input,
            last_packet_at,
        }) = self.capture_activity
        else {
            return None;
        };
        // Short gaps between capture blocks are normal while audio is playing.
        let deadline = last_packet_at + Duration::from_secs(1);
        if Instant::now() < deadline {
            return Some(deadline);
        }
        self.waiting_for_audio(input);
        None
    }
}

fn encode_packet<'a>(
    encoder: &'a mut Encoder,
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

fn time_for_samples(samples: u64, rate: SampleRate) -> Duration {
    Duration::from_secs_f64(samples as f64 / f64::from(rate.hz()))
}
