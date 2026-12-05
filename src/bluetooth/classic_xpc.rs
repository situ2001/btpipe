mod client;
mod session;
mod socket;

use super::{REQUEST_TIMEOUT, avdtp::stream_packet_len};
use session::Session;
pub(crate) use socket::{MEDIA, SIGNAL, WAKE, poll_live};
use std::{
    ffi::CStr,
    io::{self, Read, Write},
    os::{
        fd::{AsFd, BorrowedFd},
        unix::net::UnixStream,
    },
    time::{Duration, Instant},
};

#[derive(Clone, Copy)]
pub enum Role {
    Signaling { takeover: bool },
    Media,
    Avrcp,
}

pub struct Channel {
    _session: Session,
    socket: PacketSocket,
    pending: Vec<u8>,
}

impl Channel {
    pub fn open(
        address: &CStr,
        psm: u16,
        role: Role,
        timeout: Duration,
    ) -> io::Result<(Self, u16)> {
        let (session, fd, mtu) = client::open(
            address,
            psm,
            matches!(role, Role::Signaling { takeover: true }),
            timeout,
        )?;
        socket::suppress_sigpipe(fd.as_fd())?;
        let channel = Self {
            _session: session,
            socket: PacketSocket {
                stream: UnixStream::from(fd),
                role,
            },
            pending: Vec::new(),
        };
        channel.socket.configure(mtu)?;
        Ok((channel, mtu))
    }

    pub fn send(&self, packet: &[u8]) -> io::Result<()> {
        self.socket.send(packet)
    }

    pub fn try_send_signaling(&self, packet: &[u8]) -> io::Result<bool> {
        match socket::write_ready(self.socket.stream.as_fd(), packet) {
            Ok(count) if count == packet.len() => Ok(true),
            // A second write would be forwarded as a different SDU.
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "partial Classic XPC signaling write",
            )),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    pub fn receive(&mut self, buffer: &mut [u8], timeout: Duration) -> io::Result<Option<usize>> {
        self.socket.receive(&mut self.pending, buffer, timeout)
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.socket.stream.as_fd()
    }

    pub fn read_avrcp(&self, buffer: &mut [u8]) -> io::Result<usize> {
        assert!(matches!(self.socket.role, Role::Avrcp));
        (&self.socket.stream).read(buffer)
    }

    pub fn live_media(&self) -> io::Result<LiveMedia<'_>> {
        self.socket.live_media()
    }

    pub fn has_buffered_signal(&self) -> io::Result<bool> {
        Ok(stream_packet_len(&self.pending)?.is_some())
    }
}

struct PacketSocket {
    stream: UnixStream,
    role: Role,
}

pub struct LiveMedia<'a>(&'a PacketSocket);

pub enum MediaReady {
    Empty,
    Pending,
    Stop,
}

#[derive(Clone, Copy)]
pub struct MediaWait<'a> {
    fd: BorrowedFd<'a>,
    deadline: Instant,
    probe: bool,
}

impl<'a> MediaWait<'a> {
    pub fn poll_interest(self) -> io::Result<(BorrowedFd<'a>, i32)> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Classic XPC media socket is not writable",
            ));
        }
        Ok((
            self.fd,
            if self.probe {
                0
            } else {
                poll_millis(remaining)
            },
        ))
    }
}

pub fn poll_millis(remaining: Duration) -> i32 {
    // Round up so a fractional millisecond doesn't wake before the deadline.
    remaining.as_nanos().div_ceil(1_000_000) as i32
}

pub struct MediaSubmission {
    pub sent: io::Result<bool>,
    pub gate_missed: bool,
}

impl LiveMedia<'_> {
    // Wait can also service capture, stop, and signaling. Only readiness for
    // the configured empty queue permits a write.
    pub fn send(
        &self,
        packet: &[u8],
        mut wait: impl FnMut(MediaWait<'_>) -> io::Result<MediaReady>,
    ) -> MediaSubmission {
        let fd = self.0.stream.as_fd();
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        let mut gate_missed = false;
        let sent = (|| {
            loop {
                match wait(MediaWait {
                    fd,
                    deadline,
                    probe: !gate_missed,
                })? {
                    MediaReady::Stop => return Ok(false),
                    MediaReady::Pending => gate_missed = true,
                    MediaReady::Empty => match self.0.write_packet(packet) {
                        Ok(()) => return Ok(true),
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            gate_missed = true
                        }
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        Err(error) => return Err(error),
                    },
                }
            }
        })();
        MediaSubmission { sent, gate_missed }
    }
}

