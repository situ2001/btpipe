use super::{Backend, Channel, Device};
use crate::{
    audio::{encoder::ldac::ChannelMode, pcm::SampleRate},
    stream_wake,
};
use serde::{Deserialize, Serialize};
use std::{
    fmt, io,
    os::fd::BorrowedFd,
    time::{Duration, Instant},
};

// AVDTP 1.3 signal identifiers and AOSP's a2dp_vendor_ldac codec element.
const DISCOVER: u8 = 0x01;
const GET_CAPABILITIES: u8 = 0x02;
const SET_CONFIGURATION: u8 = 0x03;
const GET_CONFIGURATION: u8 = 0x04;
const OPEN: u8 = 0x06;
const START: u8 = 0x07;
const CLOSE: u8 = 0x08;
const SUSPEND: u8 = 0x09;
const ABORT: u8 = 0x0a;
const GET_ALL_CAPABILITIES: u8 = 0x0c;
const DELAY_REPORT: u8 = 0x0d;
const BAD_STATE: u8 = 0x31;
const MEDIA_CODEC: u8 = 0x07;
const DELAY_REPORTING: u8 = 0x08;
const LOCAL_SEID: u8 = 1 << 2;
const SONY_LDAC: [u8; 8] = [0, 0xff, 0x2d, 0x01, 0, 0, 0xaa, 0];
const FREQ_48000: u8 = 0x10;
const DUAL_CHANNEL: u8 = 0x02;
const MONO: u8 = 0x04;
const STEREO: u8 = 0x01;
const LOCAL_MODES: u8 = STEREO | DUAL_CHANNEL;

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
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
struct Rejection {
    signal: u8,
    payload: Vec<u8>,
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "AVDTP signal {:#04x} rejected by the headset: {:02x?}",
            self.signal, self.payload,
        )
    }
}

impl std::error::Error for Rejection {}

pub struct Session {
    channel: Channel,
    label: u8,
    endpoint: Option<Endpoint>,
    release_pending: Option<u8>,
    pending_delay_tenths_ms: Option<u16>,
    // Finish this reply before accepting another peer command.
    pending_reply: Option<Vec<u8>>,
    // L2CAP SDUs use a 16-bit length.
    packet: Vec<u8>,
}

#[derive(Clone, Copy)]
enum SignalingIo {
    Blocking,
    ReadyOnly,
}

#[derive(Clone, Copy)]
struct Endpoint {
    seid: u8,
    rate: SampleRate,
    channel_mode: ChannelMode,
    open: bool,
}

#[derive(Deserialize, Serialize)]
pub struct Sink {
    seid: u8,
    pub busy: bool,
    pub ldac: Option<(u8, u8)>,
}

impl Sink {
    pub fn number(&self) -> u8 {
        self.seid >> 2
    }

    pub fn supports(&self, rate: SampleRate, mode: ChannelMode) -> bool {
        self.ldac.is_some_and(|(rates, modes)| {
            rates & frequency_bit(rate) != 0 && modes & channel_mode_bit(mode) != 0
        })
    }

    pub fn supports_stereo(&self, rate: SampleRate) -> bool {
        self.supports(rate, ChannelMode::Stereo)
    }

    pub fn supports_mode(&self, mode: ChannelMode) -> bool {
        self.ldac
            .is_some_and(|(_, modes)| modes & channel_mode_bit(mode) != 0)
    }

    pub fn ldac_rate_labels(&self) -> Vec<&'static str> {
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

    pub fn ldac_channel_modes(&self) -> Vec<&'static str> {
        let Some((_, modes)) = self.ldac else {
            return Vec::new();
        };
        [
            (STEREO, "Stereo"),
            (DUAL_CHANNEL, "Dual"),
            (MONO, "Mono"),
        ]
        .into_iter()
        .filter_map(|(bit, label)| (modes & bit != 0).then_some(label))
        .collect()
    }
}

impl Session {
    pub fn connect(device: &Device, backend: Backend) -> io::Result<Self> {
        Ok(Self {
            channel: Channel::avdtp(device, true, backend)?,
            label: 0,
            endpoint: None,
            release_pending: None,
            pending_delay_tenths_ms: None,
            pending_reply: None,
            packet: vec![0; usize::from(u16::MAX)],
        })
    }

