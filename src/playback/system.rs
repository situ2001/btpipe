use super::{
    Event, StreamConfig, StreamOptions, VolumeState,
    link::PlaybackLink,
    pipeline::{Output, StreamInputs},
    priority::raise_stream_thread_priority,
    remote::RemoteControl,
    telemetry::StreamTrends,
};
use crate::{
    audio::capture::{CaptureOptions, Input, SystemAudio},
    bluetooth::{Backend, avdtp::transport_failed},
    stream_wake::{self, StreamWake},
};
use std::{
    io,
    sync::mpsc::Receiver,
    time::{Duration, Instant},
};
use tracing::warn;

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
    recover(
        options,
        report,
        |state, report| {
            stream(
                query,
                backend,
                input,
                state,
                controls,
                wake.as_ref(),
                report,
            )
        },
        wait_for_retry,
    )
    .or_else(super::finish_on_stop)
}

// Only session state survives a disconnect. In particular, the HAL output
// guard and the AVRCP worker must be dropped before waiting for the headset.
struct StreamState {
    options: StreamOptions,
    sent: Duration,
    trend_started: Option<Instant>,
}

fn recover(
    options: StreamOptions,
    report: &mut dyn FnMut(Event),
    mut attempt: impl FnMut(&mut StreamState, &mut dyn FnMut(Event)) -> io::Result<()>,
    mut wait: impl FnMut(Duration) -> io::Result<()>,
) -> io::Result<()> {
    const INITIAL: Duration = Duration::from_secs(1);
    const MAX: Duration = Duration::from_secs(8);
    let mut state = StreamState {
        options,
        sent: Duration::ZERO,
        trend_started: None,
    };
    let mut delay = None;
    loop {
        stream_wake::check_stop()?;
        let reconnecting = delay.is_some();
        let result = attempt(&mut state, &mut |event| {
            match event {
                Event::Connecting if reconnecting => return,
                // Opening signaling enables retry. Only resumed capture resets backoff.
                Event::Negotiating => {
                    delay.get_or_insert(INITIAL);
                }
                Event::CaptureReady { .. } => delay = Some(INITIAL),
                _ => {}
            }
            report(event);
        });
        let Err(error) = result else {
            report(Event::Closed { sent: state.sent });
            return Ok(());
        };
        stream_wake::check_stop()?;
        let Some(retry_in) = delay.filter(|_| options.reconnect && transport_failed(&error)) else {
            return Err(error);
        };
        report(Event::Reconnecting {
            reason: error.to_string(),
            retry_in,
        });
        wait(retry_in)?;
        delay = Some((retry_in * 2).min(MAX));
    }
}

fn wait_for_retry(delay: Duration) -> io::Result<()> {
    let deadline = Instant::now() + delay;
    loop {
        stream_wake::check_stop()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        std::thread::sleep(remaining.min(stream_wake::STOP_CHECK_INTERVAL));
    }
}