impl PacketSocket {
    fn receive(
        &self,
        pending: &mut Vec<u8>,
        buffer: &mut [u8],
        timeout: Duration,
    ) -> io::Result<Option<usize>> {
        let deadline = Instant::now() + timeout;
        let mut chunk = [0; 4096];
        loop {
            if let Some(length) = stream_packet_len(pending)? {
                if length > buffer.len() {
                    return Err(io::Error::other("AVDTP frame exceeds L2CAP SDU size"));
                }
                buffer[..length].copy_from_slice(&pending[..length]);
                pending.drain(..length);
                return Ok(Some(length));
            }
            let read = if timeout.is_zero() {
                self.read_ready(&mut chunk)
            } else {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Ok(None);
                }
                self.stream.set_read_timeout(Some(remaining))?;
                (&self.stream).read(&mut chunk)
            };
            match read {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "Classic XPC L2CAP channel closed",
                    ));
                }
                Ok(length) => pending.extend_from_slice(&chunk[..length]),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Ok(None);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
    }

    fn read_ready(&self, buffer: &mut [u8]) -> io::Result<usize> {
        socket::read_ready(self.stream.as_fd(), buffer)
    }

    fn configure(&self, mtu: u16) -> io::Result<()> {
        self.stream.set_write_timeout(Some(REQUEST_TIMEOUT))?;
        if matches!(self.role, Role::Media | Role::Avrcp) {
            socket::configure_queue(self.stream.as_fd(), mtu).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("configure Classic XPC packet send queue: {error}"),
                )
            })?;
        }
        Ok(())
    }

    fn wait_writable(&self, timeout: Duration) -> io::Result<()> {
        socket::wait_writable(self.stream.as_fd(), timeout)
    }

    fn send(&self, packet: &[u8]) -> io::Result<()> {
        if matches!(self.role, Role::Media) {
            let started = tracing::enabled!(tracing::Level::TRACE).then(Instant::now);
            let ready = self.wait_writable(REQUEST_TIMEOUT);
            if let Some(started) = started {
                tracing::trace!(
                    elapsed_us = started.elapsed().as_micros(),
                    ok = ready.is_ok(),
                    "XPC media socket writable wait"
                );
            }
            ready?;
        }
        if matches!(self.role, Role::Avrcp) {
            self.wait_writable(REQUEST_TIMEOUT)?;
        }
        self.write_packet(packet)
    }

    fn live_media(&self) -> io::Result<LiveMedia<'_>> {
        assert!(matches!(self.role, Role::Media));
        // Live playback owns the media descriptor. AVDTP teardown keeps it
        // open after the pump stops, but never writes to it.
        self.stream.set_nonblocking(true)?;
        Ok(LiveMedia(self))
    }

    fn write_packet(&self, packet: &[u8]) -> io::Result<()> {
        // Never continue a short write: bluetoothd may have forwarded its
        // prefix as a complete SDU.
        if (&self.stream).write(packet)? != packet.len() {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "partial Classic XPC packet write",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
#[expect(
    clippy::unwrap_used,
    reason = "socket fixture setup and expected I/O outcomes are test assertions"
)]
mod tests {
    use super::*;
    use crate::audio::{
        encoder::ldac::{BitDepth, Bitrate, BitrateMode, ChannelMode, StreamEncoder},
        pcm::{SAMPLES_PER_BLOCK, SampleRate},
    };

    fn media_pair() -> (PacketSocket, UnixStream) {
        let (stream, peer) = UnixStream::pair().unwrap();
        let writer = PacketSocket {
            stream,
            role: Role::Media,
        };
        writer.configure(895).unwrap();
        peer.set_nonblocking(true).unwrap();
        (writer, peer)
    }

