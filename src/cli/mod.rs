mod logging;

use crate::{
    audio::{
        capture::Input,
        dsp::CrossfeedMode,
        encoder::ldac::{BitDepth, Bitrate, BitrateMode, ChannelMode},
        pcm::SampleRate,
    },
    bluetooth::{self, Backend, avdtp::Session},
    playback::{self, StreamConfig, StreamOptions},
    tui::{
        self,
        protocol::{self, Event},
    },
};
use clap::{Args, Parser, Subcommand};
use std::{io, process::ExitCode, str::FromStr};

#[derive(Parser)]
#[command(
    about = "Play Mac audio on a paired Bluetooth headset using LDAC",
    after_help = format!("Fixed LDAC bitrates in kbps (48/96 kHz): {}", bitrate_choices(SampleRate::Hz48000))
)]
struct Cli {
    #[arg(long, global = true, hide = true)]
    tui_events: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// List paired Bluetooth devices
    List,
    /// Open the interactive playback console (default)
    Tui,
    /// Report the headset's AVDTP capabilities
    Probe {
        #[command(flatten)]
        bluetooth: BluetoothArgs,
        /// Paired headset name or Bluetooth address
        headset: String,
    },
    /// Play a test tone on the headset over LDAC
    Test {
        #[command(flatten)]
        bluetooth: BluetoothArgs,
        /// Paired headset name or Bluetooth address
        headset: String,
    },
    /// Stream system audio
    Stream {
        #[command(flatten)]
        bluetooth: BluetoothArgs,
        /// System audio input
        #[arg(long, value_enum, default_value_t = Input::Hal)]
        input: Input,
        /// LDAC sample rate in Hz
        #[arg(long, value_enum, default_value = "48000")]
        sample_rate: SampleRate,
        /// PCM format at the LDAC encoder input
        #[arg(long, value_enum, default_value = "float32")]
        bit_depth: BitDepth,
        /// Fixed LDAC bitrate in kbps, auto, auto:<min-kbps>, or auto-max:<max-kbps>
        #[arg(long, value_name = "kbps|auto[:min]|auto-max:<max>", default_value = "auto")]
        bitrate: BitrateArg,
        /// LDAC channel mode
        #[arg(long, value_enum, default_value = "stereo")]
        channel_mode: ChannelMode,
        /// Headphone crossfeed mode
        #[arg(long, value_enum, default_value = "off")]
        crossfeed: CrossfeedMode,
        /// Follow capture source sample rate changes automatically
        #[arg(long)]
        follow_rate: bool,
        /// Automatically route macOS default output to btpipe Output and restore on exit
        #[arg(long)]
        auto_output: bool,
        /// Reconnect automatically if the Bluetooth link drops
        #[arg(long)]
        reconnect: bool,
        /// Paired headset name or Bluetooth address
        headset: String,
    },
}

#[derive(Args)]
struct BluetoothArgs {
    /// Use the Classic Bluetooth XPC backend
    #[arg(long)]
    xpc: bool,
    /// Let the CLI release the headset's system connection
    #[arg(long, requires = "xpc")]
    takeover: bool,
}

impl BluetoothArgs {
    fn backend(self) -> Backend {
        if self.xpc {
            Backend::ClassicXpc {
                takeover: self.takeover,
            }
        } else {
            Backend::Public
        }
    }
}

pub(crate) fn run() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command.unwrap_or(Command::Tui) {
        Command::Tui => tui::run(),
        command => {
            let logs = logging::Logs::start();
            let result = if cli.tui_events {
                protocol::report(|report| execute(command, true, report))
            } else {
                let mut waiting = false;
                execute(command, false, &mut |event| {
                    print_event(event, &mut waiting)
                })
            };
            logs.finish();
            result
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("btpipe: {error}");
            ExitCode::FAILURE
        }
    }
}

