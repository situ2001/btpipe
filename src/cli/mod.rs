mod instance;
mod logging;

use crate::{
    audio::{
        capture::Input,
        dsp::CrossfeedMode,
        encoder::ldac::{BitDepth, Bitrate, BitrateMode, ChannelMode},
        pcm::SampleRate,
    },
    bluetooth::{self, avdtp::Session},
    playback::{self, OutputOptions, StreamConfig, StreamOptions},
    tui::{
        self,
        protocol::{self, Event},
    },
    workarounds::awdl,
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
    #[command(hide = true)]
    AwdlDaemon,
    #[command(hide = true)]
    ClassicChannel {
        address: String,
        psm: u16,
        #[arg(long)]
        takeover: bool,
    },
    /// List paired Bluetooth Classic devices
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
        /// Pause AWDL and NAN during playback (requires the AWDL helper)
        #[arg(long)]
        pause_awdl: bool,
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
        /// Fixed LDAC bitrate in kbps, auto, or auto-max:<max-kbps>. Defaults to adaptive SQ (660 kbps at 48/96 kHz, 606 at 44.1/88.2 kHz).
        #[arg(long, value_name = "kbps|auto|auto-max:<max>")]
        bitrate: Option<BitrateArg>,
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
        /// Pause AWDL and NAN during playback (requires the AWDL helper)
        #[arg(long)]
        pause_awdl: bool,
        /// Paired headset name or Bluetooth address
        headset: String,
    },
}

#[derive(Args)]
struct BluetoothArgs {
    /// Release the system connection first. This can interrupt calls and other profiles
    #[arg(long)]
    takeover: bool,
}

impl Cli {
    fn instance_label(&self) -> Option<&'static str> {
        if self.tui_events {
            return None;
        }
        match &self.command {
            None | Some(Command::Tui) => Some("tui"),
            Some(Command::Stream { .. }) => Some("stream"),
            Some(Command::Test { .. }) => Some("test"),
            Some(Command::Probe { .. }) => Some("probe"),
            Some(Command::AwdlDaemon | Command::ClassicChannel { .. } | Command::List) => None,
        }
    }
}

pub(crate) fn run() -> ExitCode {
    match dispatch(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("btpipe: {error}");
            ExitCode::FAILURE
        }
    }
}

fn dispatch(cli: Cli) -> io::Result<()> {
    let _instance = cli.instance_label().map(instance::acquire).transpose()?;
    match cli.command.unwrap_or(Command::Tui) {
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
    }
}

fn execute(command: Command, tui_worker: bool, report: &mut dyn FnMut(Event)) -> io::Result<()> {
    let controls = protocol::controls(tui_worker)?;
    match command {
        Command::AwdlDaemon => awdl::run_daemon()?,
        Command::ClassicChannel {
            address,
            psm,
            takeover,
        } => bluetooth::run_channel_owner(&address, psm, takeover)?,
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
            let mut session = Session::connect(&device, bluetooth.takeover)?;
            let sinks = session.sinks()?;
            report(Event::Probe {
                device: device.name,
                sinks,
            });
        }
        Command::Test {
            bluetooth,
            pause_awdl,
            headset,
        } => {
            playback::play_test_tone(
                &headset,
                bluetooth.takeover,
                OutputOptions {
                    telemetry: tui_worker,
                    pause_awdl,
                },
                &mut |event| report(Event::Playback(event)),
            )?;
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
            pause_awdl,
            headset,
        } => {
            let bitrate = bitrate
                .map(|arg| arg.for_rate(sample_rate))
                .transpose()
                .map_err(io::Error::other)?
                .unwrap_or_default();
            playback::stream_system_audio(
                &headset,
                bluetooth.takeover,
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
                    output: OutputOptions {
                        telemetry: tui_worker,
                        pause_awdl,
                    },
                },
                &controls,
                &mut |event| report(Event::Playback(event)),
            )?;
        }
        Command::Tui => unreachable!("handled before logging"),
    }
    Ok(())
}

fn bitrate_choices(rate: SampleRate) -> String {
    Bitrate::TIERS
        .into_iter()
        .map(|bitrate| bitrate.kbps_at(rate).to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Clone, Copy)]
enum BitrateArg {
    Auto,
    AutoMax(u32),
    Fixed(u32),
}

