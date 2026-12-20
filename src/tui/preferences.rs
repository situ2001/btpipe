use crate::{
    audio::encoder::ldac::{Bitrate, BitrateMode},
    playback::StreamConfig,
};
use objc2::AnyThread;
use objc2_foundation::{NSString, NSUserDefaults};
use std::{collections::HashMap, io};

const SUITE: &str = "dev.btpipe.tui";
const LAST_TAKEOVER: &str = "lastTakeoverAddress";
const DEVICE_PROFILES: &str = "deviceProfiles";
const FOLLOW_SOURCE_RATE: &str = "followSourceRate";
const AUTO_RECONNECT: &str = "autoReconnect";
const AUTO_OUTPUT_ROUTE: &str = "autoOutputRoute";
const PAUSE_AWDL: &str = "pauseAWDL";

pub(super) struct Preferences(objc2::rc::Retained<NSUserDefaults>);

impl Preferences {
    pub(super) fn open() -> io::Result<Self> {
        Self::open_suite(&NSString::from_str(SUITE))
    }

    fn open_suite(suite: &NSString) -> io::Result<Self> {
        NSUserDefaults::initWithSuiteName(NSUserDefaults::alloc(), Some(suite))
            .map(Self)
            .ok_or_else(|| io::Error::other("could not open btpipe preferences"))
    }

    pub(super) fn last_takeover(&self) -> Option<String> {
        self.0
            .stringForKey(&NSString::from_str(LAST_TAKEOVER))
            .map(|value| value.to_string())
    }

    pub(super) fn remember_takeover(&self, address: &str) {
        let address = NSString::from_str(address);
        // SAFETY: NSString is a supported property-list value for user preferences.
        unsafe {
            self.0
                .setObject_forKey(Some(&address), &NSString::from_str(LAST_TAKEOVER))
        };
    }

    pub(super) fn load_device_profiles(&self) -> HashMap<String, StreamConfig> {
        self.0
            .stringForKey(&NSString::from_str(DEVICE_PROFILES))
            .map(|value| decode_profiles(&value.to_string()))
            .unwrap_or_default()
    }

    pub(super) fn save_device_profiles(&self, profiles: &HashMap<String, StreamConfig>) {
        if let Some(encoded) = encode_profiles(profiles) {
            let value = NSString::from_str(&encoded);
            // SAFETY: NSString is a supported property-list value for user preferences.
            unsafe {
                self.0
                    .setObject_forKey(Some(&value), &NSString::from_str(DEVICE_PROFILES))
            };
        }
    }

    pub(super) fn follow_source_rate(&self) -> bool {
        self.0.boolForKey(&NSString::from_str(FOLLOW_SOURCE_RATE))
    }

    pub(super) fn set_follow_source_rate(&self, enabled: bool) {
        self.0
            .setBool_forKey(enabled, &NSString::from_str(FOLLOW_SOURCE_RATE));
    }

    pub(super) fn pause_awdl(&self) -> bool {
        self.0.boolForKey(&NSString::from_str(PAUSE_AWDL))
    }

    pub(super) fn set_pause_awdl(&self, enabled: bool) {
        self.0
            .setBool_forKey(enabled, &NSString::from_str(PAUSE_AWDL));
    }

    pub(super) fn auto_output(&self) -> bool {
        self.enabled_by_default(AUTO_OUTPUT_ROUTE)
    }

    pub(super) fn set_auto_output(&self, enabled: bool) {
        self.set_toggle(AUTO_OUTPUT_ROUTE, enabled);
    }

    pub(super) fn auto_reconnect(&self) -> bool {
        self.enabled_by_default(AUTO_RECONNECT)
    }

    pub(super) fn set_auto_reconnect(&self, enabled: bool) {
        self.set_toggle(AUTO_RECONNECT, enabled);
    }

    fn enabled_by_default(&self, key: &str) -> bool {
        self.0
            .stringForKey(&NSString::from_str(key))
            .is_none_or(|value| value.to_string() != "off")
    }

    fn set_toggle(&self, key: &str, enabled: bool) {
        let value = NSString::from_str(if enabled { "on" } else { "off" });
        // SAFETY: NSString is a supported property-list value for user preferences.
        unsafe {
            self.0
                .setObject_forKey(Some(&value), &NSString::from_str(key))
        };
    }
}

fn decode_profiles(raw: &str) -> HashMap<String, StreamConfig> {
    let Ok(profiles) = serde_json::from_str::<HashMap<String, serde_json::Value>>(raw) else {
        return HashMap::new();
    };
    profiles
        .into_iter()
        .filter_map(|(address, mut profile)| {
            // Keep other settings when migrating legacy ABR floors and retired presets.
            if profile["bitrate"].get("AutoMin").is_some()
                || profile["bitrate"]["Fixed"]
                    .as_u64()
                    .is_some_and(|kbps| kbps < u64::from(Bitrate::MQ.kbps()))
            {
                profile["bitrate"] = serde_json::json!(BitrateMode::Auto);
            }
            let mut config: StreamConfig = serde_json::from_value(profile).ok()?;
            if !BitrateMode::choices().any(|mode| mode == config.bitrate) {
                config.bitrate = BitrateMode::Auto;
            }
            Some((address, config))
        })
        .collect()
}

fn encode_profiles(profiles: &HashMap<String, StreamConfig>) -> Option<String> {
    serde_json::to_string(profiles).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{
        dsp::CrossfeedMode,
        encoder::ldac::{BitDepth, Bitrate, ChannelMode},
        pcm::SampleRate,
    };
    use objc2_foundation::NSUUID;

    #[test]
    fn pause_awdl_defaults_off_and_round_trips() -> io::Result<()> {
        let suite = NSString::from_str(&format!("{SUITE}.test.{}", NSUUID::UUID().UUIDString()));
        let preferences = Preferences::open_suite(&suite)?;
        assert!(!preferences.pause_awdl());
        preferences.set_pause_awdl(true);
        assert!(Preferences::open_suite(&suite)?.pause_awdl());
        preferences.set_pause_awdl(false);
        assert!(!Preferences::open_suite(&suite)?.pause_awdl());
        preferences.0.removePersistentDomainForName(&suite);
        Ok(())
    }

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
    fn device_profiles_round_trip_per_normalized_address() {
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
        assert_eq!(decode_profiles(&json), profiles);
        assert!(decode_profiles("not json").is_empty());
    }
}
