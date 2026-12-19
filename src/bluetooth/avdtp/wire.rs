use crate::audio::{encoder::ldac::ChannelMode, pcm::SampleRate};
use serde::{Deserialize, Serialize};
use std::io;

// AVDTP 1.3 signal identifiers and the Sony LDAC codec element.
pub(super) const DISCOVER: u8 = 0x01;
pub(super) const GET_CAPABILITIES: u8 = 0x02;
pub(super) const SET_CONFIGURATION: u8 = 0x03;
const GET_CONFIGURATION: u8 = 0x04;
pub(super) const OPEN: u8 = 0x06;
pub(super) const START: u8 = 0x07;
pub(super) const CLOSE: u8 = 0x08;
pub(super) const SUSPEND: u8 = 0x09;
pub(super) const ABORT: u8 = 0x0a;
pub(super) const GET_ALL_CAPABILITIES: u8 = 0x0c;
const DELAY_REPORT: u8 = 0x0d;
pub(super) const BAD_STATE: u8 = 0x31;
const MEDIA_CODEC: u8 = 0x07;
const DELAY_REPORTING: u8 = 0x08;
pub(super) const LOCAL_SEID: u8 = 1 << 2;
const SONY_LDAC: [u8; 8] = [0, 0xff, 0x2d, 0x01, 0, 0, 0xaa, 0];
const FREQ_48000: u8 = 0x10;
const DUAL_CHANNEL: u8 = 0x02;
const MONO: u8 = 0x04;
const STEREO: u8 = 0x01;
const LOCAL_MODES: u8 = STEREO | DUAL_CHANNEL;

#[derive(Clone, Copy)]
pub(super) struct Configuration {
    pub rate: SampleRate,
    pub channel_mode: ChannelMode,
    pub delay_reporting: bool,
}

impl Configuration {
    fn append_to(self, body: &mut Vec<u8>) {
        body.extend(codec_config(
            frequency_bit(self.rate),
            channel_mode_bit(self.channel_mode),
        ));
        if self.delay_reporting {
            body.extend([DELAY_REPORTING, 0]);
        }
    }
}

pub(super) fn configuration(seid: u8, config: Configuration) -> Vec<u8> {
    let mut body = vec![seid, LOCAL_SEID];
    config.append_to(&mut body);
    body
}

const fn codec_config(rates: u8, channel_modes: u8) -> [u8; 14] {
    [
        0x01,
        0,
        MEDIA_CODEC,
        10,
        SONY_LDAC[0],
        SONY_LDAC[1],
        SONY_LDAC[2],
        SONY_LDAC[3],
        SONY_LDAC[4],
        SONY_LDAC[5],
        SONY_LDAC[6],
        SONY_LDAC[7],
        rates,
        channel_modes,
    ]
}

const fn channel_mode_bit(mode: ChannelMode) -> u8 {
    match mode {
        ChannelMode::Stereo => STEREO,
        ChannelMode::DualChannel => DUAL_CHANNEL,
    }
}

const fn frequency_bit(rate: SampleRate) -> u8 {
    match rate {
        SampleRate::Hz44100 => 0x20,
        SampleRate::Hz48000 => FREQ_48000,
        SampleRate::Hz88200 => 0x08,
        SampleRate::Hz96000 => 0x04,
    }
}

const LOCAL_RATES: u8 = frequency_bit(SampleRate::Hz44100)
    | frequency_bit(SampleRate::Hz48000)
    | frequency_bit(SampleRate::Hz88200)
    | frequency_bit(SampleRate::Hz96000);

#[derive(Deserialize, Serialize)]
pub(crate) struct Sink {
    pub(super) seid: u8,
    pub busy: bool,
    pub ldac: Option<(u8, u8)>,
    pub(super) delay_reporting: bool,
}

