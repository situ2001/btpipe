use super::{SOCKET, VERSION, poll};
use rustix::{
    io::{Errno, FdFlags, fcntl_setfd},
    net::{self, AddressFamily, SocketAddrUnix, SocketType},
};
use std::{
    io::{self, Read, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::Path,
    time::Duration,
};

const CONNECT_TIMEOUT: Duration = Duration::from_millis(100);

fn connect(path: &Path) -> io::Result<UnixStream> {
    let address = SocketAddrUnix::new(path)?;
    let stream = UnixStream::from(net::socket(AddressFamily::UNIX, SocketType::STREAM, None)?);
    fcntl_setfd(&stream, FdFlags::CLOEXEC)?;
    stream.set_nonblocking(true)?;
    match net::connect(&stream, &address) {
        Ok(()) => {}
        Err(Errno::INPROGRESS) => {
            let mut writable = [libc::pollfd {
                fd: stream.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            }];
            if poll(&mut writable, Some(CONNECT_TIMEOUT))? == 0 {
                return Err(io::ErrorKind::TimedOut.into());
            }
            if let Some(error) = stream.take_error()? {
                return Err(error);
            }
        }
        Err(error) => return Err(error.into()),
    }
    Ok(stream)
}

pub(super) fn ping(path: &Path) -> io::Result<bool> {
    let mut stream = connect(path)?;
    // A status query can trigger launchd to start the helper.
    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
    stream.write_all(b"?")?;
    stream.set_nonblocking(false)?;
    let mut version = [0; VERSION.len()];
    stream.read_exact(&mut version)?;
    Ok(version == VERSION)
}

/// One connection owns one suppression request. A failed write closes the
/// connection so the helper can release it even if the release byte was lost.
pub(crate) struct Suppressor {
    stream: UnixStream,
    suppressed: bool,
}

impl Suppressor {
    pub(crate) fn connect() -> io::Result<Self> {
        Ok(Self::from_stream(connect(Path::new(SOCKET))?))
    }

    pub(crate) fn from_stream(stream: UnixStream) -> Self {
        Self {
            stream,
            suppressed: false,
        }
    }

    pub(crate) fn set_suppressed(&mut self, enabled: bool) -> io::Result<()> {
        if self.suppressed != enabled {
            self.stream.write_all(if enabled { b"1" } else { b"0" })?;
            self.suppressed = enabled;
        }
        Ok(())
    }
}

impl Drop for Suppressor {
    fn drop(&mut self) {
        let _ = self.set_suppressed(false);
    }
}
