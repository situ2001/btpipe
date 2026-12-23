use super::telemetry::{LevelReading, TrendSample};
use crate::audio::{
    capture::Input,
    dsp::CrossfeedMode,
    encoder::ldac::{BitDepth, BitrateMode, ChannelMode},
    pcm::SampleRate,
};
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct StreamConfig {
    pub sample_rate: SampleRate,
    pub bit_depth: BitDepth,
    pub bitrate: BitrateMode,
    #[serde(default)]
    pub channel_mode: ChannelMode,
    #[serde(default)]
    pub crossfeed: CrossfeedMode,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct StreamOptions {
    pub config: StreamConfig,
    pub follow_rate: bool,
    pub auto_output: bool,
    pub reconnect: bool,
    pub output: OutputOptions,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct OutputOptions {
    pub telemetry: bool,
    pub pause_awdl: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) enum VolumeState {
    Hardware { level: u8 },
    Software,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
pub(crate) enum Control {
    Configure(StreamConfig),
    PauseAwdl(bool),
}

#[derive(Deserialize, Serialize)]
pub(crate) enum Event {
    AwdlUnavailable,
    Connecting,
    Reconnecting {
        reason: String,
        retry_in: Duration,
    },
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
    Suspended,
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
