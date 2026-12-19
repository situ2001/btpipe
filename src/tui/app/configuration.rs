use super::{App, Focus, Phase};
use crate::{
    audio::{encoder::ldac::ChannelMode, pcm::SampleRate},
    bluetooth::Device,
    playback::StreamConfig,
    tui::{process::Operation, settings::SettingsEditor},
};

impl App {
    pub(super) fn settings_editor_mut(&mut self) -> &mut SettingsEditor {
        let Some(editor) = &mut self.settings_editor else {
            unreachable!("settings navigation requires an open editor");
        };
        editor
    }

    pub(super) fn can_edit_settings(&self) -> bool {
        let supported = !self.resolved_stream_settings().1.is_empty();
        match &self.active {
            Some(active) => {
                active.operation == Operation::Stream
                    && !active.applying_settings
                    && matches!(
                        active.phase(),
                        Phase::Sending | Phase::WaitingForAudio(_) | Phase::Suspended
                    )
                    && supported
            }
            None => self.devices.selected().is_some() && supported,
        }
    }

    pub(super) fn resolved_stream_settings(
        &self,
    ) -> (StreamConfig, Vec<SampleRate>, Vec<ChannelMode>) {
        if let Some(active) = &self.active
            && active.operation != Operation::Probe
        {
            let rates = if active.rates.is_empty() {
                vec![active.options.stream.sample_rate]
            } else {
                active.rates.clone()
            };
            let modes = if active.channel_modes.is_empty() {
                vec![active.options.stream.channel_mode]
            } else {
                active.channel_modes.clone()
            };
            return (active.options.stream, rates, modes);
        }
        let (rates, modes) = match self.probe_result() {
            Some(sinks) => {
                let rates = SampleRate::OPTIONS
                    .into_iter()
                    .filter(|&rate| sinks.iter().any(|sink| sink.supports_stereo(rate)))
                    .collect();
                let modes: Vec<ChannelMode> = ChannelMode::OPTIONS
                    .into_iter()
                    .filter(|&mode| sinks.iter().any(|sink| sink.supports_mode(mode)))
                    .collect();
                (
                    rates,
                    if modes.is_empty() {
                        vec![ChannelMode::Stereo]
                    } else {
                        modes
                    },
                )
            }
            None => (SampleRate::OPTIONS.to_vec(), ChannelMode::OPTIONS.to_vec()),
        };
        let mut config = self
            .devices
            .selected()
            .and_then(|device| {
                self.device_profiles
                    .get(&device.normalized_address())
                    .copied()
            })
            .unwrap_or(self.settings.stream);
        if !rates.is_empty() && !rates.contains(&config.sample_rate) {
            config.sample_rate = if rates.contains(&SampleRate::Hz48000) {
                SampleRate::Hz48000
            } else {
                rates[0]
            };
        }
        if !modes.contains(&config.channel_mode) {
            config.channel_mode = modes[0];
        }
        (config, rates, modes)
    }

    pub(super) fn adjust_setting(&mut self, direction: isize) {
        let live = self.active.is_some();
        let editor = self.settings_editor_mut();
        editor.adjust(direction);
        if live {
            return;
        }
        let slider = editor.focus;
        let draft = editor.draft;
        slider.copy_value(draft, &mut self.settings.stream);
        let Some(address) = self.devices.selected().map(Device::normalized_address) else {
            return;
        };
        let profile = self
            .device_profiles
            .entry(address)
            .or_insert(self.settings.stream);
        slider.copy_value(draft, profile);
        self.preferences.save_device_profiles(&self.device_profiles);
    }

    pub(in crate::tui) fn settings_preview(&self) -> SettingsEditor {
        let (config, rates, modes) = self.resolved_stream_settings();
        let rates = if rates.is_empty() {
            vec![config.sample_rate]
        } else {
            rates
        };
        SettingsEditor::new(config, rates, modes)
    }

    pub(super) fn open_settings(&mut self) {
        let (config, rates, modes) = self.resolved_stream_settings();
        if rates.is_empty() {
            self.notice = Some("No supported stereo LDAC sample rates.");
            return;
        }
        self.settings_editor = Some(SettingsEditor::new(config, rates, modes));
    }

    pub(super) fn apply_settings(&mut self) {
        let Some(settings) = self.settings_editor.take() else {
            return;
        };
        self.focus = Focus::Devices;
        let config = settings.draft;
        if let Some(active) = &mut self.active
            && config != active.options.stream
        {
            match active.configure(config) {
                Ok(()) => {
                    self.last_error = None;
                }
                Err(error) => self.last_error = Some(error.to_string()),
            }
        }
    }
}
