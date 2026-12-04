use super::encoder::{PcmBlock, SampleRate};
use serde::{Deserialize, Serialize};
use std::{f64::consts::TAU, fs, io, path::Path};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize, clap::ValueEnum)]
pub enum EqPreset {
    #[default]
    #[value(name = "off")]
    Off,
    #[value(name = "wh-1000xm5")]
    Wh1000xm5,
}

impl EqPreset {
    pub const OPTIONS: [Self; 2] = [Self::Off, Self::Wh1000xm5];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Wh1000xm5 => "WH-1000XM5",
        }
    }

    pub fn spec(self) -> Option<PeqSpec> {
        match self {
            Self::Off => None,
            Self::Wh1000xm5 => Some(wh1000xm5_harman_spec()),
        }
    }
}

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterKind {
    Peak,
    LowShelf,
    HighShelf,
    LowPass,
    HighPass,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PeqBand {
    pub kind: FilterKind,
    pub freq_hz: f64,
    pub gain_db: f64,
    pub q_factor: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PeqSpec {
    pub preamp_db: f64,
    pub bands: Vec<PeqBand>,
}

/// AutoEq / oratory1990 Harman Over-Ear 2018 correction for Sony WH-1000XM5 (ANC On).
pub fn wh1000xm5_harman_spec() -> PeqSpec {
    PeqSpec {
        preamp_db: -5.6,
        bands: vec![
            PeqBand {
                kind: FilterKind::Peak,
                freq_hz: 23.0,
                gain_db: 3.8,
                q_factor: 1.41,
            },
            PeqBand {
                kind: FilterKind::Peak,
                freq_hz: 111.0,
                gain_db: -4.4,
                q_factor: 0.58,
            },
            PeqBand {
                kind: FilterKind::Peak,
                freq_hz: 237.0,
                gain_db: 2.1,
                q_factor: 1.77,
            },
            PeqBand {
                kind: FilterKind::Peak,
                freq_hz: 1033.0,
                gain_db: -1.8,
                q_factor: 2.05,
            },
            PeqBand {
                kind: FilterKind::Peak,
                freq_hz: 2261.0,
                gain_db: 3.5,
                q_factor: 1.34,
            },
            PeqBand {
                kind: FilterKind::Peak,
                freq_hz: 3939.0,
                gain_db: -4.4,
                q_factor: 2.04,
            },
            PeqBand {
                kind: FilterKind::Peak,
                freq_hz: 6288.0,
                gain_db: 4.6,
                q_factor: 1.58,
            },
            PeqBand {
                kind: FilterKind::Peak,
                freq_hz: 7954.0,
                gain_db: -3.8,
                q_factor: 2.00,
            },
        ],
    }
}

pub fn load_autoeq_file(path: &Path) -> io::Result<PeqSpec> {
    let contents = fs::read_to_string(path)?;
    parse_autoeq(&contents).map_err(|message| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid AutoEQ file {}: {message}", path.display()),
        )
    })
}

/// Parses EqualizerAPO / AutoEq ParametricEQ text format:
/// `Preamp: -5.6 dB`
/// `Filter 1: ON PK Fc 111 Hz Gain -4.4 dB Q 0.58`
pub fn parse_autoeq(text: &str) -> Result<PeqSpec, String> {
    let mut preamp_db = 0.0;
    let mut bands = Vec::new();
    for (line_index, raw_line) in text.lines().enumerate() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = strip_prefix_ignore_ascii_case(line, "Preamp:") {
            let token = rest
                .split_whitespace()
                .next()
                .ok_or_else(|| format!("line {}: missing preamp value", line_index + 1))?;
            preamp_db = token
                .parse::<f64>()
                .map_err(|_| format!("line {}: invalid preamp '{token}'", line_index + 1))?;
            continue;
        }
        if let Some(rest) = strip_prefix_ignore_ascii_case(line, "Filter") {
            let Some((_, spec)) = rest.split_once(':') else {
                continue;
            };
            if let Some(band) = parse_filter_line(spec, line_index + 1)? {
                bands.push(band);
            }
        }
    }
    Ok(PeqSpec { preamp_db, bands })
}

fn strip_prefix_ignore_ascii_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

