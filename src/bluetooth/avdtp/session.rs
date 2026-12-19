use super::{
    super::{
        Backend, Device, REQUEST_TIMEOUT,
        classic_xpc::{self, Role},
        public::PublicChannel,
    },
    signaling::{ClassicSignaling, PublicSocket, Signaling},
    stream::Media,
    wire::{
        ABORT, BAD_STATE, CLOSE, Configuration, DISCOVER, GET_ALL_CAPABILITIES, GET_CAPABILITIES,
        OPEN, PeerAction, SET_CONFIGURATION, START, SUSPEND, Sink, configuration, discovered_sinks,
        parse_delay_report, peer_reply,
    },
};
use crate::{
    audio::{encoder::ldac::ChannelMode, pcm::SampleRate},
    stream_wake,
};
use std::{
    fmt, io,
    time::{Duration, Instant},
};

const AVDTP_PSM: u16 = 0x0019;
const LINK_WAIT: Duration = Duration::from_secs(20);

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

pub(crate) struct Session {
    state: State,
    channel: Connection,
}

enum Connection {
    Public(PublicSocket),
    ClassicXpc(ClassicSignaling),
}

impl Connection {
    fn signaling(&mut self) -> &mut dyn Signaling {
        match self {
            Self::Public(channel) => channel,
            Self::ClassicXpc(channel) => channel,
        }
    }
}

pub(super) struct State {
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
struct Endpoint {
    seid: u8,
    config: Configuration,
    open: bool,
    streaming: bool,
    suspend_rejected: bool,
}

impl Session {
    pub(crate) fn connect(device: &Device, backend: Backend) -> io::Result<Self> {
        let channel = match backend {
            Backend::Public => PublicChannel::open(&device.address, AVDTP_PSM, true, LINK_WAIT)
                .map(|(channel, mtu)| Connection::Public(PublicSocket::new(channel, mtu))),
            Backend::ClassicXpc { takeover } => {
                let address = device.classic_address()?;
                classic_xpc::Channel::open(
                    &address,
                    AVDTP_PSM,
                    Role::Signaling { takeover },
                    LINK_WAIT,
                )
                .map(|(channel, mtu)| Connection::ClassicXpc(ClassicSignaling::new(channel, mtu)))
            }
        }
        .map_err(|error| channel_error("signaling", &error))?;
        Ok(Self {
            channel,
            state: State {
                label: 0,
                endpoint: None,
                release_pending: None,
                pending_delay_tenths_ms: None,
                pending_reply: None,
                packet: vec![0; usize::from(u16::MAX)],
            },
        })
    }

    pub(crate) fn sinks(&mut self) -> io::Result<Vec<Sink>> {
        let channel = self.channel.signaling();
        let discovery = self.state.request(channel, DISCOVER, &[])?;
        discovered_sinks(&discovery)?
            .map(|(seid, busy)| {
                stream_wake::check_stop()?;
                let caps =
                    sink_capabilities(|signal| self.state.request(channel, signal, &[seid]))?;
                Sink::from_capabilities(seid, busy, &caps)
            })
            .collect()
    }

    pub(crate) fn with_media<T>(
        &mut self,
        sink: &Sink,
        device: &Device,
        rate: SampleRate,
        channel_mode: ChannelMode,
        stream: impl FnOnce(&mut Media<'_>) -> io::Result<T>,
    ) -> io::Result<T> {
        let state = &mut self.state;
        let signaling = self.channel.signaling();
        let config = Configuration {
            rate,
            channel_mode,
            delay_reporting: sink.delay_reporting,
        };
        configure_endpoint(
            state.release_pending,
            sink.seid,
            config,
            |signal, body, deadline| state.request_until(signaling, signal, body, deadline),
        )?;
        state.release_pending = None;
        state.endpoint = Some(Endpoint {
            seid: sink.seid,
            config,
            open: false,
            streaming: false,
            suspend_rejected: false,
        });

        if let Err(error) = state.open(signaling) {
            return state.finish(signaling, Err(error));
        }

        let media = match &mut self.channel {
            Connection::Public(signal) => {
                PublicChannel::open(&device.address, AVDTP_PSM, false, LINK_WAIT)
                    .map(|(media, mtu)| Media::public(state, signal, media, mtu))
                    .map_err(|error| channel_error("media", &error))
            }
            Connection::ClassicXpc(signal) => device.classic_address().and_then(|address| {
                classic_xpc::Channel::open(&address, AVDTP_PSM, Role::Media, LINK_WAIT)
                    .map(|(media, mtu)| Media::classic(state, signal, media, mtu))
                    .map_err(|error| channel_error("media", &error))
            }),
        };
        match media {
            Ok(mut media) => {
                let result = stream(&mut media);
                // CLOSE starts transport release. Keep the media socket alive
                // until the peer has replied to this request.
                media.finish(result)
            }
            Err(error) => state.finish(self.channel.signaling(), Err(error)),
        }
    }
}

fn is_rejection(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|source| source.is::<Rejection>())
}

fn sink_capabilities(mut request: impl FnMut(u8) -> io::Result<Vec<u8>>) -> io::Result<Vec<u8>> {
    match request(GET_ALL_CAPABILITIES) {
        Err(error) if is_rejection(&error) => request(GET_CAPABILITIES),
        result => result,
    }
}

fn channel_error(kind: &str, error: &io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("open AVDTP {kind} channel: {error}"))
}

