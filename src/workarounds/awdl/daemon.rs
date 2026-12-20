use super::{
    VERSION,
    interfaces::{InterfaceOps, Interfaces, SystemInterfaces},
    poll,
};
use crate::stream_wake;
use std::{
    io::{self, Read, Write},
    mem::MaybeUninit,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
        unix::net::{UnixListener, UnixStream},
    },
    time::{Duration, Instant},
};

const RECHECK_INTERVAL: Duration = Duration::from_millis(500);
const IDLE_GRACE: Duration = Duration::from_secs(15);

pub(crate) fn run_daemon() -> io::Result<()> {
    let stop = stream_wake::watch_stop()?;
    let listener = Listener::adopt(launchd_socket()?)?;
    let routes = route_socket()?;
    let ops = SystemInterfaces::new()?;
    listener.serve(ops, routes.as_fd(), stop.fd(), IDLE_GRACE)
}

#[link(name = "System")]
unsafe extern "C" {
    fn launch_activate_socket(
        name: *const libc::c_char,
        fds: *mut *mut libc::c_int,
        count: *mut libc::size_t,
    ) -> libc::c_int;
}

fn launchd_socket() -> io::Result<UnixListener> {
    let mut fds = std::ptr::null_mut();
    let mut count = 0;
    // SAFETY: The socket name is NUL-terminated and both outputs are writable.
    let error = unsafe { launch_activate_socket(c"Listener".as_ptr(), &mut fds, &mut count) };
    if error != 0 {
        return Err(io::Error::from_raw_os_error(error));
    }

    let mut sockets = (0..count).map(|index| {
        // SAFETY: On success launchd transfers count descriptors. Each entry
        // is read once and has a single owner before we free the array.
        unsafe { OwnedFd::from_raw_fd(*fds.add(index)) }
    });
    let listener = sockets.next();
    sockets.for_each(drop);
    // SAFETY: launch_activate_socket allocates this array for the caller to free.
    unsafe { libc::free(fds.cast()) };
    listener
        .map(UnixListener::from)
        .ok_or_else(|| io::Error::other("launchd supplied no socket for Listener"))
}

fn route_socket() -> io::Result<OwnedFd> {
    // SAFETY: socket takes only integer arguments and returns a fresh fd on success.
    let raw = unsafe { libc::socket(libc::PF_ROUTE, libc::SOCK_RAW, 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: We take sole ownership of the successful socket call's descriptor.
    let routes = unsafe { OwnedFd::from_raw_fd(raw) };
    rustix::io::ioctl_fionbio(&routes, true)?;
    Ok(routes)
}

struct Listener {
    socket: UnixListener,
    #[cfg(test)]
    owned_path: Option<std::path::PathBuf>,
}

impl Listener {
    fn adopt(socket: UnixListener) -> io::Result<Self> {
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            #[cfg(test)]
            owned_path: None,
        })
    }

    fn serve(
        &self,
        ops: impl InterfaceOps,
        routes: BorrowedFd<'_>,
        stop: BorrowedFd<'_>,
        idle_grace: Duration,
    ) -> io::Result<()> {
        let mut state = Suppression::new(ops);
        let mut clients = Vec::<Client>::new();
        let mut descriptors = Vec::new();
        let mut idle_deadline = None;
        loop {
            // Unrelated route notifications must not restart the idle grace period.
            let timeout = if clients.is_empty() && state.active == 0 {
                let deadline = idle_deadline.get_or_insert_with(|| Instant::now() + idle_grace);
                Some(deadline.saturating_duration_since(Instant::now()))
            } else {
                idle_deadline = None;
                state.timeout()
            };
            descriptors.clear();
            descriptors.extend([
                readable(stop),
                readable(routes),
                readable(self.socket.as_fd()),
            ]);
            descriptors.extend(clients.iter().map(|client| readable(client.stream.as_fd())));
            match poll(&mut descriptors, timeout) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            let [shutdown, route, incoming, peers @ ..] = &descriptors[..] else {
                unreachable!("stop, routes and listener are always polled");
            };
            if shutdown.revents != 0 {
                return Ok(());
            }
            if route.revents != 0 {
                state.read_route(routes)?;
            }
            // Process existing clients before accepting new ones. The descriptor
            // list is in the same order as the clients at the start of this poll.
            let mut events = peers.iter();
            clients.retain_mut(|client| {
                let Some(event) = events.next() else {
                    unreachable!("one descriptor per client");
                };
                event.revents == 0 || state.service(client)
            });
            // A client can queue between poll timing out and the idle check.
            let expired = idle_deadline.is_some_and(|deadline| Instant::now() >= deadline);
            if incoming.revents != 0 || expired {
                match self.accept()? {
                    Some(client) => clients.push(client),
                    None if expired => return Ok(()),
                    None => {}
                }
            }
            state.recheck_if_due();
        }
    }

    fn accept(&self) -> io::Result<Option<Client>> {
        loop {
            match self.socket.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(true)?;
                    return Ok(Some(Client {
                        stream,
                        active: false,
                    }));
                }
                Err(error) => match error.kind() {
                    io::ErrorKind::WouldBlock => return Ok(None),
                    io::ErrorKind::ConnectionAborted | io::ErrorKind::Interrupted => continue,
                    _ => return Err(error),
                },
            }
        }
    }
}