fn parse_filter_line(spec: &str, line_number: usize) -> Result<Option<PeqBand>, String> {
    let tokens: Vec<&str> = spec.split_whitespace().collect();
    if tokens.len() < 2 || tokens[0].eq_ignore_ascii_case("OFF") {
        return Ok(None);
    }
    if !tokens[0].eq_ignore_ascii_case("ON") {
        return Err(format!("line {line_number}: expected ON or OFF"));
    }
    let kind = match tokens[1].to_ascii_uppercase().as_str() {
        "PK" | "PEQ" => FilterKind::Peak,
        "LSC" | "LS" => FilterKind::LowShelf,
        "HSC" | "HS" => FilterKind::HighShelf,
        "LPQ" | "LP" => FilterKind::LowPass,
        "HPQ" | "HP" => FilterKind::HighPass,
        other => return Err(format!("line {line_number}: unsupported filter '{other}'")),
    };
    let mut freq_hz = None;
    let mut gain_db = 0.0;
    let mut q_factor = std::f64::consts::FRAC_1_SQRT_2;
    let mut index = 2;
    while index + 1 < tokens.len() {
        let key = tokens[index];
        let value = tokens[index + 1];
        if key.eq_ignore_ascii_case("Fc") {
            freq_hz = Some(parse_f64(value, line_number, "Fc")?);
            index += 2;
        } else if key.eq_ignore_ascii_case("Gain") {
            gain_db = parse_f64(value, line_number, "Gain")?;
            index += 2;
        } else if key.eq_ignore_ascii_case("Q") {
            q_factor = parse_f64(value, line_number, "Q")?;
            index += 2;
        } else {
            index += 1;
        }
    }
    let Some(freq_hz) = freq_hz else {
        return Err(format!("line {line_number}: missing Fc frequency"));
    };
    Ok(Some(PeqBand {
        kind,
        freq_hz,
        gain_db,
        q_factor,
    }))
}

fn parse_f64(token: &str, line_number: usize, field: &str) -> Result<f64, String> {
    let value = token
        .parse::<f64>()
        .map_err(|_| format!("line {line_number}: invalid {field} value '{token}'"))?;
    if !value.is_finite() {
        return Err(format!("line {line_number}: non-finite {field} value"));
    }
    Ok(value)
}

#[derive(Clone, Copy)]
struct Biquad {
    feed: [f64; 3],
    back: [f64; 2],
    state_first: [f64; 2],
    state_second: [f64; 2],
}

impl Biquad {
    fn from_band(band: PeqBand, sample_rate: f64) -> Self {
        if band.freq_hz <= 0.0
            || band.freq_hz >= sample_rate * 0.499
            || band.q_factor <= 0.0
            || !band.gain_db.is_finite()
        {
            return Self::identity();
        }
        let omega = TAU * band.freq_hz / sample_rate;
        let sin_omega = omega.sin();
        let cos_omega = omega.cos();
        let alpha = sin_omega / (2.0 * band.q_factor);
        let amp = 10_f64.powf(band.gain_db / 40.0);

        let (num, den) = match band.kind {
            FilterKind::Peak => (
                [1.0 + alpha * amp, -2.0 * cos_omega, 1.0 - alpha * amp],
                [1.0 + alpha / amp, -2.0 * cos_omega, 1.0 - alpha / amp],
            ),
            FilterKind::LowShelf => {
                let slope = 2.0 * amp.sqrt() * alpha;
                let plus = amp + 1.0;
                let minus = amp - 1.0;
                (
                    [
                        amp * (plus - minus * cos_omega + slope),
                        2.0 * amp * (minus - plus * cos_omega),
                        amp * (plus - minus * cos_omega - slope),
                    ],
                    [
                        plus + minus * cos_omega + slope,
                        -2.0 * (minus + plus * cos_omega),
                        plus + minus * cos_omega - slope,
                    ],
                )
            }
            FilterKind::HighShelf => {
                let slope = 2.0 * amp.sqrt() * alpha;
                let plus = amp + 1.0;
                let minus = amp - 1.0;
                (
                    [
                        amp * (plus + minus * cos_omega + slope),
                        -2.0 * amp * (minus + plus * cos_omega),
                        amp * (plus + minus * cos_omega - slope),
                    ],
                    [
                        plus - minus * cos_omega + slope,
                        2.0 * (minus - plus * cos_omega),
                        plus - minus * cos_omega - slope,
                    ],
                )
            }
            FilterKind::LowPass => (
                [(1.0 - cos_omega) * 0.5, 1.0 - cos_omega, (1.0 - cos_omega) * 0.5],
                [1.0 + alpha, -2.0 * cos_omega, 1.0 - alpha],
            ),
            FilterKind::HighPass => (
                [(1.0 + cos_omega) * 0.5, -(1.0 + cos_omega), (1.0 + cos_omega) * 0.5],
                [1.0 + alpha, -2.0 * cos_omega, 1.0 - alpha],
            ),
        };
        let norm = 1.0 / den[0];
        Self {
            feed: [num[0] * norm, num[1] * norm, num[2] * norm],
            back: [den[1] * norm, den[2] * norm],
            state_first: [0.0; 2],
            state_second: [0.0; 2],
        }
    }