    pub fn take_delay_report(&mut self) -> Option<u16> {
        self.pending_delay_tenths_ms.take()
    }

    pub fn sinks(&mut self) -> io::Result<Vec<Sink>> {
        let discovery = self.request(DISCOVER, &[])?;
        discovered_sinks(&discovery)?
            .map(|(seid, busy)| {
                stream_wake::check_stop()?;
                let caps = self.request(GET_CAPABILITIES, &[seid])?;
                Ok(Sink {
                    seid,
                    busy,
                    ldac: ldac_capabilities(&caps)?,
                })
            })
            .collect()
    }

    pub fn with_media<T>(
        &mut self,
        sink: &Sink,
        device: &Device,
        rate: SampleRate,
        channel_mode: ChannelMode,
        stream: impl FnOnce(&mut Self, &Channel) -> io::Result<T>,
    ) -> io::Result<T> {
        configure_endpoint(
            self.release_pending,
            sink.seid,
            rate,
            channel_mode,
            |signal, body, deadline| self.request_until(signal, body, deadline),
        )?;
        self.release_pending = None;
        self.endpoint = Some(Endpoint {
            seid: sink.seid,
            rate,
            channel_mode,
            open: false,
        });

        let mut media = None;
        let result = (|| {
            stream_wake::check_stop()?;
            self.request(OPEN, &[sink.seid])?;
            self.endpoint = Some(Endpoint {
                seid: sink.seid,
                rate,
                channel_mode,
                open: true,
            });
            let channel = media.insert(Channel::avdtp(device, false, self.channel.backend())?);
            stream(self, channel)
        })();
        // Send CLOSE before dropping the media channel. Its reply only starts
        // transport release; the next configuration waits for the peer's SEP.
        let teardown = self.finish_endpoint();
        drop(media);
        if result.is_err()
            && let Err(error) = &teardown
        {
            tracing::warn!(%error, "AVDTP teardown also failed");
        }
        result.and_then(|value| teardown.map(|()| value))
    }

    pub fn start(&mut self) -> io::Result<()> {
        let Some(Endpoint {
            seid, open: true, ..
        }) = self.endpoint
        else {
            panic!("AVDTP START requires an open endpoint");
        };
        stream_wake::check_stop()?;
        self.request(START, &[seid])?;
        Ok(())
    }

    fn finish_endpoint(&mut self) -> io::Result<()> {
        self.pending_delay_tenths_ms = None;
        let Some(endpoint) = self.endpoint else {
            return self.flush_reply(SignalingIo::Blocking).map(|_| ());
        };
        let signal = if endpoint.open { CLOSE } else { ABORT };
        let result = self.request(signal, &[endpoint.seid]);
        self.endpoint = None;
        if signal == CLOSE && result.is_ok() {
            self.release_pending = Some(endpoint.seid);
        }
        result.map(|_| ())
    }

    // A single pending response serializes peer commands. recv may already have
    // buffered another complete command even when the kernel fd is no longer readable.
    pub fn live_signal_interest(&self) -> io::Result<(BorrowedFd<'_>, bool, bool)> {
        let channel = self.channel.xpc();
        let writing = self.pending_reply.is_some();
        Ok((
            channel.fd(),
            writing,
            !writing && channel.has_buffered_signal()?,
        ))
    }

    pub fn service_one_live_signal(&mut self) -> io::Result<()> {
        if self.pending_reply.is_some() {
            self.flush_reply(SignalingIo::ReadyOnly)?;
        } else if let Some((header, signal, length)) = self.receive(Duration::ZERO)?
            && header & 3 == 0
        {
            self.answer(header, signal, length, SignalingIo::ReadyOnly)?;
        }
        Ok(())
    }

