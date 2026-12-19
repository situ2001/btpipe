use super::{App, Focus, MeterState};
use crate::{
    audio::{capture::Input, encoder::ldac::ChannelMode, pcm::SampleRate},
    bluetooth::Device,
    playback::{self, StreamConfig, VolumeState},
    tui::{
        process::{Operation, Options, Update, Worker},
        protocol::Event,
        trends::Trends,
    },
};
use std::{
    io,
    time::{Duration, Instant},
};

pub(in crate::tui) struct Active {
    pub(in crate::tui) operation: Operation,
    pub(in crate::tui) device: Device,
    pub(in crate::tui) options: Options,
    pub(in crate::tui) phase: Phase,
    pub(in crate::tui) target_kbps: Option<u32>,
    pub(in crate::tui) endpoint: Option<u8>,
    pub(in crate::tui) media_mtu: Option<u16>,
    pub(in crate::tui) source_rate_hz: Option<u32>,
    pub(in crate::tui) delay_tenths_ms: Option<u16>,
    pub(in crate::tui) volume: Option<VolumeState>,
    pub(in crate::tui) meter: MeterState,
    pub(in crate::tui) sent: Duration,
    pub(in crate::tui) applying_settings: bool,
    pub(super) rates: Vec<SampleRate>,
    pub(super) channel_modes: Vec<ChannelMode>,
    worker: Worker,
    stop_handler_ready: bool,
    failed: bool,
}

pub(in crate::tui) enum Phase {
    Connecting,
    Reconnecting(String),
    Negotiating,
    Configured,
    StartingTap,
    WaitingForAudio(Input),
    Suspended,
    Sending,
    Closed,
    Stopping,
}

impl App {
    pub(super) fn start(&mut self, operation: Operation) {
        if let Err(error) = self.start_operation(operation) {
            self.set_error(error.to_string());
        }
    }

    pub(super) fn launch_stream(&mut self) {
        self.notice = None;
        self.last_error = None;
        let options = self.options();
        if let Err(error) = self.launch_operation(Operation::Stream, options) {
            self.set_error(error.to_string());
        }
    }

    fn start_operation(&mut self, operation: Operation) -> io::Result<()> {
        self.notice = None;
        self.last_error = None;
        let options = self.options();
        if operation == Operation::Stream
            && matches!(options.input, Input::Hal)
            && !self.ensure_hal()?
        {
            return Ok(());
        }
        self.launch_operation(operation, options)
    }

    fn launch_operation(&mut self, operation: Operation, mut options: Options) -> io::Result<()> {
        let Some(device) = self.devices.selected().cloned() else {
            return Ok(());
        };
        let address = device.normalized_address();
        if operation == Operation::Probe {
            options.takeover = false;
        }
        let worker = Worker::start(operation, &device.address, options)?;
        if operation == Operation::Probe {
            self.probes.remove(&address);
        }
        if operation == Operation::Stream {
            self.trends = Trends::default();
        }
        if options.takeover {
            self.preferences.remember_takeover(&address);
            self.last_takeover = Some(address);
        }
        self.active = Some(Active {
            operation,
            device,
            options,
            phase: Phase::Connecting,
            target_kbps: None,
            endpoint: None,
            media_mtu: None,
            source_rate_hz: None,
            delay_tenths_ms: None,
            volume: None,
            meter: MeterState::new(Instant::now()),
            sent: Duration::ZERO,
            applying_settings: false,
            rates: Vec::new(),
            channel_modes: Vec::new(),
            worker,
            stop_handler_ready: false,
            failed: false,
        });
        Ok(())
    }

    pub(super) fn stop_stream(&mut self) {
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.operation == Operation::Stream)
        {
            self.stop_active();
        }
    }

    pub(super) fn stop_active(&mut self) {
        if let Some(active) = &mut self.active
            && let Err(error) = active.stop()
        {
            self.last_error = Some(error.to_string());
        }
    }

    pub(super) fn poll_playback(&mut self) {
        let Some(active) = &mut self.active else {
            return;
        };
        loop {
            match active.worker.poll() {
                Ok(Some(Update::Event(Event::Playback(playback::Event::TrendSample(sample))))) => {
                    self.trends.record(sample)
                }
                Ok(Some(Update::Event(Event::Playback(playback::Event::SettingsRejected(
                    error,
                ))))) => {
                    self.last_error = Some(error);
                    active.applying_settings = false;
                }
                Ok(Some(Update::Event(Event::Playback(event)))) => {
                    let save_profile = matches!(
                        event,
                        playback::Event::Configured { .. }
                            | playback::Event::SettingsChanged { .. }
                    );
                    if matches!(event, playback::Event::Reconnecting { .. }) {
                        self.settings_editor = None;
                        self.focus = Focus::Devices;
                        self.last_error = None;
                    }
                    if matches!(event, playback::Event::CaptureReady { .. }) {
                        self.trends
                            .ensure_started(Instant::now(), &active.device.normalized_address());
                    }
                    if let Err(error) = active.report(event) {
                        self.last_error = Some(error.to_string());
                    }
                    if active.operation == Operation::Stream {
                        let applied = active.options.stream;
                        let address = active.device.normalized_address();
                        self.settings.stream = applied;
                        if save_profile && self.device_profiles.get(&address) != Some(&applied) {
                            self.device_profiles.insert(address, applied);
                            self.preferences.save_device_profiles(&self.device_profiles);
                        }
                    }
                }
                Ok(Some(Update::Event(Event::Probe { sinks, .. }))) => {
                    self.probes
                        .insert(active.device.normalized_address(), sinks);
                }
                Ok(Some(Update::Event(Event::Error(error)))) => {
                    self.last_error = Some(error);
                    active.failed = true;
                }
                Ok(Some(Update::Finished(status))) => {
                    if !status.success()
                        && !active.failed
                        && !matches!(active.phase, Phase::Stopping)
                    {
                        self.last_error = Some(format!("Playback process exited with {status}"));
                    }
                    self.trends.stop_stream();
                    self.active = None;
                    self.settings_editor = None;
                    self.devices.refresh_now();
                    return;
                }
                Ok(None) => return,
                Err(error) => {
                    self.last_error = Some(error.to_string());
                    active.failed = true;
                    return;
                }
            }
        }
    }
}