fn execute(command: Command, tui_worker: bool, report: &mut dyn FnMut(Event)) -> io::Result<()> {
    match command {
        Command::List => {
            let devices = bluetooth::paired_devices()?;
            if devices.is_empty() {
                println!("No paired Bluetooth devices.");
            }
            for device in devices {
                println!("{}\t{}", device.address, device.name);
            }
        }
        Command::Probe { bluetooth, headset } => {
            let device = bluetooth::paired_device(&headset)?;
            let mut session = Session::connect(&device, bluetooth.backend())?;
            let sinks = session.sinks()?;
            report(Event::Probe {
                device: device.name,
                sinks,
            });
        }
        Command::Test { bluetooth, headset } => {
            playback::play_test_tone(&headset, bluetooth.backend(), tui_worker, &mut |event| {
                report(Event::Playback(event));
            })?;
        }
        Command::Stream {
            bluetooth,
            input,
            sample_rate,
            bit_depth,
            bitrate,
            channel_mode,
            crossfeed,
            follow_rate,
            auto_output,
            reconnect,
            headset,
        } => {
            let bitrate = bitrate.for_rate(sample_rate).map_err(io::Error::other)?;
            playback::stream_system_audio(
                &headset,
                bluetooth.backend(),
                input,
                StreamOptions {
                    config: StreamConfig {
                        sample_rate,
                        bit_depth,
                        bitrate,
                        channel_mode,
                        crossfeed,
                    },
                    follow_rate,
                    auto_output,
                    reconnect,
                    telemetry: tui_worker,
                },
                &protocol::controls(tui_worker)?,
                &mut |event| report(Event::Playback(event)),
            )?;
        }
        Command::Tui => unreachable!("the TUI owns its terminal and event loop"),
    }
    Ok(())
}

fn bitrate_choices(rate: SampleRate) -> String {
    Bitrate::presets()
        .map(|bitrate| bitrate.kbps_at(rate).to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Clone, Copy)]
enum BitrateArg {
    Auto,
    AutoMin(u32),
    AutoMax(u32),
    Fixed(u32),
}

impl FromStr for BitrateArg {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value == "auto" {
            return Ok(Self::Auto);
        }
        if let Some(floor) = value.strip_prefix("auto:")
            && let Ok(kbps) = floor.parse()
            && SampleRate::OPTIONS
                .into_iter()
                .any(|rate| Self::AutoMin(kbps).for_rate(rate).is_ok())
        {
            return Ok(Self::AutoMin(kbps));
        }
        if let Some(ceiling) = value.strip_prefix("auto-max:")
            && let Ok(kbps) = ceiling.parse()
            && SampleRate::OPTIONS
                .into_iter()
                .any(|rate| Self::AutoMax(kbps).for_rate(rate).is_ok())
        {
            return Ok(Self::AutoMax(kbps));
        }
        if let Ok(kbps) = value.parse()
            && SampleRate::OPTIONS
                .into_iter()
                .any(|rate| Self::Fixed(kbps).for_rate(rate).is_ok())
        {
            return Ok(Self::Fixed(kbps));
        }
        Err(format!("unsupported LDAC bitrate {value:?}"))
    }
}

impl BitrateArg {
    fn for_rate(self, rate: SampleRate) -> Result<BitrateMode, String> {
        match self {
            Self::Auto => Ok(BitrateMode::Auto),
            Self::AutoMin(kbps) => [Bitrate::Q0, Bitrate::SQ]
                .into_iter()
                .find(|bitrate| bitrate.kbps_at(rate) == kbps)
                .map(BitrateMode::AutoMin)
                .ok_or_else(|| {
                    format!(
                        "unsupported ABR floor {kbps} kbps at {} Hz; choose {} or {}",
                        rate.hz(),
                        Bitrate::Q0.kbps_at(rate),
                        Bitrate::SQ.kbps_at(rate)
                    )
                }),
            Self::AutoMax(kbps) => [Bitrate::MQ, Bitrate::SQ, Bitrate::HQ]
                .into_iter()
                .find(|bitrate| bitrate.kbps_at(rate) == kbps)
                .map(|ceiling| {
                    if ceiling == Bitrate::HQ {
                        BitrateMode::Auto
                    } else {
                        BitrateMode::AutoMax(ceiling)
                    }
                })
                .ok_or_else(|| {
                    format!(
                        "unsupported ABR ceiling {kbps} kbps at {} Hz; choose {}, {}, or {}",
                        rate.hz(),
                        Bitrate::MQ.kbps_at(rate),
                        Bitrate::SQ.kbps_at(rate),
                        Bitrate::HQ.kbps_at(rate),
                    )
                }),
            Self::Fixed(kbps) => Bitrate::presets()
                .find(|bitrate| bitrate.kbps_at(rate) == kbps)
                .map(BitrateMode::Fixed)
                .ok_or_else(|| {
                    format!(
                        "unsupported LDAC bitrate {kbps} kbps at {} Hz; choose {} kbps",
                        rate.hz(),
                        bitrate_choices(rate)
                    )
                }),
        }
    }
}