    const fn identity() -> Self {
        Self {
            feed: [1.0, 0.0, 0.0],
            back: [0.0, 0.0],
            state_first: [0.0; 2],
            state_second: [0.0; 2],
        }
    }

    fn process_sample(&mut self, channel: usize, input: f64) -> f64 {
        let output = self.feed[0] * input + self.state_first[channel];
        self.state_first[channel] =
            self.feed[1] * input - self.back[0] * output + self.state_second[channel];
        self.state_second[channel] = self.feed[2] * input - self.back[1] * output;
        output
    }
}

/// Unity-mono complementary BS2B crossfeed (700 Hz cutoff, 4.5 dB low-frequency feed).
#[derive(Clone, Copy)]
struct Bs2bCrossfeed {
    input_gain: f64,
    pole: f64,
    lp_left: f64,
    lp_right: f64,
}

impl Bs2bCrossfeed {
    fn new(sample_rate: f64) -> Self {
        const CUTOFF_HZ: f64 = 700.0;
        const FEED_DB: f64 = 4.5;
        let ratio = 10_f64.powf(-FEED_DB / 20.0);
        let dc_cross = ratio / (1.0 + ratio);
        let pole = (-TAU * CUTOFF_HZ / sample_rate).exp();
        Self {
            input_gain: dc_cross * (1.0 - pole),
            pole,
            lp_left: 0.0,
            lp_right: 0.0,
        }
    }

    fn process(&mut self, left: f64, right: f64) -> (f64, f64) {
        self.lp_left = self.input_gain * left + self.pole * self.lp_left;
        self.lp_right = self.input_gain * right + self.pole * self.lp_right;
        (
            left - self.lp_left + self.lp_right,
            right - self.lp_right + self.lp_left,
        )
    }
}

pub struct DspProcessor {
    preamp_gain: f64,
    filters: Vec<Biquad>,
    crossfeed: Option<Bs2bCrossfeed>,
}

impl DspProcessor {
    pub fn new(sample_rate: SampleRate, eq: Option<&PeqSpec>, crossfeed: CrossfeedMode) -> Self {
        let rate = f64::from(sample_rate.hz());
        let (preamp_gain, filters) = match eq {
            Some(spec) => (
                10_f64.powf(spec.preamp_db / 20.0),
                spec.bands
                    .iter()
                    .map(|&band| Biquad::from_band(band, rate))
                    .collect(),
            ),
            None => (1.0, Vec::new()),
        };
        let crossfeed = matches!(crossfeed, CrossfeedMode::Bs2b).then(|| Bs2bCrossfeed::new(rate));
        Self {
            preamp_gain,
            filters,
            crossfeed,
        }
    }

    pub fn is_active(&self) -> bool {
        !self.filters.is_empty() || self.crossfeed.is_some() || (self.preamp_gain - 1.0).abs() > 1e-6
    }

