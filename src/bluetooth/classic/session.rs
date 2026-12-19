//! One process per Classic peer. CoreBluetooth keys channels by PSM on a
//! peer, but AVDTP requires two independent channels on the same PSM.
use super::Role;
use crate::stream_wake;
use rustix::{
    io::{FdFlags, fcntl_setfd},
    net::{
        RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
        SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
    },
};
use std::{
    env,
    ffi::CStr,
    io::{self, ErrorKind, IoSlice, IoSliceMut, Read, Write},
    mem::MaybeUninit,
    net::Shutdown,
    os::{
        fd::{BorrowedFd, OwnedFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

// Both ends run the same executable. Progress tags identify which operation
// was outstanding when the parent's channel-open deadline expired.
pub(super) const PUBLISH: u8 = b'P';
pub(super) const RELEASE: u8 = b'R';
pub(super) const OPEN: u8 = b'L';
const CHANNEL: u8 = b'C';
const FAILURE: u8 = b'E';

// ErrorKind has no stable numeric representation. Keep the SPI errors and
// transport errors distinct so playback can decide whether to reconnect.
const ERROR_KINDS: &[ErrorKind] = &[
    ErrorKind::Other,
    ErrorKind::PermissionDenied,
    ErrorKind::Unsupported,
    ErrorKind::InvalidData,
    ErrorKind::InvalidInput,
    ErrorKind::NotFound,
    ErrorKind::Interrupted,
    ErrorKind::TimedOut,
    ErrorKind::NotConnected,
    ErrorKind::BrokenPipe,
    ErrorKind::ConnectionAborted,
    ErrorKind::ConnectionReset,
    ErrorKind::ConnectionRefused,
    ErrorKind::HostUnreachable,
    ErrorKind::NetworkUnreachable,
    ErrorKind::NetworkDown,
    ErrorKind::UnexpectedEof,
    ErrorKind::WriteZero,
    ErrorKind::WouldBlock,
];

pub(super) fn send_failure(mut control: &UnixStream, error: &io::Error) -> io::Result<()> {
    let kind = ERROR_KINDS
        .iter()
        .position(|&kind| kind == error.kind())
        .unwrap_or(0);
    control.write_all(&[FAILURE, kind as u8])?;
    control.write_all(error.to_string().as_bytes())?;
    control.shutdown(Shutdown::Write)
}

pub(super) fn send_channel(
    control: &UnixStream,
    socket: BorrowedFd<'_>,
    mtu: u16,
) -> io::Result<()> {
    let [high, low] = mtu.to_be_bytes();
    send_with_socket(control, socket, &[CHANNEL, high, low])
}

fn send_with_socket(
    mut control: &UnixStream,
    socket: BorrowedFd<'_>,
    reply: &[u8],
) -> io::Result<()> {
    let mut storage = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut ancillary = SendAncillaryBuffer::new(&mut storage);
    let sockets = [socket];
    if !ancillary.push(SendAncillaryMessage::ScmRights(&sockets)) {
        return Err(io::Error::other("could not attach Classic channel socket"));
    }
    let sent = sendmsg(
        control,
        &[IoSlice::new(reply)],
        &mut ancillary,
        SendFlags::empty(),
    )?;
    if sent == 0 {
        return Err(ErrorKind::WriteZero.into());
    }
    control.write_all(&reply[sent..])
}

fn receive_tag(control: &UnixStream) -> io::Result<(u8, Option<OwnedFd>)> {
    let mut storage = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut ancillary = RecvAncillaryBuffer::new(&mut storage);
    let mut tag = [0];
    let message = recvmsg(
        control,
        &mut [IoSliceMut::new(&mut tag)],
        &mut ancillary,
        RecvFlags::empty(),
    )?;
    if message.bytes == 0 {
        return Err(io::ErrorKind::ConnectionReset.into());
    }
    if tag[0] != CHANNEL {
        return Ok((tag[0], None));
    }
    let Some(RecvAncillaryMessage::ScmRights(mut sockets)) = ancillary.drain().next() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "missing Classic channel socket",
        ));
    };
    let socket = sockets
        .next()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?;
    fcntl_setfd(&socket, FdFlags::CLOEXEC)?;
    Ok((CHANNEL, Some(socket)))
}

pub(super) struct Session {
    child: Child,
    control: UnixStream,
}

