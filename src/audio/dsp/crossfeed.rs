use serde::{Deserialize, Serialize};
use std::f64::consts::TAU;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize, clap::ValueEnum)]
pub enum CrossfeedMode {
    #[default]
    #[value(name = "off")]
    Off,
    #[value(name = "bs2b")]
    Bs2b,
}

impl CrossfeedMode {
    pub const OPTIONS: [Self; 2] = [Self::Off, Self::Bs2b];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Bs2b => "BS2B",
        }
    }
}

/// Unity-mono complementary BS2B crossfeed (700 Hz cutoff, 4.5 dB low-frequency feed).
#[derive(Clone, Copy)]
pub(super) struct Crossfeed {
    input_gain: f64,
    pole: f64,
    lp_difference: f64,
}

impl Crossfeed {
    pub(super) fn from_mode(mode: CrossfeedMode, sample_rate: f64) -> Option<Self> {
        match mode {
            CrossfeedMode::Off => None,
            CrossfeedMode::Bs2b => Some(Self::bs2b(sample_rate)),
        }
    }

    fn bs2b(sample_rate: f64) -> Self {
        const CUTOFF_HZ: f64 = 700.0;
        const FEED_DB: f64 = 4.5;
        let ratio = 10_f64.powf(-FEED_DB / 20.0);
        let dc_cross = ratio / (1.0 + ratio);
        let pole = (-TAU * CUTOFF_HZ / sample_rate).exp();
        Self {
            input_gain: dc_cross * (1.0 - pole),
            pole,
            lp_difference: 0.0,
        }
    }

    pub(super) fn reset(&mut self) {
        self.lp_difference = 0.0;
    }

    pub(super) fn process(&mut self, frame: [f32; 2]) -> [f32; 2] {
        let [left, right] = frame.map(|sample| {
            if sample.is_finite() {
                f64::from(sample)
            } else {
                0.0
            }
        });
        self.lp_difference = self.input_gain * (left - right) + self.pole * self.lp_difference;
        [
            (left - self.lp_difference) as f32,
            (right + self.lp_difference) as f32,
        ]
    }
}