    #[test]
    fn pending_sdu_keeps_control_and_stop_ready_without_writing_media() {
        let (writer, mut sink) = media_pair();
        let (mut signal, mut peer) = UnixStream::pair().unwrap();
        let (mut wake, mut notify) = io::pipe().unwrap();
        writer.send(b"already queued").unwrap();
        let media = writer.live_media().unwrap();
        peer.write_all(b"C").unwrap();

        let submission = media.send(b"must not be written", |wait| {
            let (fd, timeout) = wait.poll_interest()?;
            match poll_live(wake.as_fd(), signal.as_fd(), false, Some(fd), timeout)? {
                SIGNAL => {
                    let mut command = [0];
                    signal.read_exact(&mut command)?;
                    signal.write_all(&command)?;
                    notify.write_all(b"S")?;
                    Ok(MediaReady::Pending)
                }
                WAKE => {
                    let mut stop = [0];
                    wake.read_exact(&mut stop)?;
                    Ok(MediaReady::Stop)
                }
                ready => panic!("unexpected readiness: {ready}"),
            }
        });
        assert!(!submission.sent.unwrap());
        let mut reply = [0];
        peer.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"C");
        let mut buf = [0; 895];
        let n = sink.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"already queued");
        assert_eq!(
            sink.read(&mut buf).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn pending_encoder_packet_resumes_after_empty_gate_exactly_once() {
        let (writer, mut sink) = media_pair();
        let media = writer.live_media().unwrap();
        let (signal, _peer) = UnixStream::pair().unwrap();
        let (wake, _notify) = io::pipe().unwrap();
        let mut encoder = StreamEncoder::new(
            895,
            SampleRate::default(),
            ChannelMode::default(),
            BitDepth::default(),
            BitrateMode::Fixed(Bitrate::DEFAULT),
        )
        .unwrap();
        let mut pcm = [0.0; SAMPLES_PER_BLOCK];
        let (mut seq, mut ts) = (0u16, 0u32);
        let mut previous = Vec::new();
        let mut buf = [0; 895];

        while seq < 3 {
            let Some(packet) = encoder.packet(&mut pcm).unwrap() else {
                continue;
            };
            assert_eq!(packet.bytes[2..4], seq.to_be_bytes());
            assert_eq!(packet.bytes[4..8], ts.to_be_bytes());
            let submission = media.send(packet.bytes, |wait| {
                let (fd, timeout) = wait.poll_interest()?;
                let ready = poll_live(wake.as_fd(), signal.as_fd(), false, Some(fd), timeout)?;
                if ready & MEDIA != 0 {
                    return Ok(MediaReady::Empty);
                }
                let n = sink.read(&mut buf)?;
                assert_eq!(&buf[..n], previous);
                Ok(MediaReady::Pending)
            });
            assert!(submission.sent.unwrap());
            assert_eq!(submission.gate_missed, seq != 0);
            previous = packet.bytes.to_vec();
            seq += 1;
            ts += packet.samples;
        }
        let n = sink.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], previous);
        assert_eq!(
            sink.read(&mut buf).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn expired_media_wait_times_out_even_when_probing() {
        let (writer, _sink) = media_pair();
        let wait = MediaWait {
            fd: writer.stream.as_fd(),
            deadline: Instant::now(),
            probe: true,
        };
        assert_eq!(
            wait.poll_interest().unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
    }

    #[test]
    fn signaling_poll_returns_without_waiting_for_the_rest_of_a_packet() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let watchdog = Duration::from_secs(2);
        stream.set_read_timeout(Some(watchdog)).unwrap();
        let socket = PacketSocket {
            stream,
            role: Role::Signaling { takeover: false },
        };
        let mut buffer = [0; 16];
        let mut pending = Vec::new();
        let report = [0x20, 0x0d, 0x04, 0x00, 0x28];
        peer.write_all(&report[..3]).unwrap();

        let start = Instant::now();
        assert_eq!(
            socket
                .receive(&mut pending, &mut buffer, Duration::ZERO)
                .unwrap(),
            None
        );
        assert!(
            start.elapsed() < watchdog,
            "the signaling read waited for bytes"
        );

        peer.write_all(&report[3..]).unwrap();
        assert_eq!(
            socket
                .receive(&mut pending, &mut buffer, Duration::ZERO)
                .unwrap(),
            Some(report.len())
        );
        assert_eq!(buffer[..report.len()], report);
    }

    #[test]
    fn media_socket_keeps_back_to_back_packets_separate_in_a_daemon_sized_read() {
        const MTU: usize = 895;
        let (stream, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(REQUEST_TIMEOUT)).unwrap();
        let writer = PacketSocket {
            stream,
            role: Role::Media,
        };
        writer.configure(MTU as u16).unwrap();

        // 660 kbps LDAC packets fit individually, but parts of two packets
        // fit in bluetoothd's one-MTU read when the previous packet is queued.
        let first = [0x11; 673];
        let second = [0x22; 673];
        writer.send(&first).unwrap();
        let ready = match writer.wait_writable(Duration::ZERO) {
            Ok(()) => true,
            Err(error) if error.kind() == io::ErrorKind::TimedOut => false,
            Err(error) => panic!("{error}"),
        };
        if ready {
            writer.send(&second).unwrap();
        }

        let mut sdu = [0; MTU];
        let size = peer.read(&mut sdu).unwrap();
        assert_eq!(
            size,
            first.len(),
            "one daemon read combined two media writes"
        );
        assert_eq!(&sdu[..size], first.as_slice());
        if !ready {
            writer.send(&second).unwrap();
        }
        let size = peer.read(&mut sdu).unwrap();
        assert_eq!(&sdu[..size], second.as_slice());
    }
}