impl Session {
    pub(super) fn open(
        address: &CStr,
        psm: u16,
        role: &Role,
        timeout: Duration,
    ) -> io::Result<(Self, OwnedFd, u16)> {
        let deadline = Instant::now() + timeout;
        let (control, child_socket) = UnixStream::pair()?;
        // Darwin rejects SO_RCVTIMEO after the other end has closed. Install
        // it before spawn so a fast failure can still deliver its message.
        control.set_read_timeout(Some(stream_wake::STOP_CHECK_INTERVAL))?;
        let mut command = Command::new(env::current_exe()?);
        command
            .arg("classic-channel")
            .arg(address.to_str().map_err(io::Error::other)?)
            .arg(psm.to_string());
        if matches!(role, Role::Signaling { takeover: true }) {
            command.arg("--takeover");
        }
        let child = command
            .stdin(Stdio::from(OwnedFd::from(child_socket)))
            .stdout(Stdio::null())
            // Ctrl-C goes to the playback process first so it can send CLOSE.
            .process_group(0)
            .spawn()?;
        drop(command);
        let session = Self { child, control };
        let (fd, mtu) = receive(&session.control, role, deadline)?;
        Ok((session, fd, mtu))
    }
}

struct ReplyReader<'a> {
    control: &'a UnixStream,
    role: &'a Role,
    deadline: Instant,
    timeout: &'static str,
}

impl ReplyReader<'_> {
    // SO_RCVTIMEO is a cancellation checkpoint, including between partial
    // reads of the MTU, the error kind, and the error text.
    fn retry<T>(&self, mut read: impl FnMut() -> io::Result<T>) -> io::Result<T> {
        loop {
            self.role.check_stop()?;
            if Instant::now() >= self.deadline {
                return Err(io::Error::new(ErrorKind::TimedOut, self.timeout));
            }
            match read() {
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                result => return result,
            }
        }
    }

    // Read::read_exact would retry Interrupted from role.check_stop too.
    // Retain partial input, but return cancellation to the caller immediately.
    fn read_bytes<const N: usize>(&self) -> io::Result<[u8; N]> {
        let mut bytes = [0; N];
        let mut rest = &mut bytes[..];
        while !rest.is_empty() {
            let count = self.retry(|| (&*self.control).read(rest))?;
            if count == 0 {
                return Err(ErrorKind::UnexpectedEof.into());
            }
            rest = &mut rest[count..];
        }
        Ok(bytes)
    }
}