pub(crate) fn transport_failed(error: &io::Error) -> bool {
    use io::ErrorKind;
    matches!(
        error.kind(),
        ErrorKind::BrokenPipe
            | ErrorKind::ConnectionAborted
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionRefused
            | ErrorKind::HostUnreachable
            | ErrorKind::NetworkUnreachable
            | ErrorKind::NetworkDown
            | ErrorKind::NotConnected
            | ErrorKind::UnexpectedEof
            | ErrorKind::WriteZero
            | ErrorKind::TimedOut
            | ErrorKind::WouldBlock
    )
}

impl State {
    // Media and signaling use separate channels. Only a terminal error on
    // signaling itself prevents us from releasing the remote endpoint.
    fn signaling_io<T>(&mut self, result: io::Result<T>) -> io::Result<T> {
        use io::ErrorKind;
        result.inspect_err(|error| {
            if matches!(
                error.kind(),
                ErrorKind::BrokenPipe
                    | ErrorKind::ConnectionAborted
                    | ErrorKind::ConnectionReset
                    | ErrorKind::NotConnected
                    | ErrorKind::UnexpectedEof
                    | ErrorKind::WriteZero
            ) {
                self.endpoint = None;
                self.pending_reply = None;
                self.pending_delay_tenths_ms = None;
            }
        })
    }

    pub(super) fn finish<T>(
        &mut self,
        channel: &mut dyn Signaling,
        result: io::Result<T>,
    ) -> io::Result<T> {
        let teardown = self.finish_endpoint(channel);
        if result.is_err()
            && let Err(error) = &teardown
        {
            tracing::warn!(%error, "AVDTP teardown also failed");
        }
        result.and_then(|value| teardown.map(|()| value))
    }

    fn open(&mut self, channel: &mut dyn Signaling) -> io::Result<()> {
        let Some(endpoint) = self.endpoint else {
            panic!("AVDTP OPEN requires a configured endpoint");
        };
        stream_wake::check_stop()?;
        self.pending_delay_tenths_ms = None;
        // AVDTP 1.3 §8.19.1 places the initial report before OPEN. Keep
        // servicing peer commands until it arrives or the request window ends.
        if endpoint.config.delay_reporting {
            let deadline = Instant::now() + REQUEST_TIMEOUT;
            while self.pending_delay_tenths_ms.is_none() {
                let Some((header, signal, length)) = self.receive_until(channel, deadline)? else {
                    break;
                };
                if header & 3 == 0 {
                    self.answer(header, signal, length, |reply| {
                        channel.send(reply).map(|()| true)
                    })?;
                }
                stream_wake::check_stop()?;
            }
        }
        self.request(channel, OPEN, &[endpoint.seid])?;
        self.endpoint = Some(Endpoint {
            open: true,
            ..endpoint
        });
        Ok(())
    }

    pub(super) fn take_delay_report(&mut self) -> Option<u16> {
        self.pending_delay_tenths_ms.take()
    }

    fn open_endpoint(&mut self) -> &mut Endpoint {
        let Some(endpoint) = self.endpoint.as_mut().filter(|endpoint| endpoint.open) else {
            panic!("AVDTP START and SUSPEND require an open endpoint");
        };
        endpoint
    }

    pub(super) fn is_suspended(&self) -> bool {
        self.endpoint
            .is_some_and(|endpoint| endpoint.open && !endpoint.streaming)
    }