fn print_event(event: Event, waiting: &mut bool) {
    use playback::Event as Playback;

    match event {
        Event::Probe { device, sinks } => print_probe(&device, &sinks),
        Event::Playback(Playback::Configured {
            device,
            target_kbps,
            config,
            endpoint,
            media_mtu,
        }) => {
            let rate = match config.bitrate {
                BitrateMode::Auto => format!("auto (starting at {target_kbps} kbps)"),
                BitrateMode::AutoMin(floor) => format!(
                    "auto >= {} kbps (starting at {target_kbps} kbps)",
                    floor.kbps_at(config.sample_rate)
                ),
                BitrateMode::AutoMax(ceiling) => format!(
                    "auto <= {} kbps (starting at {target_kbps} kbps)",
                    ceiling.kbps_at(config.sample_rate)
                ),
                BitrateMode::Fixed(_) => format!("{target_kbps} kbps"),
            };
            println!(
                "{device}: LDAC {} Hz {}, {} PCM, {rate}; SEID {endpoint}, media MTU {media_mtu}",
                config.sample_rate.hz(),
                config.channel_mode.label(),
                config.bit_depth.label()
            );
        }
        Event::Playback(Playback::Reconnecting { reason, retry_in }) => {
            eprintln!(
                "Reconnecting in {}s ({reason}). Press Ctrl-C to stop.",
                retry_in.as_secs()
            );
        }
        Event::Playback(Playback::StartingTap) => {
            eprintln!("Starting Process Tap. Allow System Audio Recording if macOS asks.");
        }
        Event::Playback(Playback::CaptureReady { input, .. }) => match input {
            Input::Tap => println!("Streaming system audio. Press Ctrl-C to stop."),
            Input::Hal => println!(
                "Select btpipe Output in Sound settings or your player. Press Ctrl-C to stop."
            ),
        },
        Event::Playback(Playback::WaitingForAudio(_)) => {
            *waiting = true;
            println!("Waiting for audio.");
        }
        Event::Playback(Playback::Suspended) => {
            *waiting = true;
            println!("Suspended. Audio will resume automatically.");
        }
        Event::Playback(Playback::Progress { .. }) if *waiting => {
            *waiting = false;
            println!("Streaming system audio.");
        }
        Event::Playback(Playback::Closed { sent }) => println!(
            "LDAC stream closed after sending {:.2} seconds of audio",
            sent.as_secs_f64()
        ),
        _ => {}
    }
}

fn print_probe(device: &str, sinks: &[bluetooth::avdtp::Sink]) {
    if sinks.is_empty() {
        println!("{device}: no AVDTP audio sinks");
    }
    for sink in sinks {
        let codec = match sink.ldac {
            Some((rates, modes)) => {
                let rate_list = sink.ldac_rate_labels().join("/");
                let mode_list = sink.ldac_channel_modes().join(", ");
                if !rate_list.is_empty() && !mode_list.is_empty() {
                    format!(
                        "LDAC ({rate_list} kHz, {mode_list}; rate bits {rates:#04x}, channel bits {modes:#04x})"
                    )
                } else {
                    format!("LDAC advertised (rate bits {rates:#04x}, channel bits {modes:#04x})")
                }
            }
            None => "LDAC not advertised".into(),
        };
        let availability = if sink.busy { "in use" } else { "idle" };
        println!("{device}: SEID {} ({availability}): {codec}", sink.number());
    }
}

#[cfg(test)]
#[expect(
    clippy::unwrap_used,
    reason = "these argument fixtures must parse before checking their typed values"
)]
mod cli_tests {
    use super::*;
    use clap::error::ErrorKind;