pub(super) fn receive(
    control: &UnixStream,
    role: &Role,
    deadline: Instant,
) -> io::Result<(OwnedFd, u16)> {
    let mut reader = ReplyReader {
        control,
        role,
        deadline,
        timeout: "Bluetooth Classic peer lookup timed out",
    };
    loop {
        let (tag, socket) = reader.retry(|| receive_tag(control))?;
        match tag {
            PUBLISH => reader.timeout = "macOS did not publish the headset audio device",
            RELEASE => reader.timeout = "macOS did not release the headset audio device",
            OPEN => reader.timeout = "Classic L2CAP channel open timed out",
            CHANNEL => {
                let socket = socket.ok_or(ErrorKind::InvalidData)?;
                return Ok((socket, u16::from_be_bytes(reader.read_bytes()?)));
            }
            FAILURE => {
                let [code] = reader.read_bytes()?;
                let kind = *ERROR_KINDS
                    .get(usize::from(code))
                    .ok_or(ErrorKind::InvalidData)?;
                // Keep the bytes across timeouts, even in the middle of a UTF-8 character.
                let mut bytes = Vec::new();
                reader.retry(|| (&*control).read_to_end(&mut bytes))?;
                let reason = String::from_utf8(bytes)
                    .map_err(|error| io::Error::new(ErrorKind::InvalidData, error))?;
                return Err(io::Error::new(kind, reason));
            }
            _ => {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "invalid Classic owner reply",
                ));
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.control.shutdown(Shutdown::Write);
        // Allow the owner to release its channel normally. Cancellation can
        // also arrive while CoreBluetooth is still opening the connection.
        // Even three sequential owner shutdowns must fit the TUI's two-second grace period.
        let deadline = Instant::now() + Duration::from_millis(500);
        loop {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bluetooth::REQUEST_TIMEOUT;
    use std::os::fd::AsFd;

    #[test]
    fn transferred_channel_survives_sender_close_and_preserves_mtu() -> io::Result<()> {
        let (control, mut owner) = UnixStream::pair()?;
        owner.write_all(&[PUBLISH, RELEASE, OPEN])?;
        let (channel, mut sink) = UnixStream::pair()?;
        send_channel(&owner, channel.as_fd(), 895)?;
        drop(channel);
        let (fd, mtu) = receive(&control, &Role::Media, Instant::now() + REQUEST_TIMEOUT)?;
        assert_eq!(mtu, 895);
        let mut stream = UnixStream::from(fd);
        stream.write_all(b"media")?;
        let mut data = [0; 5];
        sink.read_exact(&mut data)?;
        assert_eq!(&data, b"media");
        Ok(())
    }

    #[test]
    fn preserves_owner_error_classification() -> io::Result<()> {
        for kind in [
            ErrorKind::PermissionDenied,
            ErrorKind::Unsupported,
            ErrorKind::InvalidData,
            ErrorKind::InvalidInput,
            ErrorKind::TimedOut,
            ErrorKind::NotConnected,
            ErrorKind::Other,
        ] {
            let (control, owner) = UnixStream::pair()?;
            send_failure(&owner, &io::Error::new(kind, "channel setup failed"))?;
            let error = receive(&control, &Role::Media, Instant::now() + REQUEST_TIMEOUT)
                .err()
                .ok_or(ErrorKind::InvalidData)?;
            assert_eq!(error.kind(), kind);
            assert_eq!(error.to_string(), "channel setup failed");
        }
        Ok(())
    }

    #[test]
    fn delayed_mtu_and_failure_text_share_the_channel_deadline() -> io::Result<()> {
        let (control, mut owner) = UnixStream::pair()?;
        let (channel, _sink) = UnixStream::pair()?;
        control.set_read_timeout(Some(Duration::from_millis(5)))?;
        let [high, low] = 895_u16.to_be_bytes();
        send_with_socket(&owner, channel.as_fd(), &[CHANNEL, high])?;
        let delayed = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            owner.write_all(&[low])
        });
        let result = receive(&control, &Role::Media, Instant::now() + REQUEST_TIMEOUT);
        delayed
            .join()
            .map_err(|_| io::Error::other("owner panicked"))??;
        assert_eq!(result?.1, 895);

        let (control, mut owner) = UnixStream::pair()?;
        control.set_read_timeout(Some(Duration::from_millis(5)))?;
        owner.write_all(&[FAILURE, 0])?;
        owner.write_all(b"setup ")?;
        let delayed = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            owner.write_all(b"failed")
        });
        let result = receive(&control, &Role::Media, Instant::now() + REQUEST_TIMEOUT);
        delayed
            .join()
            .map_err(|_| io::Error::other("owner panicked"))??;
        assert!(result.is_err_and(
            |error| error.kind() == ErrorKind::Other && error.to_string() == "setup failed"
        ));
        Ok(())
    }

    #[test]
    fn stop_interrupts_partial_replies() -> io::Result<()> {
        use std::sync::{Arc, atomic::AtomicBool};
        let role = Role::Avrcp(Arc::new(AtomicBool::new(true)));
        let (control, _owner) = UnixStream::pair()?;
        let reader = ReplyReader {
            control: &control,
            role: &role,
            deadline: Instant::now() + REQUEST_TIMEOUT,
            timeout: "unused",
        };
        assert!(
            reader
                .read_bytes::<2>()
                .is_err_and(|error| error.kind() == ErrorKind::Interrupted)
        );
        Ok(())
    }

    #[test]
    fn timeout_identifies_the_last_setup_stage() -> io::Result<()> {
        for (stage, message) in [(PUBLISH, "publish"), (RELEASE, "release"), (OPEN, "L2CAP")] {
            let (control, mut owner) = UnixStream::pair()?;
            control.set_read_timeout(Some(Duration::from_millis(5)))?;
            owner.write_all(&[stage])?;
            let result = receive(
                &control,
                &Role::Media,
                Instant::now() + Duration::from_millis(30),
            );
            assert!(
                result.is_err_and(|error| error.kind() == ErrorKind::TimedOut
                    && error.to_string().contains(message))
            );
        }
        Ok(())
    }

    #[test]
    fn reports_owner_exit() -> io::Result<()> {
        let (control, owner) = UnixStream::pair()?;
        drop(owner);
        let error = receive(&control, &Role::Media, Instant::now() + REQUEST_TIMEOUT)
            .err()
            .ok_or(ErrorKind::InvalidData)?;
        assert_eq!(error.kind(), ErrorKind::ConnectionReset);
        Ok(())
    }
}