    pub(super) fn resume(&mut self, channel: &mut dyn Signaling) -> io::Result<()> {
        let endpoint = self.open_endpoint();
        if endpoint.streaming {
            return Ok(());
        }
        let seid = endpoint.seid;
        stream_wake::check_stop()?;
        self.request(channel, START, &[seid])?;
        self.open_endpoint().streaming = true;
        Ok(())
    }

    pub(super) fn suspend(&mut self, channel: &mut dyn Signaling) -> io::Result<()> {
        let endpoint = self.open_endpoint();
        if !endpoint.streaming || endpoint.suspend_rejected {
            return Ok(());
        }
        let seid = endpoint.seid;
        stream_wake::check_stop()?;
        match self.request(channel, SUSPEND, &[seid]) {
            Ok(_) => self.open_endpoint().streaming = false,
            Err(error) if is_rejection(&error) => {
                tracing::warn!(%error, "Disabling idle SUSPEND for this stream");
                self.open_endpoint().suspend_rejected = true;
            }
            Err(error) => return Err(error),
        }
        Ok(())
    }

    fn finish_endpoint(&mut self, channel: &mut dyn Signaling) -> io::Result<()> {
        self.pending_delay_tenths_ms = None;
        let Some(endpoint) = self.endpoint else {
            return self
                .flush_reply(|reply| channel.send(reply).map(|()| true))
                .map(|_| ());
        };
        let signal = if endpoint.open { CLOSE } else { ABORT };
        let result = self.request(channel, signal, &[endpoint.seid]);
        self.endpoint = None;
        match result {
            Ok(_) => {
                if signal == CLOSE {
                    self.release_pending = Some(endpoint.seid);
                }
                Ok(())
            }
            // Shutdown may interrupt the acknowledgment after the command went out.
            Err(error) if error.kind() == io::ErrorKind::Interrupted && stream_wake::stopping() => {
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    pub(super) fn has_pending_reply(&self) -> bool {
        self.pending_reply.is_some()
    }

    pub(super) fn service_ready_signal(
        &mut self,
        channel: &mut ClassicSignaling,
    ) -> io::Result<()> {
        if self.has_pending_reply() {
            self.flush_reply(|reply| channel.try_send(reply))?;
        } else if let Some((header, signal, length)) = self.receive(channel, Duration::ZERO)?
            && header & 3 == 0
        {
            self.answer(header, signal, length, |reply| channel.try_send(reply))?;
        }
        Ok(())
    }

    pub(super) fn wait_until(
        &mut self,
        channel: &mut dyn Signaling,
        deadline: Instant,
    ) -> io::Result<()> {
        if Instant::now() >= deadline
            || !self.flush_reply(|reply| channel.send(reply).map(|()| true))?
        {
            return Ok(());
        }
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(());
            }
            let Some((header, signal, length)) = self.receive(channel, remaining)? else {
                return Ok(());
            };
            if header & 3 == 0
                && !self.answer(header, signal, length, |reply| {
                    channel.send(reply).map(|()| true)
                })?
            {
                return Ok(());
            }
        }
    }

    fn request(
        &mut self,
        channel: &mut dyn Signaling,
        signal: u8,
        body: &[u8],
    ) -> io::Result<Vec<u8>> {
        self.request_until(channel, signal, body, None)
    }

    fn request_until(
        &mut self,
        channel: &mut dyn Signaling,
        signal: u8,
        body: &[u8],
        deadline: Option<Instant>,
    ) -> io::Result<Vec<u8>> {
        self.flush_reply(|reply| channel.send(reply).map(|()| true))?;
        let label = self.label;
        self.label = (label + 1) & 0x0f;
        let mut command = vec![label << 4, signal];
        command.extend_from_slice(body);
        tracing::debug!(label, signal, "AVDTP request");
        self.signaling_io(channel.send(&command))?;

        let deadline = deadline.unwrap_or_else(|| Instant::now() + REQUEST_TIMEOUT);
        while let Some((header, received_signal, length)) = self.receive_until(channel, deadline)? {
            if header & 3 == 0 {
                self.answer(header, received_signal, length, |reply| {
                    channel.send(reply).map(|()| true)
                })?;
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
            stream_wake::check_stop()?;
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("no response to AVDTP signal {signal:#04x}"),
        ))
    }

    fn receive_until(
        &mut self,
        channel: &mut dyn Signaling,
        deadline: Instant,
    ) -> io::Result<Option<(u8, u8, usize)>> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        self.receive(channel, remaining)
    }