    pub fn wait_until(&mut self, deadline: Instant) -> io::Result<()> {
        let mode = SignalingIo::Blocking;
        if Instant::now() >= deadline || !self.flush_reply(mode)? {
            return Ok(());
        }
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(());
            }
            let Some((header, signal, length)) = self.receive(remaining)? else {
                return Ok(());
            };
            if header & 3 == 0 && !self.answer(header, signal, length, mode)? {
                return Ok(());
            }
        }
    }

    fn request(&mut self, signal: u8, body: &[u8]) -> io::Result<Vec<u8>> {
        self.request_until(signal, body, None)
    }

    fn request_until(
        &mut self,
        signal: u8,
        body: &[u8],
        deadline: Option<Instant>,
    ) -> io::Result<Vec<u8>> {
        self.flush_reply(SignalingIo::Blocking)?;
        let label = self.label;
        self.label = (label + 1) & 0x0f;
        let mut command = vec![label << 4, signal];
        command.extend_from_slice(body);
        tracing::debug!(label, signal, "AVDTP request");
        self.channel.send(&command)?;

        let deadline = deadline.unwrap_or_else(|| Instant::now() + REQUEST_TIMEOUT);
        while let Some((header, received_signal, length)) = self.receive_until(deadline)? {
            if header & 3 == 0 {
                self.answer(header, received_signal, length, SignalingIo::Blocking)?;
            } else if header >> 4 == label && received_signal == signal {
                let payload = &self.packet[2..length];
                tracing::debug!(label, signal, accepted = header & 3 == 2, "AVDTP response");
                if header & 3 == 2 {
                    return Ok(payload.to_vec());
                }
                return Err(io::Error::other(Rejection {
                    signal,
                    payload: payload.to_vec(),
                }));
            }
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("no response to AVDTP signal {signal:#04x}"),
        ))
    }

    fn receive_until(&mut self, deadline: Instant) -> io::Result<Option<(u8, u8, usize)>> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        self.receive(remaining)
    }

    fn receive(&mut self, timeout: Duration) -> io::Result<Option<(u8, u8, usize)>> {
        let Some(length) = self.channel.receive(&mut self.packet, timeout)? else {
            return Ok(None);
        };
        if length < 2 {
            return Err(io::Error::other("short AVDTP signaling packet"));
        }
        let header = self.packet[0];
        if header & 0x0c != 0 {
            return Err(io::Error::other(
                "this prototype does not handle fragmented AVDTP signaling",
            ));
        }
        Ok(Some((header, self.packet[1] & 0x3f, length)))
    }

    fn answer(
        &mut self,
        header: u8,
        signal: u8,
        length: usize,
        mode: SignalingIo,
    ) -> io::Result<bool> {
        let body = &self.packet[2..length];
        if self.endpoint.is_some()
            && let Some(tenths) = parse_delay_report(signal, body)
        {
            self.pending_delay_tenths_ms = Some(tenths);
            tracing::debug!(delay_tenths_ms = tenths, "AVDTP delay report");
        }
        let (response, stopped) = peer_reply(
            header,
            signal,
            body,
            self.endpoint
                .map(|endpoint| (endpoint.rate, endpoint.channel_mode)),
        );
        tracing::debug!(label = header >> 4, signal, stopped, "AVDTP peer command");
        if stopped && signal != SUSPEND {
            self.endpoint = None;
        }
        self.pending_reply = Some(response);
        let sent = self.flush_reply(mode)?;
        if stopped {
            return Err(io::Error::other(format!(
                "headset stopped the stream ({signal:#04x})"
            )));
        }
        Ok(sent)
    }

    fn flush_reply(&mut self, mode: SignalingIo) -> io::Result<bool> {
        let Some(response) = &self.pending_reply else {
            return Ok(true);
        };
        let started = tracing::enabled!(tracing::Level::TRACE).then(Instant::now);
        let result = match mode {
            SignalingIo::Blocking => self.channel.send(response).map(|()| true),
            SignalingIo::ReadyOnly => self.channel.try_send_signaling(response),
        };
        if let Some(started) = started {
            tracing::trace!(
                elapsed_us = started.elapsed().as_micros(),
                sent = matches!(result, Ok(true)),
                ok = result.is_ok(),
                "AVDTP reply write"
            );
        }
        if !matches!(result, Ok(false)) {
            self.pending_reply = None;
        }
        result
    }
}

