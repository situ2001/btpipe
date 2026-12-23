use crate::{
    audio::{
        dsp::CrossfeedMode,
        encoder::ldac::{BitDepth, Bitrate, BitrateMode, ChannelMode},
        pcm::SampleRate,
    },
    playback::StreamConfig,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Deserialize, Serialize)]
#[serde(tag = "version")]
enum StoredProfile {
    V1(DeviceProfile),
}

#[derive(Deserialize, Serialize)]
struct DeviceProfile {
    sample_rate: SampleRate,
    bit_depth: BitDepth,
    bitrate: BitrateMode,
    #[serde(default)]
    channel_mode: ChannelMode,
    #[serde(default)]
    crossfeed: CrossfeedMode,
}

impl From<StreamConfig> for DeviceProfile {
    fn from(config: StreamConfig) -> Self {
        Self {
            sample_rate: config.sample_rate,
            bit_depth: config.bit_depth,
            bitrate: config.bitrate,
            channel_mode: config.channel_mode,
            crossfeed: config.crossfeed,
        }
    }
}

impl From<DeviceProfile> for StreamConfig {
    fn from(profile: DeviceProfile) -> Self {
        Self {
            sample_rate: profile.sample_rate,
            bit_depth: profile.bit_depth,
            bitrate: profile.bitrate,
            channel_mode: profile.channel_mode,
            crossfeed: profile.crossfeed,
        }
    }
}

fn decode_profile(mut value: serde_json::Value) -> Option<DeviceProfile> {
    if value.get("version").is_some() {
        return match serde_json::from_value(value).ok()? {
            StoredProfile::V1(profile) => Some(profile),
        };
    }

    // Unversioned profiles could contain ABR floors and retired fixed presets.
    if value["bitrate"].get("AutoMin").is_some()
        || value["bitrate"]["Fixed"]
            .as_u64()
            .is_some_and(|kbps| kbps < u64::from(Bitrate::MQ.kbps()))
    {
        value["bitrate"] = serde_json::json!(BitrateMode::Auto);
    }
    let mut profile: DeviceProfile = serde_json::from_value(value).ok()?;
    if !BitrateMode::choices().any(|mode| mode == profile.bitrate) {
        profile.bitrate = BitrateMode::Auto;
    }
    Some(profile)
}

pub(super) fn decode_profiles(raw: &str) -> HashMap<String, StreamConfig> {
    let Ok(profiles) = serde_json::from_str::<HashMap<String, serde_json::Value>>(raw) else {
        return HashMap::new();
    };
    profiles
        .into_iter()
        .filter_map(|(address, value)| Some((address, decode_profile(value)?.into())))
        .collect()
}

pub(super) fn encode_profiles(profiles: &HashMap<String, StreamConfig>) -> Option<String> {
    let stored: HashMap<_, _> = profiles
        .iter()
        .map(|(address, &config)| (address, StoredProfile::V1(config.into())))
        .collect();
    serde_json::to_string(&stored).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_retired_bitrates_per_device() {
        let profiles = decode_profiles(
            r#"{
            "AA": {"sample_rate":"Hz96000","bit_depth":"S24","bitrate":{"AutoMin":660},
                   "channel_mode":"DualChannel","crossfeed":"Bs2b"},
            "BB": {"sample_rate":"Hz48000","bit_depth":"S16","bitrate":{"Fixed":492}},
            "CC": {"sample_rate":"Hz44100","bit_depth":"Float32","bitrate":{"Fixed":660}},
            "DD": {"sample_rate":"Hz48000","bit_depth":"S16","bitrate":{"AutoMax":330}},
            "EE": {"sample_rate":"Hz48000","bit_depth":"S16","bitrate":{"AutoMax":990}},
            "FF": {"sample_rate":"Hz48000","bit_depth":"S16","bitrate":{"Fixed":282}}
        }"#,
        );
        assert_eq!(
            profiles["AA"],
            StreamConfig {
                sample_rate: SampleRate::Hz96000,
                bit_depth: BitDepth::S24,
                bitrate: BitrateMode::Auto,
                channel_mode: ChannelMode::DualChannel,
                crossfeed: CrossfeedMode::Bs2b,
            }
        );
        assert_eq!(profiles["BB"].bitrate, BitrateMode::Auto);
        assert_eq!(profiles["BB"].bit_depth, BitDepth::S16);
        assert_eq!(profiles["DD"].bitrate, BitrateMode::Fixed(Bitrate::MQ));
        assert_eq!(profiles["EE"].bitrate, BitrateMode::Auto);
        assert_eq!(profiles["FF"].bit_depth, BitDepth::S16);
        assert_eq!(profiles["CC"].bitrate, BitrateMode::Fixed(Bitrate::SQ));
    }

    #[test]
    fn device_profiles_round_trip_per_normalized_address() -> serde_json::Result<()> {
        let mut profiles = HashMap::new();
        let high_res = StreamConfig {
            sample_rate: SampleRate::Hz96000,
            bit_depth: BitDepth::Float32,
            bitrate: BitrateMode::Fixed(Bitrate::from_kbps(990).unwrap_or(Bitrate::DEFAULT)),
            channel_mode: ChannelMode::DualChannel,
            crossfeed: CrossfeedMode::Bs2b,
        };
        let compact = StreamConfig {
            sample_rate: SampleRate::Hz44100,
            bit_depth: BitDepth::S24,
            bitrate: BitrateMode::AutoSq,
            ..StreamConfig::default()
        };
        profiles.insert("AA-BB-CC-DD-EE-01".to_owned(), high_res);
        profiles.insert("AA-BB-CC-DD-EE-02".to_owned(), compact);

        let Some(json) = encode_profiles(&profiles) else {
            panic!("profiles should serialize to JSON");
        };
        let stored: serde_json::Value = serde_json::from_str(&json)?;
        assert_eq!(stored["AA-BB-CC-DD-EE-02"]["version"], "V1");
        assert_eq!(decode_profiles(&json), profiles);
        assert!(decode_profiles("not json").is_empty());
        Ok(())
    }
}