fn stream(
    query: &str,
    backend: Backend,
    input: Input,
    state: &mut StreamState,
    controls: &Receiver<StreamConfig>,
    wake: Option<&StreamWake>,
    report: &mut dyn FnMut(Event),
) -> io::Result<()> {
    let options = &mut state.options;
    let mut link = PlaybackLink::connect(query, backend, report)?;
    let rates = link.available_rates();
    let modes = link.available_channel_modes();
    report(Event::AvailableRates(rates.clone()));
    report(Event::AvailableChannelModes(modes.clone()));
    if !modes.is_empty() && !modes.contains(&options.config.channel_mode) {
        options.config.channel_mode = modes[0];
    }
    let follow_rate = options.follow_rate;
    let auto_output = options.auto_output;
    let mut remote = None;
    let mut capture: Option<SystemAudio> = None;

    loop {
        let config = options.config;
        let reconfigure = link.with_stream(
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
                let inputs = StreamInputs {
                    input,
                    controls,
                    remote: remote.as_ref().map(|(_, receiver)| receiver),
                    rates: &rates,
                    modes: &modes,
                    follow_rate,
                };
                if starting_capture
                    && let Some(next) = inputs.follow_source(config, capture.source_rate_hz())
                {
                    options.config = next;
                    return Ok(true);
                }
                let trends = options.telemetry.then(|| {
                    let started = *state.trend_started.get_or_insert_with(Instant::now);
                    StreamTrends::new(started, config.sample_rate)
                });
                report(Event::CaptureReady {
                    input,
                    source_rate_hz: capture.source_rate_hz(),
                });
                delay.flush(media.take_delay_report(), Some(capture), report);
                let mut output = Output::new(
                    config,
                    encoder,
                    report,
                    state.sent,
                    options.telemetry,
                    trends,
                );
                let result = output.run(media, capture, delay, wake, &inputs);
                // Keep accepted live edits even if the next send or CLOSE fails.
                state.sent = output.sent_duration();
                options.config = output.config();
                if let Some(next) = result? {
                    options.config = next;
                    return Ok(true);
                }
                Ok(false)
            },
        )?;
        if !reconfigure {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{
        dsp::CrossfeedMode,
        encoder::ldac::{BitDepth, Bitrate, BitrateMode, ChannelMode},
        pcm::SampleRate,
    };
    use std::io::ErrorKind;

    fn options() -> StreamOptions {
        StreamOptions {
            reconnect: true,
            ..StreamOptions::default()
        }
    }

    #[test]
    fn reconnects_only_for_transport_failures_after_connecting() {
        for (enabled, connected, kind) in [
            (false, true, ErrorKind::BrokenPipe),
            (true, false, ErrorKind::TimedOut),
            (true, true, ErrorKind::PermissionDenied),
            (true, true, ErrorKind::NotFound),
            (true, true, ErrorKind::Other),
            (true, true, ErrorKind::InvalidData),
            (true, true, ErrorKind::Interrupted),
        ] {
            let result = recover(
                StreamOptions {
                    reconnect: enabled,
                    ..options()
                },
                &mut |_| {},
                |_, report| {
                    report(Event::Connecting);
                    if connected {
                        report(Event::Negotiating);
                    }
                    Err(kind.into())
                },
                |_| panic!("unexpected retry for {kind:?}"),
            );
            assert!(result.is_err_and(|error| error.kind() == kind));
        }
    }

    #[test]
    fn retries_back_off_until_capture_resumes_and_keep_live_settings() -> io::Result<()> {
        let latest = StreamConfig {
            sample_rate: SampleRate::Hz96000,
            bit_depth: BitDepth::S24,
            bitrate: BitrateMode::Fixed(Bitrate::SQ),
            channel_mode: ChannelMode::DualChannel,
            crossfeed: CrossfeedMode::Bs2b,
        };
        let mut waits = Vec::new();
        let mut events = Vec::new();
        let mut attempts = 0;
        recover(
            options(),
            &mut |event| events.push(event),
            |state, report| {
                attempts += 1;
                report(Event::Connecting);
                if attempts > 1 {
                    assert_eq!(state.options.config, latest);
                    assert_eq!(state.sent.as_secs(), 12);
                }
                if attempts == 2 {
                    return Err(ErrorKind::ConnectionRefused.into());
                }
                report(Event::Negotiating);
                match attempts {
                    1 => {
                        state.options.config = latest;
                        state.sent = Duration::from_secs(12);
                        Err(ErrorKind::BrokenPipe.into())
                    }
                    3..=5 => Err(ErrorKind::TimedOut.into()),
                    6 => {
                        report(Event::CaptureReady {
                            input: Input::Hal,
                            source_rate_hz: 96000,
                        });
                        Err(ErrorKind::UnexpectedEof.into())
                    }
                    _ => Ok(()),
                }
            },
            |delay| {
                waits.push(delay.as_secs());
                Ok(())
            },
        )?;
        assert_eq!(waits, [1, 2, 4, 8, 8, 1]);
        assert!(matches!(
            events.as_slice(),
            [
                Event::Connecting,
                Event::Negotiating,
                Event::Reconnecting { .. },
                Event::Reconnecting { .. },
                Event::Negotiating,
                ..
            ]
        ));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, Event::Reconnecting { .. }))
                .count(),
            waits.len()
        );
        assert!(matches!(events.last(), Some(Event::Closed { sent }) if sent.as_secs() == 12));
        Ok(())
    }

    #[test]
    fn a_reopened_capture_follows_the_new_rate_and_keeps_live_settings() {
        let (_, controls) = std::sync::mpsc::channel();
        let inputs = StreamInputs {
            input: Input::Tap,
            controls: &controls,
            remote: None,
            rates: &SampleRate::OPTIONS,
            modes: &ChannelMode::OPTIONS,
            follow_rate: true,
        };
        let config = StreamConfig {
            bitrate: BitrateMode::AutoMax(Bitrate::SQ),
            crossfeed: CrossfeedMode::Bs2b,
            ..StreamConfig::default()
        };
        assert_eq!(inputs.follow_source(config, 48000), None);
        assert_eq!(
            inputs.follow_source(config, 96000),
            Some(StreamConfig {
                sample_rate: SampleRate::Hz96000,
                ..config
            })
        );
    }

    #[test]
    fn stopping_during_backoff_never_opens_another_link() {
        let mut attempts = 0;
        let result = recover(
            options(),
            &mut |_| {},
            |_, report| {
                attempts += 1;
                assert_eq!(attempts, 1);
                report(Event::Negotiating);
                Err(ErrorKind::NotConnected.into())
            },
            |_| Err(ErrorKind::Interrupted.into()),
        );
        assert!(result.is_err_and(|error| error.kind() == ErrorKind::Interrupted));
    }
}