fn configure_endpoint(
    previous_seid: Option<u8>,
    seid: u8,
    rate: SampleRate,
    channel_mode: ChannelMode,
    mut request: impl FnMut(u8, &[u8], Option<Instant>) -> io::Result<Vec<u8>>,
) -> io::Result<()> {
    if let Some(previous) = previous_seid {
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        let mut last_probe = "no DISCOVER response";
        loop {
            stream_wake::check_stop()?;
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "headset did not release AVDTP endpoint {}: {last_probe}",
                        previous >> 2
                    ),
                ));
            }
            last_probe = match request(DISCOVER, &[], Some(deadline)) {
                Ok(discovery) => {
                    if discovered_sinks(&discovery)?
                        .any(|(candidate, busy)| candidate == previous && !busy)
                    {
                        break;
                    }
                    "DISCOVER did not list it as free"
                }
                // A headset may reject discovery before it finishes closing the stream.
                Err(error)
                    if error
                        .get_ref()
                        .and_then(|source| source.downcast_ref::<Rejection>())
                        .is_some_and(|rejection| {
                            rejection.signal == DISCOVER && rejection.payload == [BAD_STATE]
                        }) =>
                {
                    "DISCOVER returned BAD_STATE"
                }
                Err(error) => return Err(error),
            };
            crate::run_loop::wait_until(
                deadline.min(Instant::now() + stream_wake::STOP_CHECK_INTERVAL),
            );
        }
    }
    stream_wake::check_stop()?;
    let mut body = vec![seid, LOCAL_SEID];
    body.extend(codec_config(
        frequency_bit(rate),
        channel_mode_bit(channel_mode),
    ));
    request(SET_CONFIGURATION, &body, None)?;
    Ok(())
}

fn discovered_sinks(bytes: &[u8]) -> io::Result<impl Iterator<Item = (u8, bool)> + '_> {
    let (endpoints, remainder) = bytes.as_chunks::<2>();
    if !remainder.is_empty() {
        return Err(io::Error::other("malformed AVDTP DISCOVER response"));
    }
    Ok(endpoints
        .iter()
        .filter(|sep| sep[1] & 0xf8 == 0x08)
        .map(|sep| (sep[0] & 0xfc, sep[0] & 2 != 0)))
}

fn peer_reply(
    header: u8,
    signal: u8,
    body: &[u8],
    active: Option<(SampleRate, ChannelMode)>,
) -> (Vec<u8>, bool) {
    let mut response = vec![header & 0xf0 | 2, signal];
    let configured = active.is_some();
    match signal {
        DISCOVER => response.extend([LOCAL_SEID | (u8::from(configured) << 1), 0]),
        GET_CAPABILITIES | GET_ALL_CAPABILITIES | GET_CONFIGURATION
            if body == [LOCAL_SEID] && (signal != GET_CONFIGURATION || configured) =>
        {
            let (rates, modes) = if signal == GET_CONFIGURATION {
                let Some((rate, channel_mode)) = active else {
                    unreachable!("configuration requires a selected rate and channel mode")
                };
                (frequency_bit(rate), channel_mode_bit(channel_mode))
            } else {
                (LOCAL_RATES, LOCAL_MODES)
            };
            response.extend(codec_config(rates, modes));
            if signal == GET_ALL_CAPABILITIES {
                response.extend([DELAY_REPORTING, 0]);
            }
        }
        GET_CAPABILITIES | GET_ALL_CAPABILITIES | GET_CONFIGURATION => {
            response[0] |= 1;
            response.push(if body == [LOCAL_SEID] { 0x31 } else { 0x12 });
        }
        // End the prototype session rather than restarting after a peer stop.
        ABORT | CLOSE | SUSPEND if configured && body == [LOCAL_SEID] => return (response, true),
        DELAY_REPORT if configured && parse_delay_report(signal, body).is_some() => {}
        SET_CONFIGURATION => {
            response[0] |= 1;
            response.extend([0, 0x31]);
        }
        _ => response[0] = header & 0xf0 | 1,
    }
    (response, false)
}

fn parse_delay_report(signal: u8, body: &[u8]) -> Option<u16> {
    (signal == DELAY_REPORT && body.len() == 3 && body[0] & 0xfc == LOCAL_SEID)
        .then(|| u16::from_be_bytes([body[1], body[2]]))
}