    fn receive(
        &mut self,
        channel: &mut dyn Signaling,
        timeout: Duration,
    ) -> io::Result<Option<(u8, u8, usize)>> {
        let received = channel.receive(&mut self.packet, timeout);
        let Some(length) = self.signaling_io(received)? else {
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
        send: impl FnOnce(&[u8]) -> io::Result<bool>,
    ) -> io::Result<bool> {
        let body = &self.packet[2..length];
        if self.endpoint.is_some()
            && let Some(tenths) = parse_delay_report(signal, body)
        {
            self.pending_delay_tenths_ms = Some(tenths);
            tracing::debug!(delay_tenths_ms = tenths, "AVDTP delay report");
        }
        let (response, action) = peer_reply(
            header,
            signal,
            body,
            self.endpoint.map(|endpoint| endpoint.config),
            self.endpoint.is_some_and(|endpoint| endpoint.open),
        );
        tracing::debug!(label = header >> 4, signal, ?action, "AVDTP peer command");
        match action {
            PeerAction::Start => self.open_endpoint().streaming = true,
            PeerAction::Suspend => self.open_endpoint().streaming = false,
            PeerAction::Release => self.endpoint = None,
            PeerAction::Unchanged => {}
        }
        self.pending_reply = Some(response);
        let written = self.flush_reply(send)?;
        if action == PeerAction::Release {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                format!("headset stopped the stream ({signal:#04x})"),
            ));
        }
        Ok(written)
    }

    fn flush_reply(&mut self, send: impl FnOnce(&[u8]) -> io::Result<bool>) -> io::Result<bool> {
        let Some(response) = &self.pending_reply else {
            return Ok(true);
        };
        let started = tracing::enabled!(tracing::Level::TRACE).then(Instant::now);
        let result = self.signaling_io(send(response));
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
    config: Configuration,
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
    if let Err(error) = request(SET_CONFIGURATION, &configuration(seid, config), None) {
        // The sink may have accepted SET_CONFIGURATION before we stopped
        // waiting for its reply. No local endpoint exists yet to tear down.
        if error.kind() == io::ErrorKind::Interrupted {
            let _ = request(ABORT, &[seid], None);
        }
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
#[expect(
    clippy::unwrap_used,
    reason = "these wire fixtures are expected to decode or match a capability"
)]
mod tests {
    use super::*;
    use crate::bluetooth::avdtp::wire::LOCAL_SEID;
    use std::{cell::RefCell, collections::VecDeque, io::ErrorKind};

    const REMOTE_SEID: u8 = 8;

    #[derive(Default)]
    struct Peer {
        sent: RefCell<Vec<Vec<u8>>>,
        incoming: VecDeque<io::Result<Vec<u8>>>,
    }

    impl Signaling for Peer {
        fn send(&self, packet: &[u8]) -> io::Result<()> {
            self.sent.borrow_mut().push(packet.to_vec());
            Ok(())
        }

        fn receive(&mut self, buffer: &mut [u8], timeout: Duration) -> io::Result<Option<usize>> {
            assert!(timeout <= REQUEST_TIMEOUT);
            let Some(packet) = self.incoming.pop_front().transpose()? else {
                return Ok(None);
            };
            buffer[..packet.len()].copy_from_slice(&packet);
            Ok(Some(packet.len()))
        }
    }

    fn configured(open: bool, delay_reporting: bool) -> State {
        State {
            label: 0,
            endpoint: Some(Endpoint {
                seid: REMOTE_SEID,
                config: Configuration {
                    rate: SampleRate::Hz48000,
                    channel_mode: ChannelMode::Stereo,
                    delay_reporting,
                },
                open,
                streaming: false,
                suspend_rejected: false,
            }),
            release_pending: None,
            pending_delay_tenths_ms: None,
            pending_reply: None,
            packet: vec![0; 64],
        }
    }

    fn streaming() -> State {
        State {
            label: 0,
            endpoint: Some(Endpoint {
                seid: REMOTE_SEID,
                config: Configuration {
                    rate: SampleRate::Hz48000,
                    channel_mode: ChannelMode::Stereo,
                    delay_reporting: false,
                },
                open: true,
                streaming: true,
                suspend_rejected: false,
            }),
            release_pending: None,
            pending_delay_tenths_ms: None,
            pending_reply: None,
            packet: vec![0; 64],
        }
    }

