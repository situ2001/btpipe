use crate::{
    audio::{
        dsp::{CrossfeedMode, EqPreset},
        encoder::ldac::{BitDepth, Bitrate, BitrateMode, ChannelMode},
        pcm::SampleRate,
    },
    playback::StreamConfig,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Slider {
    Rate,
    Depth,
    Bitrate,
    Channel,
    Eq,
    Crossfeed,
}

impl Slider {
    pub(super) const OPTIONS: [Self; 6] = [
        Self::Rate,
        Self::Depth,
        Self::Bitrate,
        Self::Channel,
        Self::Eq,
        Self::Crossfeed,
    ];

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Rate => "Sample rate",
            Self::Depth => "Bit depth",
            Self::Bitrate => "Bitrate",
            Self::Channel => "Channel",
            Self::Eq => "EQ",
            Self::Crossfeed => "Crossfeed",
        }
    }
}

pub(super) struct SettingsEditor {
    pub(super) draft: StreamConfig,
    pub(super) focus: Slider,
    rates: Vec<SampleRate>,
    channel_modes: Vec<ChannelMode>,
}

fn bitrates() -> impl Iterator<Item = BitrateMode> {
    [
        BitrateMode::Auto,
        BitrateMode::AutoMin(Bitrate::Q0),
        BitrateMode::AutoMin(Bitrate::SQ),
    ]
    .into_iter()
    .chain(Bitrate::presets().rev().map(BitrateMode::Fixed))
}

fn position<T: PartialEq>(mut options: impl Iterator<Item = T>, current: &T) -> usize {
    let Some(index) = options.position(|value| &value == current) else {
        unreachable!("a slider value must be one of its choices");
    };
    index
}

fn step(index: usize, count: usize, direction: isize) -> usize {
    index.saturating_add_signed(direction).min(count - 1)
}

pub(super) fn format_rate(rate: SampleRate) -> String {
    format!("{} kHz", f64::from(rate.hz()) / 1000.0)
}

impl SettingsEditor {
    pub(super) fn new(
        mut draft: StreamConfig,
        rates: Vec<SampleRate>,
        channel_modes: Vec<ChannelMode>,
    ) -> Self {
        if !rates.contains(&draft.sample_rate) {
            draft.sample_rate = rates[0];
        }
        if !channel_modes.contains(&draft.channel_mode) {
            draft.channel_mode = channel_modes[0];
        }
        Self {
            draft,
            focus: Slider::Rate,
            rates,
            channel_modes,
        }
    }

    pub(super) fn focus(&mut self, direction: isize) {
        let index = position(Slider::OPTIONS.into_iter(), &self.focus);
        self.focus = Slider::OPTIONS[step(index, Slider::OPTIONS.len(), direction)];
    }

    pub(super) fn adjust(&mut self, direction: isize) {
        let (index, count) = self.position(self.focus);
        let index = step(index, count, direction);
        match self.focus {
            Slider::Rate => self.draft.sample_rate = self.rates[index],
            Slider::Depth => self.draft.bit_depth = BitDepth::OPTIONS[index],
            Slider::Bitrate => {
                let Some(mode) = bitrates().nth(index) else {
                    unreachable!("the bitrate slider index is in range");
                };
                self.draft.bitrate = mode;
            }
            Slider::Channel => self.draft.channel_mode = self.channel_modes[index],
            Slider::Eq => self.draft.eq = EqPreset::OPTIONS[index],
            Slider::Crossfeed => self.draft.crossfeed = CrossfeedMode::OPTIONS[index],
        }
    }

    pub(super) fn position(&self, slider: Slider) -> (usize, usize) {
        match slider {
            Slider::Rate => (
                position(self.rates.iter().copied(), &self.draft.sample_rate),
                self.rates.len(),
            ),
            Slider::Depth => (
                position(BitDepth::OPTIONS.into_iter(), &self.draft.bit_depth),
                BitDepth::OPTIONS.len(),
            ),
            Slider::Bitrate => {
                let modes = bitrates();
                (position(bitrates(), &self.draft.bitrate), modes.count())
            }
            Slider::Channel => (
                position(self.channel_modes.iter().copied(), &self.draft.channel_mode),
                self.channel_modes.len(),
            ),
            Slider::Eq => (
                position(EqPreset::OPTIONS.into_iter(), &self.draft.eq),
                EqPreset::OPTIONS.len(),
            ),
            Slider::Crossfeed => (
                position(CrossfeedMode::OPTIONS.into_iter(), &self.draft.crossfeed),
                CrossfeedMode::OPTIONS.len(),
            ),
        }
    }

    pub(super) fn value(&self, slider: Slider) -> String {
        match slider {
            Slider::Rate => format_rate(self.draft.sample_rate),
            Slider::Depth => self.draft.bit_depth.label().to_owned(),
            Slider::Bitrate => self.draft.bitrate.label(self.draft.sample_rate),
            Slider::Channel => self.draft.channel_mode.label().to_owned(),
            Slider::Eq => self.draft.eq.label().to_owned(),
            Slider::Crossfeed => self.draft.crossfeed.label().to_owned(),
        }
    }

    pub(super) fn choices(&self, slider: Slider) -> Vec<String> {
        match slider {
            Slider::Rate => self.rates.iter().map(|&rate| format_rate(rate)).collect(),
            Slider::Depth => BitDepth::OPTIONS
                .iter()
                .map(|depth| depth.label().to_owned())
                .collect(),
            Slider::Bitrate => bitrates()
                .map(|mode| mode.label(self.draft.sample_rate))
                .collect(),
            Slider::Channel => self
                .channel_modes
                .iter()
                .map(|mode| mode.label().to_owned())
                .collect(),
            Slider::Eq => EqPreset::OPTIONS
                .iter()
                .map(|preset| preset.label().to_owned())
                .collect(),
            Slider::Crossfeed => CrossfeedMode::OPTIONS
                .iter()
                .map(|mode| mode.label().to_owned())
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_unavailable_rates_and_keeps_the_selected_bitrate_preset() {
        let config = StreamConfig {
            bitrate: BitrateMode::Fixed(Bitrate::DEFAULT),
            ..StreamConfig::default()
        };
        let mut editor = SettingsEditor::new(
            config,
            vec![SampleRate::Hz44100, SampleRate::Hz48000],
            vec![ChannelMode::Stereo, ChannelMode::DualChannel],
        );
        editor.adjust(1);
        assert_eq!(editor.draft.sample_rate, SampleRate::Hz48000);
        editor.adjust(-1);
        assert_eq!(editor.value(Slider::Bitrate), "606 kbps");
        editor.focus(1);
        editor.adjust(-1);
        assert_eq!(editor.draft.bit_depth, BitDepth::S24);
        editor.focus(1);
        editor.adjust(1);
        assert_eq!(editor.value(Slider::Bitrate), "909 kbps");
        editor.focus(1);
        editor.adjust(1);
        assert_eq!(editor.draft.channel_mode, ChannelMode::DualChannel);
        editor.focus(1);
        editor.adjust(1);
        assert_eq!(editor.draft.eq, EqPreset::Wh1000xm5);
        editor.focus(1);
        editor.adjust(1);
        assert_eq!(editor.draft.crossfeed, CrossfeedMode::Bs2b);
    }
}