/// Frame fixed-length signals in the Classic XPC byte stream. The single-packet
/// AVDTP format has no general length field. For variable-length signals the
/// prototype relies on the daemon delivering one such signal per read batch.
pub(crate) fn stream_packet_len(bytes: &[u8]) -> io::Result<Option<usize>> {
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

fn ldac_capabilities(mut bytes: &[u8]) -> io::Result<Option<(u8, u8)>> {
    while !bytes.is_empty() {
        let [category, length, rest @ ..] = bytes else {
            return Err(io::Error::other("truncated AVDTP capability header"));
        };
        let (value, tail) = rest
            .split_at_checked(usize::from(*length))
            .ok_or_else(|| io::Error::other("truncated AVDTP capability value"))?;
        if *category == MEDIA_CODEC && value.len() == 10 && value[..8] == SONY_LDAC {
            return Ok(Some((value[8], value[9])));
        }
        bytes = tail;
    }
    Ok(None)
}

#[cfg(test)]
#[expect(
    clippy::unwrap_used,
    reason = "these wire fixtures are expected to decode or match a capability"
)]
mod tests {
    use super::*;

    #[test]
    fn reconfiguration_keeps_waiting_after_discover_bad_state() {
        let seid = 4;
        let mut requests = Vec::new();
        let result = configure_endpoint(
            Some(seid),
            seid,
            SampleRate::Hz96000,
            ChannelMode::Stereo,
            |signal, body, deadline| {
                requests.push(signal);
                match requests.as_slice() {
                    [DISCOVER] => {
                        assert!(deadline.is_some());
                        Err(io::Error::other(Rejection {
                            signal,
                            payload: vec![BAD_STATE],
                        }))
                    }
                    [DISCOVER, DISCOVER] => Ok(vec![seid, 0x08]),
                    [DISCOVER, DISCOVER, SET_CONFIGURATION] => {
                        assert_eq!(ldac_capabilities(&body[2..]).unwrap(), Some((0x04, STEREO)));
                        Ok(Vec::new())
                    }
                    _ => panic!("unexpected requests: {requests:02x?}"),
                }
            },
        );
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(requests, [DISCOVER, DISCOVER, SET_CONFIGURATION]);
    }

    #[test]
    fn reconfiguration_does_not_retry_a_different_discover_rejection() {
        let mut requests = 0;
        let error = configure_endpoint(
            Some(4),
            4,
            SampleRate::Hz96000,
            ChannelMode::Stereo,
            |signal, _, _| {
                requests += 1;
                assert_eq!(signal, DISCOVER);
                Err(io::Error::other(Rejection {
                    signal,
                    payload: vec![0x19],
                }))
            },
        )
        .unwrap_err();
        assert_eq!(requests, 1);
        assert_eq!(
            error.to_string(),
            "AVDTP signal 0x01 rejected by the headset: [19]"
        );
    }