    pub fn process(&mut self, block: &mut PcmBlock) {
        if !self.is_active() {
            return;
        }
        let (frames, _) = block.as_chunks_mut::<2>();
        for frame in frames {
            let mut left = f64::from(frame[0]) * self.preamp_gain;
            let mut right = f64::from(frame[1]) * self.preamp_gain;
            for filter in &mut self.filters {
                left = filter.process_sample(0, left);
                right = filter.process_sample(1, right);
            }
            if let Some(crossfeed) = &mut self.crossfeed {
                (left, right) = crossfeed.process(left, right);
            }
            frame[0] = left as f32;
            frame[1] = right as f32;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::encoder::SAMPLES_PER_BLOCK;

    #[test]
    fn parses_autoeq_parametric_text_including_shelves_and_disabled_bands() {
        let text = "\
# Sony WH-1000XM5 test
Preamp: -5.6 dB
Filter 1: ON LSC Fc 105 Hz Gain -3.2 dB Q 0.71
Filter 2: OFF PK Fc 500 Hz Gain 6.0 dB Q 1.00
Filter 3: ON PK Fc 6288 Hz Gain 4.6 dB Q 1.58
Filter 4: ON HSC Fc 10000 Hz Gain 1.5 dB Q 0.70
";
        let Ok(spec) = parse_autoeq(text) else {
            panic!("valid AutoEQ file should parse");
        };
        assert!((spec.preamp_db - (-5.6)).abs() < 1e-6);
        assert_eq!(spec.bands.len(), 3);
        assert_eq!(spec.bands[0].kind, FilterKind::LowShelf);
        assert_eq!(spec.bands[1].kind, FilterKind::Peak);
        assert_eq!(spec.bands[2].kind, FilterKind::HighShelf);
    }

    #[test]
    fn wh1000xm5_preset_cuts_mud_and_boosts_presence_with_headroom() {
        let spec = wh1000xm5_harman_spec();
        let gain_111 = measure_sine_gain_db(&spec, 111.0);
        let gain_6288 = measure_sine_gain_db(&spec, 6288.0);
        assert!(gain_111 < -8.0, "expected cut at 111 Hz, got {gain_111:.2} dB");
        assert!(
            gain_6288 > gain_111 + 5.0 && gain_6288 < 0.0,
            "expected presence lift over 111 Hz without clipping, got 111 Hz={gain_111:.2} dB, 6288 Hz={gain_6288:.2} dB"
        );
    }

    #[test]
    fn bs2b_crossfeed_is_unity_on_mono_and_feeds_low_frequencies_across_channels() {
        let mut mono_dsp = DspProcessor::new(SampleRate::Hz48000, None, CrossfeedMode::Bs2b);
        let mut mono = [0.5_f32; SAMPLES_PER_BLOCK];
        mono_dsp.process(&mut mono);
        assert!(mono.iter().all(|&sample| (sample - 0.5).abs() < 1e-5));

        let mut stereo_dsp = DspProcessor::new(SampleRate::Hz48000, None, CrossfeedMode::Bs2b);
        let mut block = [0.0_f32; SAMPLES_PER_BLOCK];
        for _ in 0..8 {
            for frame in block.as_chunks_mut::<2>().0 {
                frame[0] = 1.0;
                frame[1] = 0.0;
            }
            stereo_dsp.process(&mut block);
        }
        let last_left = block[SAMPLES_PER_BLOCK - 2];
        let last_right = block[SAMPLES_PER_BLOCK - 1];
        let separation_db = 20.0 * (last_left / last_right).log10();
        assert!(
            (separation_db - 4.5).abs() < 0.2,
            "expected ~4.5 dB DC separation, got {separation_db:.2} dB"
        );
    }

    fn measure_sine_gain_db(spec: &PeqSpec, freq_hz: f64) -> f64 {
        let mut dsp = DspProcessor::new(SampleRate::Hz48000, Some(spec), CrossfeedMode::Off);
        let mut block = [0.0_f32; SAMPLES_PER_BLOCK];
        let mut peak = 0.0_f64;
        for block_index in 0..48 {
            for (frame_offset, frame) in block.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let sample_index = block_index * 128 + frame_offset;
                let value = (TAU * freq_hz * sample_index as f64 / 48_000.0).sin() as f32;
                *frame = [value, value];
            }
            dsp.process(&mut block);
            if block_index >= 32 {
                for &sample in &block {
                    peak = peak.max(f64::from(sample).abs());
                }
            }
        }
        20.0 * peak.log10()
    }
}
