use super::{
    super::{classic_xpc, public::PublicChannel},
    wire::stream_packet_len,
};
use crate::stream_wake;
use std::{
    io,
    os::fd::BorrowedFd,
    time::{Duration, Instant},
};

pub(super) trait Signaling {
    fn send(&self, packet: &[u8]) -> io::Result<()>;
    fn receive(&mut self, buffer: &mut [u8], timeout: Duration) -> io::Result<Option<usize>>;
}

pub(super) struct PublicSocket {
    channel: PublicChannel,
    mtu: u16,
}

impl PublicSocket {
    pub(super) fn new(channel: PublicChannel, mtu: u16) -> Self {
        Self { channel, mtu }
    }

    pub(super) fn check_open(&self) -> io::Result<()> {
        self.channel.check_open()
    }
}

impl Signaling for PublicSocket {
    fn send(&self, packet: &[u8]) -> io::Result<()> {
        self.channel.send(packet, packet_length(packet, self.mtu)?)
    }

    fn receive(&mut self, buffer: &mut [u8], timeout: Duration) -> io::Result<Option<usize>> {
        self.channel.receive(buffer, timeout)
    }
}

pub(super) struct ClassicSignaling {
    channel: classic_xpc::Channel,
    mtu: u16,
    frames: StreamFrames,
}

impl ClassicSignaling {
    pub(super) fn new(channel: classic_xpc::Channel, mtu: u16) -> Self {
        Self {
            channel,
            mtu,
            frames: StreamFrames::default(),
        }
    }

    pub(super) fn fd(&self) -> BorrowedFd<'_> {
        self.channel.fd()
    }

    pub(super) fn has_buffered_packet(&self) -> io::Result<bool> {
        Ok(stream_packet_len(&self.frames.pending)?.is_some())
    }

    pub(super) fn try_send(&self, packet: &[u8]) -> io::Result<bool> {
        packet_length(packet, self.mtu)?;
        self.channel.try_send_ready(packet)
    }
}

impl Signaling for ClassicSignaling {
    fn send(&self, packet: &[u8]) -> io::Result<()> {
        packet_length(packet, self.mtu)?;
        self.channel.send(packet)
    }

    fn receive(&mut self, buffer: &mut [u8], timeout: Duration) -> io::Result<Option<usize>> {
        self.frames.receive(buffer, timeout, |chunk, remaining| {
            self.channel.read(chunk, Some(remaining))
        })
    }
}

pub(super) fn packet_length(packet: &[u8], mtu: u16) -> io::Result<u16> {
    u16::try_from(packet.len())
        .ok()
        .filter(|&length| length <= mtu)
        .ok_or_else(|| io::Error::other("packet exceeds outgoing L2CAP MTU"))
}

#[derive(Default)]
struct StreamFrames {
    pending: Vec<u8>,
}

impl StreamFrames {
    fn receive(
        &mut self,
        buffer: &mut [u8],
        timeout: Duration,
        mut read: impl FnMut(&mut [u8], Duration) -> io::Result<usize>,
    ) -> io::Result<Option<usize>> {
        let deadline = Instant::now() + timeout;
        let mut chunk = [0; 4096];
        loop {
            if let Some(length) = stream_packet_len(&self.pending)? {
                if length > buffer.len() {
                    return Err(io::Error::other("AVDTP frame exceeds L2CAP SDU size"));
                }
                buffer[..length].copy_from_slice(&self.pending[..length]);
                self.pending.drain(..length);
                return Ok(Some(length));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() && !timeout.is_zero() {
                return Ok(None);
            }
            let slice = remaining.min(stream_wake::STOP_CHECK_INTERVAL);
            match read(&mut chunk, slice) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "Classic XPC L2CAP channel closed",
                    ));
                }
                Ok(length) => self.pending.extend_from_slice(&chunk[..length]),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    stream_wake::check_stop()?;
                    if slice == remaining {
                        return Ok(None);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                    stream_wake::check_stop()?
                }
                Err(error) => return Err(error),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Write,
        os::{fd::AsFd, unix::net::UnixStream},
    };

    #[test]
    fn signaling_poll_reassembles_partial_packets_and_preserves_following_frames() -> io::Result<()>
    {
        let (stream, mut peer) = UnixStream::pair()?;
        let watchdog = Duration::from_secs(2);
        stream.set_read_timeout(Some(watchdog))?;
        let mut buffer = [0; 16];
        let mut frames = StreamFrames::default();
        let report = [0x20, 0x0d, 0x04, 0x00, 0x28];
        let start_reply = [0x32, 0x07];

        let read = |chunk: &mut [u8], remaining: Duration| {
            assert!(remaining.is_zero());
            classic_xpc::read_ready(stream.as_fd(), chunk)
        };
        peer.write_all(&report[..3])?;
        let start = Instant::now();
        assert_eq!(frames.receive(&mut buffer, Duration::ZERO, read)?, None);
        assert!(
            start.elapsed() < watchdog,
            "the signaling read waited for bytes"
        );

        peer.write_all(&[&report[3..], &start_reply].concat())?;
        assert_eq!(
            frames.receive(&mut buffer, Duration::ZERO, read)?,
            Some(report.len())
        );
        assert_eq!(buffer[..report.len()], report);
        assert_eq!(
            frames.receive(&mut buffer, Duration::ZERO, |_, _| {
                panic!("a buffered packet should not read from the socket")
            })?,
            Some(start_reply.len())
        );
        assert_eq!(buffer[..start_reply.len()], start_reply);
        Ok(())
    }
}
