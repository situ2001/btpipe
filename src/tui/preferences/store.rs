use super::profile::{decode_profiles, encode_profiles};
use crate::playback::StreamConfig;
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

pub(super) struct Store(objc2::rc::Retained<NSUserDefaults>);

impl Store {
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

#[cfg(test)]
mod tests {
    use super::super::{Preferences, Slider};
    use super::*;
    use crate::audio::{encoder::ldac::BitrateMode, pcm::SampleRate};
    use objc2_foundation::NSUUID;

    #[test]
    fn preferences_restore_each_device_without_changing_the_session_default() -> io::Result<()> {
        let suite = NSString::from_str(&format!("{SUITE}.test.{}", NSUUID::UUID().UUIDString()));
        let mut settings = Preferences::load(Store::open_suite(&suite)?);
        let high_res = StreamConfig {
            sample_rate: SampleRate::Hz96000,
            ..StreamConfig::default()
        };
        settings.apply_stream(high_res, Some("AA".into()));
        settings.apply_stream(StreamConfig::default(), Some("BB".into()));
        let draft = StreamConfig {
            bitrate: BitrateMode::Auto,
            ..StreamConfig::default()
        };
        settings.adjust(Some("AA".into()), Slider::Bitrate, draft);
        let restored = Preferences::load(Store::open_suite(&suite)?);
        assert_eq!(
            restored.stream_for(Some("AA")),
            StreamConfig {
                bitrate: BitrateMode::Auto,
                ..high_res
            }
        );
        assert_eq!(restored.stream_for(Some("BB")), StreamConfig::default());
        assert_eq!(restored.stream_for(Some("CC")).bitrate, BitrateMode::AutoSq);
        settings.store.0.removePersistentDomainForName(&suite);
        Ok(())
    }

    #[test]
    fn pause_awdl_defaults_off_and_round_trips() -> io::Result<()> {
        let suite = NSString::from_str(&format!("{SUITE}.test.{}", NSUUID::UUID().UUIDString()));
        let preferences = Store::open_suite(&suite)?;
        assert!(!preferences.pause_awdl());
        preferences.set_pause_awdl(true);
        assert!(Store::open_suite(&suite)?.pause_awdl());
        preferences.set_pause_awdl(false);
        assert!(!Store::open_suite(&suite)?.pause_awdl());
        preferences.0.removePersistentDomainForName(&suite);
        Ok(())
    }
}