    #[test]
    fn media_errors_still_close_over_live_signaling() {
        for kind in [
            ErrorKind::TimedOut,
            ErrorKind::WouldBlock,
            ErrorKind::BrokenPipe,
        ] {
            let mut state = configured(true, false);
            let mut peer = Peer::default();
            peer.incoming.push_back(Ok(vec![2, CLOSE]));
            let result = state.finish::<()>(&mut peer, Err(kind.into()));
            assert_eq!(result.unwrap_err().kind(), kind);
            assert_eq!(peer.sent.into_inner(), [vec![0, CLOSE, 8]]);
        }
    }

    #[test]
    fn signaling_timeout_releases_endpoint_but_eof_ends_signaling() {
        for (kind, cleanup) in [
            (ErrorKind::TimedOut, true),
            (ErrorKind::UnexpectedEof, false),
        ] {
            let mut state = configured(true, false);
            let mut peer = Peer::default();
            peer.incoming.push_back(Err(kind.into()));
            peer.incoming.push_back(Ok(vec![0x12, CLOSE]));
            let started = state.resume(&mut peer);
            assert_eq!(state.finish(&mut peer, started).unwrap_err().kind(), kind);
            let mut expected = vec![vec![0, START, 8]];
            if cleanup {
                expected.push(vec![0x10, CLOSE, 8]);
            }
            assert_eq!(peer.sent.into_inner(), expected);
        }
    }

    #[test]
    fn open_timeout_aborts_configured_endpoint() {
        let mut state = configured(false, false);
        let mut peer = Peer::default();
        let opened = state.open(&mut peer);
        peer.incoming.push_back(Ok(vec![0x12, ABORT]));
        assert_eq!(
            state.finish(&mut peer, opened).unwrap_err().kind(),
            ErrorKind::TimedOut
        );
        assert_eq!(
            peer.sent.into_inner(),
            [vec![0, OPEN, 8], vec![0x10, ABORT, 8]]
        );
    }

    #[test]
    fn acknowledges_initial_delay_before_open() -> io::Result<()> {
        let mut state = configured(false, true);
        let mut peer = Peer::default();
        peer.incoming
            .push_back(Ok(vec![0x40, 0x0d, LOCAL_SEID, 1, 44]));
        peer.incoming.push_back(Ok(vec![2, OPEN]));
        state.open(&mut peer)?;
        assert_eq!(peer.sent.into_inner(), [vec![0x42, 0x0d], vec![0, OPEN, 8]]);
        assert_eq!(state.take_delay_report(), Some(300));
        Ok(())
    }

    #[test]
    fn suspend_and_resume_reuse_the_open_endpoint() -> io::Result<()> {
        let mut state = streaming();
        let mut peer = Peer::default();
        peer.incoming
            .extend([Ok(vec![0x02, SUSPEND]), Ok(vec![0x12, START])]);
        state.suspend(&mut peer)?;
        assert!(state.is_suspended());
        state.suspend(&mut peer)?;
        state.resume(&mut peer)?;
        assert!(!state.is_suspended());
        state.resume(&mut peer)?;
        assert_eq!(
            peer.sent.into_inner(),
            [[0, 0x09, REMOTE_SEID], [0x10, 0x07, REMOTE_SEID]]
        );
        Ok(())
    }

    #[test]
    fn peer_suspend_and_start_are_acknowledged_without_stopping() -> io::Result<()> {
        let mut state = streaming();
        let mut peer = Peer::default();
        peer.incoming.push_back(Ok(vec![0x40, SUSPEND, LOCAL_SEID]));
        state.wait_until(&mut peer, Instant::now() + REQUEST_TIMEOUT)?;
        assert!(state.is_suspended());
        peer.incoming.push_back(Ok(vec![0x50, START, LOCAL_SEID]));
        state.wait_until(&mut peer, Instant::now() + REQUEST_TIMEOUT)?;
        assert!(!state.is_suspended());
        state.resume(&mut peer)?;
        assert_eq!(peer.sent.into_inner(), [[0x42, SUSPEND], [0x52, START]]);
        Ok(())
    }