impl FromStr for BitrateArg {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value == "auto" {
            return Ok(Self::Auto);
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
            Self::AutoMax(kbps) => BitrateMode::ADAPTIVE
                .into_iter()
                .find(|mode| mode.ceiling().kbps_at(rate) == kbps)
                .ok_or_else(|| {
                    let choices = BitrateMode::ADAPTIVE
                        .map(|mode| mode.ceiling().kbps_at(rate).to_string())
                        .join(", ");
                    format!(
                        "unsupported ABR ceiling {kbps} kbps at {} Hz; choose {choices} kbps",
                        rate.hz()
                    )
                }),
            Self::Fixed(kbps) => Bitrate::TIERS
                .into_iter()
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
                BitrateMode::AutoSq => format!(
                    "auto <= {} kbps (starting at {target_kbps} kbps)",
                    config.bitrate.ceiling().kbps_at(config.sample_rate)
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
        Event::Playback(Playback::AwdlUnavailable) => {
            eprintln!("AWDL helper unavailable. Continuing without Pause AWDL.");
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
    fn only_standalone_session_commands_lock_the_instance() -> Result<(), clap::Error> {
        for (args, label) in [
            ("btpipe", Some("tui")),
            ("btpipe tui", Some("tui")),
            ("btpipe stream Headset", Some("stream")),
            ("btpipe test Headset", Some("test")),
            ("btpipe probe Headset", Some("probe")),
            ("btpipe awdl-daemon", None),
            ("btpipe classic-channel 00:11:22:33:44:55 25", None),
            ("btpipe list", None),
        ] {
            let cli = Cli::try_parse_from(args.split_whitespace())?;
            assert_eq!(cli.instance_label(), label, "{args}");
            let worker = Cli::try_parse_from(args.split_whitespace().chain(["--tui-events"]))?;
            assert_eq!(worker.instance_label(), None, "{args} --tui-events");
        }
        Ok(())
    }

    #[test]
    fn tui_worker_reuses_stream_arguments() {
        let cli = Cli::try_parse_from([
            "btpipe",
            "--tui-events",
            "stream",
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
            matches!(cli.command, Some(Command::Stream { bluetooth: BluetoothArgs { takeover: true }, input: Input::Hal, bitrate: Some(BitrateArg::Auto), reconnect: true, headset, .. }) if headset == "00-1A-7D-DA-71-13")
        );
    }

    #[test]
    fn test_tone_accepts_a_paired_headset_and_bluetooth_flags() {
        let cli = Cli::try_parse_from(["btpipe", "test", "--takeover", "Headset"]).unwrap();
        let Some(Command::Test {
            bluetooth,
            headset,
            pause_awdl: false,
        }) = cli.command
        else {
            panic!("expected the headset test command");
        };
        assert_eq!(headset, "Headset");
        assert!(bluetooth.takeover);
    }

    #[test]
    fn defaults_to_hal_and_abr_without_takeover() {
        let cli = Cli::try_parse_from(["btpipe", "stream", "Your headset"]).unwrap();
        let Some(Command::Stream {
            bluetooth,
            input: Input::Hal,
            bitrate: None,
            reconnect: false,
            pause_awdl: false,
            headset,
            ..
        }) = cli.command
        else {
            panic!("expected an adaptive HAL stream");
        };
        assert_eq!(BitrateMode::default(), BitrateMode::AutoSq);
        assert!(!bluetooth.takeover);
        assert_eq!(headset, "Your headset");
    }

    #[test]
    fn awdl_suppression_is_opt_in_for_streams_and_test_tones() -> Result<(), clap::Error> {
        for command in ["stream", "test"] {
            let cli = Cli::try_parse_from(["btpipe", command, "--pause-awdl", "Headset"])?;
            assert!(matches!(
                cli.command,
                Some(
                    Command::Test {
                        pause_awdl: true,
                        ..
                    } | Command::Stream {
                        pause_awdl: true,
                        ..
                    }
                )
            ));
        }
        Ok(())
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
            bitrate: Some(BitrateArg::Fixed(bitrate)),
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
        for raw in ["auto-max:330", "auto-max:303"] {
            assert!(raw.parse::<BitrateArg>().is_err());
        }
        for (raw, rate, expected) in [
            ("auto-max:660", SampleRate::Hz48000, BitrateMode::AutoSq),
            ("auto-max:990", SampleRate::Hz48000, BitrateMode::Auto),
            ("auto-max:606", SampleRate::Hz44100, BitrateMode::AutoSq),
        ] {
            let cli =
                Cli::try_parse_from(["btpipe", "stream", "--bitrate", raw, "Headset"]).unwrap();
            let Some(Command::Stream {
                bitrate: Some(bitrate),
                ..
            }) = cli.command
            else {
                panic!("expected stream command");
            };
            assert_eq!(bitrate.for_rate(rate).unwrap(), expected);
        }
    }
}