    #[test]
    fn tui_worker_reuses_stream_arguments() {
        let cli = Cli::try_parse_from([
            "btpipe",
            "--tui-events",
            "stream",
            "--xpc",
            "--takeover",
            "--reconnect",
            "--input",
            "hal",
            "--bitrate",
            "auto",
            "--",
            "00-1A-7D-DA-71-13",
        ])
        .unwrap();
        assert!(cli.tui_events);
        assert!(
            matches!(cli.command, Some(Command::Stream { bluetooth: BluetoothArgs { xpc: true, takeover: true }, input: Input::Hal, bitrate: BitrateArg::Auto, reconnect: true, headset, .. }) if headset == "00-1A-7D-DA-71-13")
        );
    }

    #[test]
    fn test_tone_accepts_a_paired_headset_and_bluetooth_flags() {
        let cli =
            Cli::try_parse_from(["btpipe", "test", "--xpc", "--takeover", "Headset"]).unwrap();
        let Some(Command::Test { bluetooth, headset }) = cli.command else {
            panic!("expected the headset test command");
        };
        assert_eq!(headset, "Headset");
        assert!(matches!(
            bluetooth.backend(),
            Backend::ClassicXpc { takeover: true }
        ));
    }

    #[test]
    fn defaults_to_public_backend_hal_and_abr() {
        let cli = Cli::try_parse_from(["btpipe", "stream", "Your headset"]).unwrap();
        let Some(Command::Stream {
            bluetooth,
            input: Input::Hal,
            bitrate: BitrateArg::Auto,
            reconnect: false,
            headset,
            ..
        }) = cli.command
        else {
            panic!("expected an adaptive HAL stream");
        };
        assert!(matches!(bluetooth.backend(), Backend::Public));
        assert_eq!(headset, "Your headset");
    }

    #[test]
    fn takeover_requires_xpc() {
        let Err(error) = Cli::try_parse_from(["btpipe", "stream", "--takeover", "Headset"])
        else {
            panic!("expected XPC to be required");
        };
        assert_eq!(error.kind(), ErrorKind::MissingRequiredArgument);
        assert!(error.to_string().contains("--xpc"));

        let cli =
            Cli::try_parse_from(["btpipe", "stream", "--xpc", "--takeover", "Headset"]).unwrap();
        let Some(Command::Stream {
            bluetooth,
            input: Input::Hal,
            bitrate: BitrateArg::Auto,
            ..
        }) = cli.command
        else {
            panic!("expected an adaptive HAL stream");
        };
        assert!(matches!(
            bluetooth.backend(),
            Backend::ClassicXpc { takeover: true }
        ));
    }

    #[test]
    fn stream_accepts_tap_and_supported_fixed_bitrates() {
        let cli = Cli::try_parse_from([
            "btpipe",
            "stream",
            "--input",
            "tap",
            "--bitrate",
            "330",
            "Headset",
        ])
        .unwrap();
        let Some(Command::Stream {
            input: Input::Tap,
            bitrate: BitrateArg::Fixed(bitrate),
            ..
        }) = cli.command
        else {
            panic!("expected a fixed-bitrate Process Tap stream");
        };
        assert_eq!(bitrate, 330);

        let Err(error) = Cli::try_parse_from(["btpipe", "stream", "--bitrate", "100", "Headset"])
        else {
            panic!("expected an unsupported bitrate to be rejected");
        };
        assert_eq!(error.kind(), ErrorKind::ValueValidation);
    }

    #[test]
    fn stream_accepts_auto_max_tiers_and_normalizes_hq_to_auto() {
        for (raw, rate, expected) in [
            ("auto-max:330", SampleRate::Hz48000, BitrateMode::AutoMax(Bitrate::MQ)),
            ("auto-max:660", SampleRate::Hz48000, BitrateMode::AutoMax(Bitrate::SQ)),
            ("auto-max:990", SampleRate::Hz48000, BitrateMode::Auto),
            ("auto-max:606", SampleRate::Hz44100, BitrateMode::AutoMax(Bitrate::SQ)),
        ] {
            let cli = Cli::try_parse_from(["btpipe", "stream", "--bitrate", raw, "Headset"])
                .unwrap();
            let Some(Command::Stream { bitrate, .. }) = cli.command else {
                panic!("expected stream command");
            };
            assert_eq!(bitrate.for_rate(rate).unwrap(), expected);
        }
    }
}
