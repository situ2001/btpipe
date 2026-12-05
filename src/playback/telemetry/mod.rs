mod meter;
mod spectrum;
mod stream_trends;

pub(in crate::playback) use meter::LevelMeter;
pub(crate) use meter::LevelReading;
pub(crate) use spectrum::{AUDIBLE_HI_RES_SPLIT, SPECTRUM_BANDS};
pub(in crate::playback) use stream_trends::StreamTrends;
pub(crate) use stream_trends::TrendSample;

pub(crate) const FLOOR_DB: f32 = -60.0;
