mod client;
mod session;
mod socket;

use super::REQUEST_TIMEOUT;
use crate::stream_wake;
use session::Session;
#[cfg(test)]
pub(super) use socket::read_ready;
pub(super) use socket::{MEDIA, MediaInterest, SIGNAL, WAKE, poll_live};
use std::{
    ffi::CStr,
    io::{self, Read, Write},
    os::{
        fd::{AsFd, BorrowedFd},
        unix::net::UnixStream,
    },
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

pub(super) enum Role {
    Signaling { takeover: bool },
    Media,
    Avrcp(Arc<AtomicBool>),
}

impl Role {
    fn check_stop(&self) -> io::Result<()> {
        if let Self::Avrcp(stopping) = self
            && stopping.load(Ordering::Acquire)
        {
            return Err(io::ErrorKind::Interrupted.into());
        }
        stream_wake::check_stop()
    }
}

pub(super) struct Channel {
    _session: Session,
    socket: PacketSocket,
}

impl Channel {
    pub(super) fn open(
        address: &CStr,
        psm: u16,
        role: Role,
        timeout: Duration,
    ) -> io::Result<(Self, u16)> {
        role.check_stop()?;
        let (session, fd, mtu) = client::open(address, psm, &role, timeout)?;
        socket::suppress_sigpipe(fd.as_fd())?;
        let channel = Self {
            _session: session,
            socket: PacketSocket {
                stream: UnixStream::from(fd),
                role,
            },
        };
        channel.socket.configure(mtu)?;
        Ok((channel, mtu))
    }

    pub(super) fn send(&self, packet: &[u8]) -> io::Result<()> {
        if matches!(self.socket.role, Role::Signaling { .. }) {
            // Even after stop, give CLOSE or ABORT a chance to leave immediately.
            let deadline = Instant::now() + REQUEST_TIMEOUT;
            while !self.try_send_ready(packet)? {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                self.socket.wait_writable(remaining)?;
            }
            return Ok(());
        }
        self.socket.send(packet)
    }

    pub(super) fn try_send_ready(&self, packet: &[u8]) -> io::Result<bool> {
        if !socket::is_writable(self.socket.stream.as_fd())? {
            return Ok(false);
        }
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

    pub(super) fn read(&self, buffer: &mut [u8], timeout: Option<Duration>) -> io::Result<usize> {
        self.socket.read(buffer, timeout)
    }

    pub(super) fn fd(&self) -> BorrowedFd<'_> {
        self.socket.stream.as_fd()
    }

    pub(super) fn enable_live_media(&self) -> io::Result<()> {
        // Live playback owns the media descriptor. Teardown keeps it open
        // after playback stops and no longer writes to it.
        self.socket.stream.set_nonblocking(true)
    }

    pub(super) fn send_live(
        &self,
        packet: &[u8],
        wait: impl FnMut(MediaWait<'_>) -> io::Result<MediaReady>,
    ) -> MediaSubmission {
        self.socket.send_live(packet, wait)
    }
}

struct PacketSocket {
    stream: UnixStream,
    role: Role,
}

pub(super) enum MediaReady {
    Empty,
    Pending,
    Stop,
}

#[derive(Clone, Copy)]
pub(super) struct MediaWait<'a> {
    fd: BorrowedFd<'a>,
    deadline: Instant,
    probe: bool,
}

impl<'a> MediaWait<'a> {
    pub(super) fn poll_interest(self) -> io::Result<(BorrowedFd<'a>, i32)> {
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

pub(super) fn poll_millis(remaining: Duration) -> i32 {
    // Round up so a fractional millisecond doesn't wake before the deadline.
    remaining.as_nanos().div_ceil(1_000_000) as i32
}

pub(super) struct MediaSubmission {
    pub(super) sent: io::Result<bool>,
    pub(super) gate_missed: bool,
}

impl PacketSocket {
    // Wait can also service capture, stop, and signaling. Only readiness for
    // the configured empty queue permits a write.
    fn send_live(
        &self,
        packet: &[u8],
        mut wait: impl FnMut(MediaWait<'_>) -> io::Result<MediaReady>,
    ) -> MediaSubmission {
        let fd = self.stream.as_fd();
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
                    MediaReady::Empty => match self.write_packet(packet) {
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

    fn read(&self, buffer: &mut [u8], timeout: Option<Duration>) -> io::Result<usize> {
        if let Some(timeout) = timeout {
            if timeout.is_zero() {
                return socket::read_ready(self.stream.as_fd(), buffer);
            }
            self.stream.set_read_timeout(Some(timeout))?;
        }
        (&self.stream).read(buffer)
    }

    fn configure(&self, mtu: u16) -> io::Result<()> {
        if matches!(self.role, Role::Avrcp(_)) {
            self.stream.set_nonblocking(true)?;
        } else {
            self.stream.set_write_timeout(Some(REQUEST_TIMEOUT))?;
        }
        socket::configure_queue(self.stream.as_fd(), mtu).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("configure Classic XPC packet send queue: {error}"),
            )
        })
    }

    fn wait_writable(&self, timeout: Duration) -> io::Result<()> {
        socket::wait_writable(self.stream.as_fd(), timeout, &self.role)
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
        if matches!(self.role, Role::Avrcp(_)) {
            self.wait_writable(REQUEST_TIMEOUT)?;
        }
        self.write_packet(packet)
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
        writer.stream.set_nonblocking(true).unwrap();
        peer.write_all(b"C").unwrap();

        let submission = writer.send_live(b"must not be written", |wait| {
            let (fd, timeout) = wait.poll_interest()?;
            match poll_live(
                wake.as_fd(),
                signal.as_fd(),
                false,
                MediaInterest::Writable(fd),
                timeout,
            )? {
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
        writer.stream.set_nonblocking(true).unwrap();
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
            let submission = writer.send_live(packet.bytes, |wait| {
                let (fd, timeout) = wait.poll_interest()?;
                let ready = poll_live(
                    wake.as_fd(),
                    signal.as_fd(),
                    false,
                    MediaInterest::Writable(fd),
                    timeout,
                )?;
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
    fn avrcp_stop_takes_priority_over_channel_open_and_writable_socket() -> io::Result<()> {
        let stopping = Arc::new(AtomicBool::new(false));
        let (stream, mut peer) = UnixStream::pair()?;
        let writer = PacketSocket {
            stream,
            role: Role::Avrcp(Arc::clone(&stopping)),
        };
        writer.configure(895)?;
        let (sender, receiver) = std::sync::mpsc::channel();
        assert!(sender.send(()).is_ok());
        stopping.store(true, Ordering::Release);
        let opened = session::receive(
            &receiver,
            Instant::now() + REQUEST_TIMEOUT,
            &writer.role,
            "open",
        );
        assert!(opened.is_err_and(|error| error.kind() == io::ErrorKind::Interrupted));
        assert!(
            writer
                .send(b"volume")
                .is_err_and(|error| error.kind() == io::ErrorKind::Interrupted)
        );
        peer.set_nonblocking(true)?;
        assert!(
            peer.read(&mut [0])
                .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
        );
        Ok(())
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

    #[test]
    fn signaling_socket_keeps_back_to_back_packets_separate_in_a_daemon_sized_read() {
        const MTU: usize = 672;
        let (stream, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(REQUEST_TIMEOUT)).unwrap();
        let writer = PacketSocket {
            stream,
            role: Role::Signaling { takeover: false },
        };
        writer.configure(MTU as u16).unwrap();

        let delay_accept = [0x52, 0x0d];
        let open = [0x50, 0x06, 0x08];
        assert!(socket::is_writable(writer.stream.as_fd()).unwrap());
        assert_eq!(
            socket::write_ready(writer.stream.as_fd(), &delay_accept).unwrap(),
            delay_accept.len()
        );
        assert!(
            !socket::is_writable(writer.stream.as_fd()).unwrap(),
            "signaling socket stayed writable while the previous SDU was unread"
        );

        let mut sdu = [0; MTU];
        let size = peer.read(&mut sdu).unwrap();
        assert_eq!(&sdu[..size], delay_accept.as_slice());
        assert!(socket::is_writable(writer.stream.as_fd()).unwrap());
        assert_eq!(
            socket::write_ready(writer.stream.as_fd(), &open).unwrap(),
            open.len()
        );
        let size = peer.read(&mut sdu).unwrap();
        assert_eq!(&sdu[..size], open.as_slice());
    }
}
