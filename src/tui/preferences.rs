mod profile;
mod store;

use super::settings::Slider;
use crate::{audio::capture::Input, playback::StreamConfig};
use std::{collections::HashMap, io};
use store::Store;

pub(super) struct Preferences {
    store: Store,
    profiles: HashMap<String, StreamConfig>,
    stream: StreamConfig,
    pub(super) input: Input,
    pub(super) takeover: bool,
    last_takeover: Option<String>,
    follow_rate: bool,
    auto_output: bool,
    reconnect: bool,
    pause_awdl: bool,
}

impl Preferences {
    pub(super) fn open() -> io::Result<Self> {
        Ok(Self::load(Store::open()?))
    }

    fn load(store: Store) -> Self {
        Self {
            profiles: store.load_device_profiles(),
            stream: StreamConfig::default(),
            input: Input::Hal,
            takeover: true,
            last_takeover: store.last_takeover(),
            follow_rate: store.follow_source_rate(),
            auto_output: store.auto_output(),
            reconnect: store.auto_reconnect(),
            pause_awdl: store.pause_awdl(),
            store,
        }
    }

    pub(super) fn last_takeover(&self) -> Option<&str> {
        self.last_takeover.as_deref()
    }

    pub(super) fn remember_takeover(&mut self, address: String) {
        self.store.remember_takeover(&address);
        self.last_takeover = Some(address);
    }

    pub(super) fn stream_for(&self, address: Option<&str>) -> StreamConfig {
        address
            .and_then(|key| self.profiles.get(key))
            .copied()
            .unwrap_or(self.stream)
    }

    pub(super) fn adjust(&mut self, address: Option<String>, slider: Slider, draft: StreamConfig) {
        slider.copy_value(draft, &mut self.stream);
        if let Some(address) = address {
            let mut config = self.stream_for(Some(&address));
            slider.copy_value(draft, &mut config);
            self.save_profile(address, config);
        }
    }

    pub(super) fn apply_stream(&mut self, config: StreamConfig, address: Option<String>) {
        self.stream = config;
        if let Some(address) = address {
            self.save_profile(address, config);
        }
    }

    fn save_profile(&mut self, address: String, config: StreamConfig) {
        if self.profiles.insert(address, config) != Some(config) {
            self.store.save_device_profiles(&self.profiles);
        }
    }

    pub(super) fn auto_output(&self) -> bool {
        self.auto_output
    }

    pub(super) fn toggle_auto_output(&mut self) {
        self.auto_output = !self.auto_output;
        self.store.set_auto_output(self.auto_output);
    }

    pub(super) fn reconnect(&self) -> bool {
        self.reconnect
    }

    pub(super) fn toggle_reconnect(&mut self) {
        self.reconnect = !self.reconnect;
        self.store.set_auto_reconnect(self.reconnect);
    }

    pub(super) fn follow_rate(&self) -> bool {
        self.follow_rate
    }

    pub(super) fn toggle_follow_rate(&mut self) {
        self.follow_rate = !self.follow_rate;
        self.store.set_follow_source_rate(self.follow_rate);
    }

    pub(super) fn pause_awdl(&self) -> bool {
        self.pause_awdl
    }

    pub(super) fn set_pause_awdl(&mut self, enabled: bool) {
        self.pause_awdl = enabled;
        self.store.set_pause_awdl(enabled);
    }
}