impl Sink {
    pub(super) fn from_capabilities(seid: u8, busy: bool, mut bytes: &[u8]) -> io::Result<Self> {
        let mut sink = Self {
            seid,
            busy,
            ldac: None,
            delay_reporting: false,
        };
        while !bytes.is_empty() {
            let [category, length, rest @ ..] = bytes else {
                return Err(io::Error::other("truncated AVDTP capability header"));
            };
            let (value, tail) = rest
                .split_at_checked(usize::from(*length))
                .ok_or_else(|| io::Error::other("truncated AVDTP capability value"))?;
            if *category == MEDIA_CODEC && value.len() == 10 && value[..8] == SONY_LDAC {
                sink.ldac = Some((value[8], value[9]));
            } else if *category == DELAY_REPORTING && value.is_empty() {
                sink.delay_reporting = true;
            }
            bytes = tail;
        }
        Ok(sink)
    }

    pub(crate) fn number(&self) -> u8 {
        self.seid >> 2
    }

    pub(crate) fn supports(&self, rate: SampleRate, mode: ChannelMode) -> bool {
        self.ldac.is_some_and(|(rates, modes)| {
            rates & frequency_bit(rate) != 0 && modes & channel_mode_bit(mode) != 0
        })
    }

    pub(crate) fn supports_stereo(&self, rate: SampleRate) -> bool {
        self.supports(rate, ChannelMode::Stereo)
    }

    pub(crate) fn supports_mode(&self, mode: ChannelMode) -> bool {
        self.ldac
            .is_some_and(|(_, modes)| modes & channel_mode_bit(mode) != 0)
    }

    pub(crate) fn ldac_rate_labels(&self) -> Vec<&'static str> {
        let Some((rates, _)) = self.ldac else {
            return Vec::new();
        };
        [
            (0x20, "44.1"),
            (FREQ_48000, "48"),
            (0x08, "88.2"),
            (0x04, "96"),
            (0x02, "176.4"),
            (0x01, "192"),
        ]
        .into_iter()
        .filter_map(|(bit, label)| (rates & bit != 0).then_some(label))
        .collect()
    }

    pub(crate) fn ldac_channel_modes(&self) -> Vec<&'static str> {
        let Some((_, modes)) = self.ldac else {
            return Vec::new();
        };
        [(STEREO, "Stereo"), (DUAL_CHANNEL, "Dual"), (MONO, "Mono")]
            .into_iter()
            .filter_map(|(bit, label)| (modes & bit != 0).then_some(label))
            .collect()
    }
}

pub(super) fn discovered_sinks(bytes: &[u8]) -> io::Result<impl Iterator<Item = (u8, bool)> + '_> {
    let (endpoints, remainder) = bytes.as_chunks::<2>();
    if !remainder.is_empty() {
        return Err(io::Error::other("malformed AVDTP DISCOVER response"));
    }
    Ok(endpoints
        .iter()
        .filter(|sep| sep[1] & 0xf8 == 0x08)
        .map(|sep| (sep[0] & 0xfc, sep[0] & 2 != 0)))
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum PeerAction {
    Unchanged,
    Start,
    Suspend,
    Release,
}

pub(super) fn peer_reply(
    header: u8,
    signal: u8,
    body: &[u8],
    active: Option<Configuration>,
    open: bool,
) -> (Vec<u8>, PeerAction) {
    let mut response = vec![header & 0xf0 | 2, signal];
    let configured = active.is_some();
    match signal {
        DISCOVER => response.extend([LOCAL_SEID | (u8::from(configured) << 1), 0]),
        GET_CAPABILITIES | GET_ALL_CAPABILITIES | GET_CONFIGURATION
            if body == [LOCAL_SEID] && (signal != GET_CONFIGURATION || configured) =>
        {
            if let (GET_CONFIGURATION, Some(config)) = (signal, active) {
                config.append_to(&mut response);
            } else {
                response.extend(codec_config(LOCAL_RATES, LOCAL_MODES));
                if signal == GET_ALL_CAPABILITIES {
                    response.extend([DELAY_REPORTING, 0]);
                }
            }
        }
        GET_CAPABILITIES | GET_ALL_CAPABILITIES | GET_CONFIGURATION => {
            response[0] |= 1;
            response.push(if body == [LOCAL_SEID] { 0x31 } else { 0x12 });
        }
        ABORT | CLOSE if configured && body == [LOCAL_SEID] => {
            return (response, PeerAction::Release);
        }
        START if open && body == [LOCAL_SEID] => return (response, PeerAction::Start),
        SUSPEND if open && body == [LOCAL_SEID] => return (response, PeerAction::Suspend),
        START | SUSPEND => {
            response[0] |= 1;
            let seid = body.first().copied().unwrap_or_default();
            response.extend([seid, if seid == LOCAL_SEID { BAD_STATE } else { 0x12 }]);
        }
        DELAY_REPORT if configured && parse_delay_report(signal, body).is_some() => {}
        SET_CONFIGURATION => {
            response[0] |= 1;
            response.extend([0, 0x31]);
        }
        _ => response[0] = header & 0xf0 | 1,
    }
    (response, PeerAction::Unchanged)
}