    #[test]
    fn reconfiguration_waits_until_the_old_endpoint_is_released() {
        let old_seid = 4;
        let next_seid = 8;
        let mut discoveries = 0;
        let result = configure_endpoint(
            Some(old_seid),
            next_seid,
            SampleRate::Hz96000,
            ChannelMode::DualChannel,
            |signal, body, _| match signal {
                DISCOVER => {
                    assert!(body.is_empty());
                    discoveries += 1;
                    let old_flags = if discoveries == 1 { 2 } else { 0 };
                    Ok(vec![old_seid | old_flags, 0x08, next_seid, 0x08])
                }
                SET_CONFIGURATION if discoveries < 2 => Err(io::Error::other(
                    "AVDTP signal 0x03 rejected by the headset: [00, 31]",
                )),
                SET_CONFIGURATION => {
                    assert_eq!(&body[..2], &[next_seid, LOCAL_SEID]);
                    assert_eq!(
                        ldac_capabilities(&body[2..]).unwrap(),
                        Some((0x04, DUAL_CHANNEL))
                    );
                    Ok(Vec::new())
                }
                _ => panic!("unexpected signal: {signal:#04x}"),
            },
        );
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn first_configuration_does_not_wait_for_a_release() {
        configure_endpoint(
            None,
            4,
            SampleRate::Hz44100,
            ChannelMode::Stereo,
            |signal, body, deadline| {
                assert_eq!(signal, SET_CONFIGURATION);
                assert!(deadline.is_none());
                assert_eq!(ldac_capabilities(&body[2..]).unwrap(), Some((0x20, STEREO)));
                Ok(Vec::new())
            },
        )
        .unwrap();
    }

    #[test]
    fn xpc_set_configuration_command_reaches_the_reject_handler() {
        let mut command = vec![0x70, SET_CONFIGURATION, LOCAL_SEID, 8];
        command.extend(codec_config(FREQ_48000, STEREO));
        assert_eq!(stream_packet_len(&command[..3]).unwrap(), None);
        let length = stream_packet_len(&command).unwrap().unwrap();
        let (reply, stopped) = peer_reply(command[0], command[1], &command[2..length], None);
        assert_eq!(reply, [0x73, SET_CONFIGURATION, 0, 0x31]);
        assert!(!stopped);
    }

    #[test]
    fn frames_a_split_delay_report_followed_by_a_start_response() {
        let frames = [0x40, DELAY_REPORT, LOCAL_SEID, 0x08, 0x98, 0x32, START];
        assert_eq!(stream_packet_len(&frames[..4]).unwrap(), None);
        assert_eq!(stream_packet_len(&frames).unwrap(), Some(5));
        assert_eq!(stream_packet_len(&frames[5..]).unwrap(), Some(2));
    }

    #[test]
    fn matches_sony_ldac_and_its_stereo_rate() {
        let mut caps = vec![1, 0, 7, 10];
        caps.extend(SONY_LDAC);
        caps.extend([FREQ_48000 | 0x04, STEREO | 0x02]);
        let sink = Sink {
            seid: 4,
            busy: false,
            ldac: ldac_capabilities(&caps).unwrap(),
        };
        assert!(sink.supports_stereo(SampleRate::Hz48000));
        assert!(sink.supports_stereo(SampleRate::Hz96000));
        assert!(!sink.supports_stereo(SampleRate::Hz44100));
        assert_eq!(sink.ldac_rate_labels(), vec!["48", "96"]);
        assert_eq!(sink.ldac_channel_modes(), vec!["Stereo", "Dual"]);
        caps[6] = 0x4f;
        assert_eq!(ldac_capabilities(&caps).unwrap(), None);
    }

    #[test]
    fn accepts_and_decodes_delay_report_for_active_endpoint() {
        let body = [LOCAL_SEID | 0x03, 0x08, 0x98];
        assert_eq!(parse_delay_report(DELAY_REPORT, &body), Some(2200));
        let (reply, stopped) = peer_reply(
            0x40,
            DELAY_REPORT,
            &body,
            Some((SampleRate::Hz48000, ChannelMode::Stereo)),
        );
        assert_eq!(reply, [0x42, DELAY_REPORT]);
        assert!(!stopped);
    }

    #[test]
    fn peer_get_configuration_reports_the_negotiated_rate_not_the_rate_mask() {
        let (caps, _) = peer_reply(
            0,
            GET_CAPABILITIES,
            &[LOCAL_SEID],
            Some((SampleRate::Hz88200, ChannelMode::DualChannel)),
        );
        let (all_caps, _) = peer_reply(
            0,
            GET_ALL_CAPABILITIES,
            &[LOCAL_SEID],
            Some((SampleRate::Hz88200, ChannelMode::DualChannel)),
        );
        let (config, _) = peer_reply(
            0,
            GET_CONFIGURATION,
            &[LOCAL_SEID],
            Some((SampleRate::Hz88200, ChannelMode::DualChannel)),
        );
        assert_eq!(
            ldac_capabilities(&caps[2..]).unwrap(),
            Some((0x3c, LOCAL_MODES))
        );
        assert_eq!(
            ldac_capabilities(&all_caps[2..]).unwrap(),
            Some((0x3c, LOCAL_MODES))
        );
        assert!(all_caps.ends_with(&[DELAY_REPORTING, 0]));
        assert_eq!(
            ldac_capabilities(&config[2..]).unwrap(),
            Some((0x08, DUAL_CHANNEL))
        );
    }
}