    #[test]
    fn suspended_endpoint_closes_without_restart() -> io::Result<()> {
        let mut state = streaming();
        let mut peer = Peer::default();
        peer.incoming
            .extend([Ok(vec![0x02, SUSPEND]), Ok(vec![0x12, CLOSE])]);
        state.suspend(&mut peer)?;
        state.finish_endpoint(&mut peer)?;
        assert!(state.endpoint.is_none());
        assert_eq!(state.release_pending, Some(REMOTE_SEID));
        assert_eq!(
            peer.sent.into_inner(),
            [[0, SUSPEND, REMOTE_SEID], [0x10, CLOSE, REMOTE_SEID]]
        );
        Ok(())
    }

    #[test]
    fn suspend_rejection_keeps_streaming_and_disables_further_requests() -> io::Result<()> {
        let mut state = streaming();
        let mut peer = Peer::default();
        peer.incoming
            .push_back(Ok(vec![0x03, SUSPEND, REMOTE_SEID, BAD_STATE]));
        state.suspend(&mut peer)?;
        assert!(!state.is_suspended());
        state.resume(&mut peer)?;
        state.suspend(&mut peer)?;
        assert_eq!(peer.sent.into_inner(), [[0, SUSPEND, REMOTE_SEID]]);
        Ok(())
    }

    #[test]
    fn falls_back_to_legacy_capabilities_only_on_rejection() -> io::Result<()> {
        let mut signals = Vec::new();
        let caps = sink_capabilities(|signal| {
            signals.push(signal);
            match signal {
                GET_ALL_CAPABILITIES => Err(io::Error::other(Rejection {
                    signal,
                    payload: vec![],
                })),
                GET_CAPABILITIES => Ok(vec![1, 0]),
                _ => panic!("unexpected signal"),
            }
        })?;
        assert_eq!(signals, [GET_ALL_CAPABILITIES, GET_CAPABILITIES]);
        assert_eq!(caps, [1, 0]);
        let result = sink_capabilities(|signal| {
            assert_eq!(signal, GET_ALL_CAPABILITIES);
            Err(io::ErrorKind::TimedOut.into())
        });
        assert!(result.is_err_and(|error| error.kind() == io::ErrorKind::TimedOut));
        Ok(())
    }

    #[test]
    fn reconfiguration_keeps_waiting_after_discover_bad_state() {
        let seid = 4;
        let mut requests = Vec::new();
        let result = configure_endpoint(
            Some(seid),
            seid,
            Configuration {
                rate: SampleRate::Hz96000,
                channel_mode: ChannelMode::Stereo,
                delay_reporting: false,
            },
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
                        assert_eq!(
                            Sink::from_capabilities(body[0], false, &body[2..])?.ldac,
                            Some((0x04, 0x01))
                        );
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
            Configuration {
                rate: SampleRate::Hz96000,
                channel_mode: ChannelMode::Stereo,
                delay_reporting: false,
            },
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
            Configuration {
                rate: SampleRate::Hz96000,
                channel_mode: ChannelMode::DualChannel,
                delay_reporting: false,
            },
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
                        Sink::from_capabilities(body[0], false, &body[2..])?.ldac,
                        Some((0x04, 0x02))
                    );
                    Ok(Vec::new())
                }
                _ => panic!("unexpected signal: {signal:#04x}"),
            },
        );
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn interrupted_configuration_aborts_the_requested_endpoint() {
        let mut requests = Vec::new();
        let result = configure_endpoint(
            None,
            8,
            Configuration {
                rate: SampleRate::Hz48000,
                channel_mode: ChannelMode::Stereo,
                delay_reporting: false,
            },
            |signal, body, _| {
                requests.push(signal);
                if signal == SET_CONFIGURATION {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                assert_eq!(body, [8]);
                Ok(Vec::new())
            },
        );
        assert_eq!(requests, [SET_CONFIGURATION, ABORT]);
        assert!(result.is_err_and(|error| error.kind() == io::ErrorKind::Interrupted));
    }

    #[test]
    fn first_configuration_does_not_wait_for_a_release() {
        configure_endpoint(
            None,
            4,
            Configuration {
                rate: SampleRate::Hz44100,
                channel_mode: ChannelMode::Stereo,
                delay_reporting: false,
            },
            |signal, body, deadline| {
                assert_eq!(signal, SET_CONFIGURATION);
                assert!(deadline.is_none());
                assert_eq!(
                    Sink::from_capabilities(body[0], false, &body[2..])?.ldac,
                    Some((0x20, 0x01))
                );
                Ok(Vec::new())
            },
        )
        .unwrap();
    }
}
