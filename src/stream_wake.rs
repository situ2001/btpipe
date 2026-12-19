use std::{
    io,
    os::fd::{BorrowedFd, FromRawFd, IntoRawFd, OwnedFd, RawFd},
    ptr,
    sync::atomic::{
        AtomicBool, AtomicI32,
        Ordering::{Acquire, Relaxed, Release},
    },
};

// The stream command runs once. Keep the pipe open until process exit so
// neither a signal nor the audio callback can write to a closed or reused fd.
static WRITE_FD: AtomicI32 = AtomicI32::new(-1);
static WAKE_PENDING: AtomicBool = AtomicBool::new(false);
static STOPPING: AtomicBool = AtomicBool::new(false);

pub(crate) const STOP_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

pub(crate) struct StreamWake(RawFd);

impl StreamWake {
    pub(crate) fn fd(&self) -> BorrowedFd<'_> {
        // SAFETY: The read end of the wake pipe lives until process exit.
        unsafe { BorrowedFd::borrow_raw(self.0) }
    }

    pub(crate) fn clear(&self) -> io::Result<()> {
        let mut token = 0_u8;
        loop {
            // SAFETY: The pipe is live and the buffer is writable.
            match unsafe { libc::read(self.0, (&raw mut token).cast(), 1) } {
                1 => {
                    // Producers before this swap publish to the upcoming input check.
                    // A later producer writes a new token that this read cannot drain.
                    WAKE_PENDING.swap(false, Acquire);
                    return Ok(());
                }
                0 => return Err(io::Error::from_raw_os_error(libc::EPIPE)),
                _ => match io::Error::last_os_error() {
                    error if error.kind() == io::ErrorKind::Interrupted => continue,
                    error => return Err(error),
                },
            }
        }
    }
}

pub(crate) fn watch_stop(use_wake_pipe: bool) -> io::Result<Option<StreamWake>> {
    let wake = if use_wake_pipe {
        Some(open_pipe()?)
    } else {
        None
    };
    let mut action = libc::sigaction {
        sa_sigaction: request_stop as *const () as libc::sighandler_t,
        sa_mask: 0,
        sa_flags: 0,
    };
    // SAFETY: The action is initialized and the handler uses only lock-free
    // atomics and async-signal-safe operations. No previous action is requested.
    if unsafe {
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(libc::SIGINT, &action, ptr::null_mut()) < 0
            || libc::sigaction(libc::SIGTERM, &action, ptr::null_mut()) < 0
    } {
        return Err(io::Error::last_os_error());
    }
    Ok(wake)
}

fn open_pipe() -> io::Result<StreamWake> {
    let mut descriptors = [-1; 2];
    // SAFETY: pipe writes the two descriptors to this array on success.
    if unsafe { libc::pipe(descriptors.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: A successful pipe call returns two newly owned descriptors.
    let [read_end, write_end] = descriptors.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
    for fd in descriptors {
        // SAFETY: Both descriptors are live and these fcntl commands take integer flags.
        if unsafe {
            libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) < 0
                || libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) < 0
        } {
            return Err(io::Error::last_os_error());
        }
    }
    WRITE_FD.store(write_end.into_raw_fd(), Relaxed);
    Ok(StreamWake(read_end.into_raw_fd()))
}

extern "C" fn request_stop(_: libc::c_int) {
    STOPPING.store(true, Relaxed);
    notify();
}

pub(crate) fn stopping() -> bool {
    STOPPING.load(Relaxed)
}

pub(crate) fn check_stop() -> io::Result<()> {
    if stopping() {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "stream stopped"));
    }
    Ok(())
}

pub(crate) fn notify() {
    let fd = WRITE_FD.load(Relaxed);
    if fd < 0 || WAKE_PENDING.swap(true, Release) {
        return;
    }

    // SAFETY: The write fd lives until exit and is nonblocking. Preserve this
    // thread's errno across the signal handler. A full pipe is already readable.
    unsafe {
        let errno = libc::__error();
        let saved = *errno;
        let token = 1_u8;
        while libc::write(fd, (&raw const token).cast(), 1) < 0 && *errno == libc::EINTR {}
        *errno = saved;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs::File, io::Read};

    #[test]
    fn one_token_per_burst_and_rearms_after_clear() -> io::Result<()> {
        let wake = open_pipe()?;
        let mut reader = File::from(wake.fd().try_clone_to_owned()?);
        for _ in 0..2 {
            notify();
            notify();
            wake.clear()?;
            assert!(
                reader
                    .read(&mut [0])
                    .is_err_and(|err| err.kind() == io::ErrorKind::WouldBlock)
            );
        }
        Ok(())
    }
}