pub(super) fn parse_delay_report(signal: u8, body: &[u8]) -> Option<u16> {
    (signal == DELAY_REPORT && body.len() == 3 && body[0] & 0xfc == LOCAL_SEID)
        .then(|| u16::from_be_bytes([body[1], body[2]]))
}

/// Frame fixed-length signals in the Classic XPC byte stream. The single-packet
/// AVDTP format has no general length field. For variable-length signals the
/// prototype relies on the daemon delivering one such signal per read batch.
pub(super) fn stream_packet_len(bytes: &[u8]) -> io::Result<Option<usize>> {
    let [header, signal, body @ ..] = bytes else {
        return Ok(None);
    };
    if header & 0x0c != 0 {
        return Err(io::Error::other(
            "fragmented signaling is not supported by Classic XPC",
        ));
    }
    let signal = signal & 0x3f;
    let length = match (header & 3, signal) {
        (0, DISCOVER)
        | (1, _)
        | (2, SET_CONFIGURATION | OPEN | START | CLOSE | SUSPEND | ABORT | DELAY_REPORT) => 2,
        (0, DELAY_REPORT) => 5,
        // The two SEIDs are followed by variable-length service capabilities.
        (0, SET_CONFIGURATION) => return Ok((body.len() >= 2).then_some(bytes.len())),
        (3, SET_CONFIGURATION | START | SUSPEND | 0x05) => 4,
        (
            0,
            GET_CAPABILITIES | GET_ALL_CAPABILITIES | GET_CONFIGURATION | OPEN | START | CLOSE
            | SUSPEND | ABORT,
        )
        | (3, _) => 3,
        (2, DISCOVER) if !body.len().is_multiple_of(2) => return Ok(None),
        (2, DISCOVER | GET_CAPABILITIES | GET_ALL_CAPABILITIES | GET_CONFIGURATION) => bytes.len(),
        _ => {
            return Err(io::Error::other(format!(
                "unsupported Classic XPC signaling frame {signal:#04x}"
            )));
        }
    };
    Ok((bytes.len() >= length).then_some(length))
}

#[cfg(test)]
#[expect(
    clippy::unwrap_used,
    reason = "these wire fixtures are expected to decode or match a capability"
)]
mod tests {
    use super::*;

    #[test]
    fn xpc_set_configuration_command_reaches_the_reject_handler() {
        let mut command = vec![0x70, SET_CONFIGURATION, LOCAL_SEID, 8];
        command.extend(codec_config(FREQ_48000, STEREO));
        assert_eq!(stream_packet_len(&command[..3]).unwrap(), None);
        let length = stream_packet_len(&command).unwrap().unwrap();
        let (reply, action) = peer_reply(command[0], command[1], &command[2..length], None, false);
        assert_eq!(reply, [0x73, SET_CONFIGURATION, 0, 0x31]);
        assert_eq!(action, PeerAction::Unchanged);
    }

