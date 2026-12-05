use super::{
    Event, StreamConfig, StreamOptions, VolumeState,
    link::PlaybackLink,
    pipeline::{LiveTelemetry, Output, StreamInputs},
    priority::raise_stream_thread_priority,
    remote::RemoteControl,
};
use crate::{
    audio::{
        capture::{CaptureOptions, Input, SystemAudio},
        pcm::SampleRate,
    },
    bluetooth::Backend,
    stream_wake::{self, StreamWake},
};
use std::{
    io,
    sync::mpsc::Receiver,
    time::{Duration, Instant},
};
use tracing::{info, warn};

pub(crate) fn stream_system_audio(
    query: &str,
    backend: Backend,
    input: Input,
    options: StreamOptions,
    controls: &Receiver<StreamConfig>,
    report: &mut dyn FnMut(Event),
) -> io::Result<()> {
    input.preflight()?;
    raise_stream_thread_priority()?;
    let wake = stream_wake::watch_stop(matches!(backend, Backend::ClassicXpc { .. }))?;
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
        if error.kind() == io::ErrorKind::Interrupted && stream_wake::stopping() {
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
    wake: Option<&StreamWake>,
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
    let mut capture: Option<SystemAudio> = None;
    let mut remote = None;

    let mut trend_started: Option<Instant> = None;
    let mut sent = Duration::ZERO;
    let mut matched_initial_rate = false;
    loop {
        let (next, duration) = link.with_stream(
            config,
            report,
            |media, encoder, device, mut delay, report| {
                stream_wake::check_stop()?;
                let starting_capture = capture.is_none();
                let capture = match capture.as_mut() {
                    Some(capture) => {
                        capture.set_rate(config.sample_rate, !follow_rate)?;
                        capture
                    }
                    None => {
                        if matches!(input, Input::Tap) {
                            report(Event::StartingTap);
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
                        return Ok((
                            Some(StreamConfig {
                                sample_rate: target,
                                ..config
                            }),
                            Duration::ZERO,
                        ));
                    }
                }
                let started = *trend_started.get_or_insert_with(Instant::now);
                let telemetry = LiveTelemetry::new(input, sent, started, config.sample_rate);
                report(Event::CaptureReady {
                    input,
                    source_rate_hz: capture.source_rate_hz(),
                });
                delay.flush(media.take_delay_report(), Some(capture), report);
                if starting_capture {
                    let sync_hal_volume = matches!(input, Input::Hal);
                    if wake.is_some() {
                        remote = RemoteControl::start(device, sync_hal_volume)
                            .map_err(
                                |error| warn!(%error, "Could not start Bluetooth AVRCP worker"),
                            )
                            .ok();
                    }
                    if sync_hal_volume && remote.is_none() {
                        report(Event::VolumeChanged(VolumeState::Software));
                    }
                }
                let mut output = Output::new(config, encoder, report, Some(telemetry));
                output.run(
                    media,
                    capture,
                    delay,
                    wake,
                    &StreamInputs {
                        controls,
                        remote: remote.as_ref().map(|(_, receiver)| receiver),
                        rates: &rates,
                        modes: &modes,
                        follow_rate,
                    },
                )
            },
        )?;
        sent = duration;
        let Some(next) = next else { break };
        config = next;
    }
    report(Event::Closed { sent });
    Ok(())
}
