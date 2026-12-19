use super::poll_millis;
use crate::stream_wake;
use libc::{c_int, pollfd, socklen_t};
use std::{
    io,
    os::fd::{AsRawFd, BorrowedFd},
    time::{Duration, Instant},
};

pub(super) fn suppress_sigpipe(fd: BorrowedFd<'_>) -> io::Result<()> {
    set_option(fd, libc::SO_NOSIGPIPE, 1)
}

pub(super) fn configure_queue(fd: BorrowedFd<'_>, mtu: u16) -> io::Result<()> {
    set_option(fd, libc::SO_SNDBUF, c_int::from(mtu))?;
    let mut capacity: c_int = 0;
    let mut length = size_of::<c_int>() as socklen_t;
    // SAFETY: The borrowed socket is live and both output pointers are writable.
    syscall_status(unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&raw mut capacity).cast(),
            &mut length,
        )
    })?;
    // bluetoothd forwards each MTU-sized read as an SDU. Only permit a
    // writable notification when the entire send buffer is available.
    set_option(fd, libc::SO_SNDLOWAT, capacity)
}

fn set_option(fd: BorrowedFd<'_>, option: c_int, value: c_int) -> io::Result<()> {
    // SAFETY: The borrowed socket is live and each caller selects an integer option.
    syscall_status(unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            option,
            (&raw const value).cast(),
            size_of::<c_int>() as socklen_t,
        )
    })
}

fn syscall_status(result: c_int) -> io::Result<()> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn poll(descriptors: &mut [pollfd], timeout: c_int) -> io::Result<c_int> {
    // SAFETY: The array remains live and writable for its stated length.
    let count = unsafe {
        libc::poll(
            descriptors.as_mut_ptr(),
            descriptors.len() as libc::nfds_t,
            timeout,
        )
    };
    syscall_status(count)?;
    Ok(count)
}

pub(in crate::bluetooth) const WAKE: u8 = 1;
pub(in crate::bluetooth) const SIGNAL: u8 = 2;
pub(in crate::bluetooth) const MEDIA: u8 = 4;