fn readable(descriptor: BorrowedFd<'_>) -> libc::pollfd {
    libc::pollfd {
        fd: descriptor.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    }
}

struct Client {
    stream: UnixStream,
    active: bool,
}

struct Suppression<Ops: InterfaceOps> {
    interfaces: Interfaces<Ops>,
    active: usize,
    recheck_at: Instant,
}

impl<Ops: InterfaceOps> Suppression<Ops> {
    fn new(ops: Ops) -> Self {
        Self {
            interfaces: Interfaces::new(ops),
            active: 0,
            recheck_at: Instant::now(),
        }
    }

    fn set_active(&mut self, client: &mut Client, active: bool) {
        if client.active == active {
            return;
        }
        client.active = active;
        if active {
            self.active += 1;
            if self.active == 1 {
                self.interfaces.suppress();
                self.recheck_at = Instant::now() + RECHECK_INTERVAL;
            }
        } else {
            self.active -= 1;
            if self.active == 0 {
                self.interfaces.restore();
            }
        }
    }

    /// Process one command per ready client. EOF and failed replies both
    /// relinquish the connection's request before the socket is discarded.
    fn service(&mut self, client: &mut Client) -> bool {
        let mut command = [0];
        let connected = match client.stream.read_exact(&mut command) {
            Ok(()) => match command[0] {
                b'1' | b'0' => {
                    self.set_active(client, command[0] == b'1');
                    true
                }
                b'?' => client.stream.write_all(VERSION).is_ok(),
                _ => true,
            },
            Err(error) => error.kind() == io::ErrorKind::WouldBlock,
        };
        if !connected {
            self.set_active(client, false);
        }
        connected
    }