    #[test]
    fn frames_a_split_delay_report_followed_by_a_start_response() {
        let frames = [0x40, DELAY_REPORT, LOCAL_SEID, 0x08, 0x98, 0x32, START];
        assert_eq!(stream_packet_len(&frames[..4]).unwrap(), None);
        assert_eq!(stream_packet_len(&frames).unwrap(), Some(5));
        assert_eq!(stream_packet_len(&frames[5..]).unwrap(), Some(2));
    }

    #[test]
    fn matches_sony_ldac_and_its_stereo_rate() -> io::Result<()> {
        let mut caps = vec![1, 0, 7, 10];
        caps.extend(SONY_LDAC);
        caps.extend([FREQ_48000 | 0x04, STEREO | 0x02]);
        let sink = Sink::from_capabilities(4, false, &caps)?;
        assert!(sink.supports_stereo(SampleRate::Hz48000));
        assert!(sink.supports_stereo(SampleRate::Hz96000));
        assert!(!sink.supports_stereo(SampleRate::Hz44100));
        assert_eq!(sink.ldac_rate_labels(), vec!["48", "96"]);
        assert_eq!(sink.ldac_channel_modes(), vec!["Stereo", "Dual"]);
        caps[6] = 0x4f;
        assert_eq!(Sink::from_capabilities(4, false, &caps)?.ldac, None);
        Ok(())
    }

    #[test]
    fn negotiates_delay_reporting_only_when_advertised() -> io::Result<()> {
        let mut caps = codec_config(FREQ_48000, STEREO).to_vec();
        for supported in [false, true] {
            if supported {
                caps.extend([DELAY_REPORTING, 0]);
            }
            let sink = Sink::from_capabilities(8, false, &caps)?;
            assert_eq!(sink.delay_reporting, supported);
            let config = Configuration {
                rate: SampleRate::Hz48000,
                channel_mode: ChannelMode::Stereo,
                delay_reporting: sink.delay_reporting,
            };
            let body = configuration(sink.seid, config);
            assert_eq!(&body[..2], &[8, LOCAL_SEID]);
            assert_eq!(&body[2..], caps);
            let (reply, _) = peer_reply(0, GET_CONFIGURATION, &[LOCAL_SEID], Some(config), true);
            assert_eq!(&reply[2..], caps);
        }
        Ok(())
    }

    #[test]
    fn accepts_and_decodes_delay_report_for_active_endpoint() {
        let body = [LOCAL_SEID | 0x03, 0x08, 0x98];
        assert_eq!(parse_delay_report(DELAY_REPORT, &body), Some(2200));
        let (reply, action) = peer_reply(
            0x40,
            DELAY_REPORT,
            &body,
            Some(Configuration {
                rate: SampleRate::Hz48000,
                channel_mode: ChannelMode::Stereo,
                delay_reporting: true,
            }),
            true,
        );
        assert_eq!(reply, [0x42, DELAY_REPORT]);
        assert_eq!(action, PeerAction::Unchanged);
    }

    #[test]
    fn peer_get_configuration_reports_the_negotiated_rate_not_the_rate_mask() -> io::Result<()> {
        let active = Some(Configuration {
            rate: SampleRate::Hz88200,
            channel_mode: ChannelMode::DualChannel,
            delay_reporting: false,
        });
        let (caps, _) = peer_reply(0, GET_CAPABILITIES, &[LOCAL_SEID], active, true);
        let (all_caps, _) = peer_reply(0, GET_ALL_CAPABILITIES, &[LOCAL_SEID], active, true);
        let (config, _) = peer_reply(0, GET_CONFIGURATION, &[LOCAL_SEID], active, true);
        assert_eq!(
            Sink::from_capabilities(4, false, &caps[2..])?.ldac,
            Some((0x3c, LOCAL_MODES))
        );
        assert_eq!(
            Sink::from_capabilities(4, false, &all_caps[2..])?.ldac,
            Some((0x3c, LOCAL_MODES))
        );
        assert!(all_caps.ends_with(&[DELAY_REPORTING, 0]));
        assert_eq!(
            Sink::from_capabilities(4, false, &config[2..])?.ldac,
            Some((0x08, DUAL_CHANNEL))
        );
        Ok(())
    }
}