#[derive(Clone, Copy)]
pub(in crate::bluetooth) enum MediaInterest<'a> {
    Skip,
    Idle(BorrowedFd<'a>),
    Writable(BorrowedFd<'a>),
}

pub(in crate::bluetooth) fn poll_live(
    wake: BorrowedFd<'_>,
    signal: BorrowedFd<'_>,
    writing: bool,
    media: MediaInterest<'_>,
    timeout: c_int,
) -> io::Result<u8> {
    let (media_fd, media_events) = match media {
        MediaInterest::Skip => (-1, 0),
        // Tap can sleep indefinitely between blocks. Watch for a disconnect
        // without waking every time the send queue is empty.
        MediaInterest::Idle(fd) => (fd.as_raw_fd(), libc::POLLHUP),
        MediaInterest::Writable(fd) => (fd.as_raw_fd(), libc::POLLOUT),
    };
    let mut descriptors = [
        pollfd {
            fd: wake.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        pollfd {
            fd: signal.as_raw_fd(),
            events: if writing { libc::POLLOUT } else { libc::POLLIN },
            revents: 0,
        },
        pollfd {
            fd: media_fd,
            events: media_events,
            revents: 0,
        },
    ];
    poll(&mut descriptors, timeout)?;
    let mut ready = 0;
    for (descriptor, bit) in descriptors.into_iter().zip([WAKE, SIGNAL, MEDIA]) {
        if descriptor.revents & libc::POLLNVAL != 0 {
            return Err(io::Error::from_raw_os_error(libc::EBADF));
        }
        if descriptor.revents & (libc::POLLERR | libc::POLLHUP) != 0 {
            if bit != SIGNAL {
                return Err(io::Error::from_raw_os_error(libc::EPIPE));
            }
            // A final peer command can arrive with a hangup.
            ready |= SIGNAL;
        }
        if descriptor.revents & descriptor.events != 0 {
            ready |= bit;
        }
    }
    Ok(ready)
}

pub(super) fn is_writable(fd: BorrowedFd<'_>) -> io::Result<bool> {
    let mut descriptor = pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    loop {
        match poll(std::slice::from_mut(&mut descriptor), 0) {
            Ok(0) => return Ok(false),
            Ok(_) => {
                if descriptor.revents & libc::POLLNVAL != 0 {
                    return Err(io::Error::from_raw_os_error(libc::EBADF));
                }
                if descriptor.revents & (libc::POLLERR | libc::POLLHUP) != 0 {
                    return Err(io::Error::from_raw_os_error(libc::EPIPE));
                }
                return Ok(descriptor.revents & libc::POLLOUT != 0);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
}

pub(super) fn wait_writable(
    fd: BorrowedFd<'_>,
    timeout: Duration,
    check_stop: impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    let mut descriptor = pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    let deadline = Instant::now() + timeout;
    let count = loop {
        check_stop()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        let millis = poll_millis(remaining.min(stream_wake::STOP_CHECK_INTERVAL));
        match poll(std::slice::from_mut(&mut descriptor), millis) {
            Ok(0) if Instant::now() < deadline => continue,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                if Instant::now() >= deadline {
                    break 0;
                }
            }
            result => break result?,
        }
    };
    check_stop()?;
    let code = if count == 0 {
        libc::ETIMEDOUT
    } else if descriptor.revents & libc::POLLNVAL != 0 {
        libc::EBADF
    } else if descriptor.revents & (libc::POLLERR | libc::POLLHUP) != 0 {
        libc::EPIPE
    } else if descriptor.revents & libc::POLLOUT != 0 {
        return Ok(());
    } else {
        libc::EIO
    };
    Err(io::Error::from_raw_os_error(code))
}

pub(super) fn read_timeout(
    fd: BorrowedFd<'_>,
    bytes: &mut [u8],
    timeout: Duration,
) -> io::Result<usize> {
    // Darwin can reject SO_RCVTIMEO after hangup. Let recv drain a final
    // packet and report EOF even when poll also signals POLLHUP.
    if !timeout.is_zero() {
        let mut descriptor = pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        if poll(std::slice::from_mut(&mut descriptor), poll_millis(timeout))? == 0 {
            return Err(io::ErrorKind::TimedOut.into());
        }
    }
    read_ready(fd, bytes)
}

pub(in crate::bluetooth) fn read_ready(fd: BorrowedFd<'_>, bytes: &mut [u8]) -> io::Result<usize> {
    // SAFETY: The borrowed socket is live and the slice is writable for its length.
    let count = unsafe {
        libc::recv(
            fd.as_raw_fd(),
            bytes.as_mut_ptr().cast(),
            bytes.len(),
            libc::MSG_DONTWAIT,
        )
    };
    io_count(count)
}

pub(super) fn write_ready(fd: BorrowedFd<'_>, bytes: &[u8]) -> io::Result<usize> {
    let fd = fd.as_raw_fd();
    // SAFETY: fd is live, and this signaling owner is the only user of its I/O mode.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    syscall_status(flags)?;
    // SAFETY: F_SETFL accepts one c_int argument. On Darwin we need O_NONBLOCK
    // for this write, then restore the flags for blocking signaling operations.
    syscall_status(unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) })?;
    // SAFETY: The slice remains readable for its length for the duration of send.
    let sent = io_count(unsafe { libc::send(fd, bytes.as_ptr().cast(), bytes.len(), 0) });
    // SAFETY: fd is still live and flags are the ones previously returned by F_GETFL.
    syscall_status(unsafe { libc::fcntl(fd, libc::F_SETFL, flags) })?;
    sent
}

fn io_count(count: isize) -> io::Result<usize> {
    if count < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(count as usize)
    }
}