impl Active {
    fn stop(&mut self) -> io::Result<()> {
        if !matches!(self.phase, Phase::Stopping) {
            // Stream workers install their signal handler before Connecting.
            if self.operation != Operation::Stream || self.stop_handler_ready {
                self.worker.stop()?;
            }
            self.phase = Phase::Stopping;
        }
        Ok(())
    }

    pub(super) fn configure(&mut self, config: StreamConfig) -> io::Result<()> {
        self.worker.configure(config)?;
        self.applying_settings = true;
        Ok(())
    }

    fn report(&mut self, event: playback::Event) -> io::Result<()> {
        use playback::Event as Playback;
        if matches!(self.phase, Phase::Stopping) {
            if matches!(event, Playback::Connecting) {
                self.stop_handler_ready = true;
                self.worker.stop()?;
            }
            return Ok(());
        }
        match event {
            Playback::Connecting => {
                self.stop_handler_ready = true;
                self.phase = Phase::Connecting;
            }
            Playback::Reconnecting { reason, .. } => {
                self.target_kbps = None;
                self.source_rate_hz = None;
                self.volume = None;
                self.applying_settings = false;
                self.meter.silence(Instant::now());
                self.phase = Phase::Reconnecting(reason);
            }
            Playback::Negotiating => self.phase = Phase::Negotiating,
            Playback::AvailableRates(rates) => {
                self.rates = rates;
            }
            Playback::AvailableChannelModes(modes) => {
                self.channel_modes = modes;
            }
            Playback::Configured {
                target_kbps,
                config,
                endpoint,
                media_mtu,
                ..
            } => {
                self.endpoint = Some(endpoint);
                self.media_mtu = Some(media_mtu);
                self.delay_tenths_ms = None;
                self.set_applied_settings(config, target_kbps);
                self.phase = Phase::Configured;
            }
            Playback::SettingsChanged {
                config,
                target_kbps,
            } => {
                self.set_applied_settings(config, target_kbps);
            }
            Playback::SettingsRejected(_) => unreachable!("settings errors are routed to App"),
            Playback::StartingTap => self.phase = Phase::StartingTap,
            Playback::CaptureReady {
                input,
                source_rate_hz,
            } => {
                self.source_rate_hz = Some(source_rate_hz);
                self.phase = Phase::WaitingForAudio(input);
            }
            Playback::SourceRateChanged { source_rate_hz } => {
                self.source_rate_hz = Some(source_rate_hz);
            }
            Playback::WaitingForAudio(input) => {
                self.meter.silence(Instant::now());
                self.phase = Phase::WaitingForAudio(input);
            }
            Playback::Suspended => {
                self.meter.silence(Instant::now());
                self.phase = Phase::Suspended;
            }
            Playback::DelayReported { delay_tenths_ms } => {
                self.delay_tenths_ms = Some(delay_tenths_ms);
            }
            Playback::VolumeChanged(volume) => {
                self.volume = Some(volume);
            }
            Playback::AudioLevel(reading) => {
                self.meter.record(reading, Instant::now());
            }
            Playback::Progress { sent } => {
                self.sent = sent;
                self.phase = Phase::Sending;
            }
            Playback::BitrateChanged { target_kbps } => {
                self.target_kbps = Some(target_kbps);
            }
            Playback::TrendSample(_) => unreachable!("trend samples are routed to Trends"),
            Playback::Closed { sent } => {
                self.sent = sent;
                self.phase = Phase::Closed;
            }
        }
        Ok(())
    }

    fn set_applied_settings(&mut self, config: StreamConfig, target_kbps: u32) {
        self.options.stream = config;
        self.target_kbps = Some(target_kbps);
        self.applying_settings = false;
    }
}