    fn read_route(&self, routes: BorrowedFd<'_>) -> io::Result<()> {
        // PF_ROUTE uses a 16-bit message length. Only initialize the bytes read.
        let mut buffer = [MaybeUninit::uninit(); u16::MAX as usize];
        match rustix::io::read(routes, &mut buffer) {
            Ok((bytes, _)) => self.interfaces.route_message(bytes),
            Err(rustix::io::Errno::AGAIN | rustix::io::Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    fn timeout(&self) -> Option<Duration> {
        (self.active != 0).then(|| self.recheck_at.saturating_duration_since(Instant::now()))
    }

    // Keep a deadline across unrelated wakeups so route traffic cannot
    // indefinitely postpone the fallback check.
    fn recheck_if_due(&mut self) {
        if self.active != 0 && Instant::now() >= self.recheck_at {
            self.interfaces.recheck();
            self.recheck_at = Instant::now() + RECHECK_INTERVAL;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workarounds::awdl::client;
    use std::{
        cell::Cell, ffi::CStr, fs, os::unix::net::UnixDatagram, path::Path, sync::mpsc, thread,
    };

    const WAIT: Duration = Duration::from_secs(2);

    impl Listener {
        fn bind(path: &Path) -> io::Result<Self> {
            let mut listener = Self::adopt(UnixListener::bind(path)?)?;
            listener.owned_path = Some(path.to_owned());
            Ok(listener)
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            if let Some(path) = &self.owned_path {
                let _ = fs::remove_file(path);
            }
        }
    }

    struct Mock {
        flags: [Cell<bool>; 2],
        changes: mpsc::Sender<(usize, bool)>,
    }

    fn mock_interfaces() -> (Mock, mpsc::Receiver<(usize, bool)>) {
        let (changes, events) = mpsc::channel();
        let mock = Mock {
            flags: [Cell::new(true), Cell::new(true)],
            changes,
        };
        (mock, events)
    }

    impl InterfaceOps for Mock {
        fn index(&self, name: &CStr) -> io::Result<u32> {
            match name.to_bytes() {
                b"awdl0" => Ok(1),
                b"nan0" => Ok(2),
                _ => panic!("unexpected interface {name:?}"),
            }
        }

        fn is_up(&self, name: &CStr) -> io::Result<bool> {
            Ok(self.flags[self.index(name)? as usize - 1].get())
        }

        fn set_up(&self, name: &CStr, up: bool) -> io::Result<()> {
            let index = self.index(name)? as usize;
            if self.flags[index - 1].replace(up) != up {
                self.changes.send((index, up)).map_err(io::Error::other)?;
            }
            Ok(())
        }
    }

    fn request(stream: &mut UnixStream, commands: &[u8]) -> io::Result<()> {
        // The version reply acknowledges all previous bytes on this connection.
        stream.write_all(commands)?;
        stream.write_all(b"?")?;
        let mut reply = [0; VERSION.len()];
        stream.read_exact(&mut reply)?;
        assert_eq!(&reply, b"v1\n");
        Ok(())
    }

    #[test]
    fn socket_requests_are_per_client_and_eof_releases_the_last_request() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("awdl.sock");
        let listener = Listener::bind(&path)?;
        let (mock, events) = mock_interfaces();
        let expect_flags = |up| -> io::Result<()> {
            for index in [1, 2] {
                assert_eq!(
                    events.recv_timeout(WAIT).map_err(io::Error::other)?,
                    (index, up)
                );
            }
            Ok(())
        };

        thread::scope(|scope| -> io::Result<()> {
            let (stop, wake) = UnixStream::pair()?;
            let (routes, _sender) = UnixDatagram::pair()?;
            let daemon =
                scope.spawn(move || listener.serve(mock, routes.as_fd(), stop.as_fd(), IDLE_GRACE));
            assert!(client::ping(&path)?);

            let mut first = UnixStream::connect(&path)?;
            let mut second = UnixStream::connect(&path)?;
            first.set_read_timeout(Some(WAIT))?;
            second.set_read_timeout(Some(WAIT))?;
            request(&mut first, b"11")?;
            expect_flags(false)?;
            request(&mut second, b"1")?;
            request(&mut first, b"00")?;
            assert!(matches!(events.try_recv(), Err(mpsc::TryRecvError::Empty)));
            request(&mut second, b"0")?;
            expect_flags(true)?;

            request(&mut first, b"1")?;
            expect_flags(false)?;
            drop(first);
            expect_flags(true)?;

            request(&mut second, b"1")?;
            expect_flags(false)?;
            drop(wake);
            daemon
                .join()
                .map_err(|_| io::Error::other("daemon panicked"))??;
            expect_flags(true)?;
            assert!(!path.try_exists()?);
            Ok(())
        })
    }

    #[test]
    fn idle_exit_preserves_the_activated_socket_for_the_next_client() -> io::Result<()> {
        const GRACE: Duration = Duration::from_millis(50);
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("listener.sock");
        let owner = UnixListener::bind(&path)?;
        let listener = Listener::adopt(owner.try_clone()?)?;
        let (mock, events) = mock_interfaces();
        // As with launchd, the first client queues before the helper starts.
        let mut client = UnixStream::connect(&path)?;
        client.set_read_timeout(Some(WAIT))?;

        thread::scope(|scope| -> io::Result<()> {
            let (stop, _wake) = UnixStream::pair()?;
            let (routes, _sender) = UnixDatagram::pair()?;
            let (finished, result) = mpsc::channel();
            scope.spawn(move || {
                let exit = listener.serve(mock, routes.as_fd(), stop.as_fd(), GRACE);
                drop(listener);
                let _ = finished.send(exit);
            });
            request(&mut client, b"1")?;
            request(&mut client, b"0")?;
            // A connected playback client can resume after a long pause.
            assert!(matches!(
                result.recv_timeout(GRACE * 2),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            request(&mut client, b"1")?;
            let disconnected = Instant::now();
            drop(client);
            result.recv_timeout(WAIT).map_err(io::Error::other)??;
            assert!(disconnected.elapsed() >= GRACE);
            Ok(())
        })?;

        let cycle = [(1, false), (2, false), (1, true), (2, true)];
        assert_eq!(events.try_iter().collect::<Vec<_>>(), cycle.repeat(2));
        let _next = UnixStream::connect(&path)?;
        owner.accept()?;
        Ok(())
    }
}
