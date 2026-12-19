use super::{
    super::classic::{
        self, MEDIA, MediaInterest, MediaReady, MediaWait, SIGNAL, WAKE, poll_live, poll_millis,
    },
    session::State,
    signaling::ClassicSignaling,
};
use crate::stream_wake::{self, StreamWake};
use std::{io, os::fd::BorrowedFd, time::Instant};
use tracing::{Level, enabled, trace};

pub(crate) struct Media<'a> {
    state: &'a mut State,
    signal: &'a mut ClassicSignaling,
    channel: classic::Channel,
    mtu: u16,
}

#[derive(Clone, Copy)]
pub(crate) enum InputWait {
    Ready,
    Idle { deadline: Option<Instant> },
}

impl<'a> Media<'a> {
    pub(super) fn new(
        state: &'a mut State,
        signal: &'a mut ClassicSignaling,
        media: classic::Channel,
        mtu: u16,
    ) -> Self {
        Self {
            state,
            signal,
            channel: media,
            mtu,
        }
    }

    pub(crate) fn mtu(&self) -> u16 {
        self.mtu
    }

    pub(crate) fn resume(&mut self) -> io::Result<()> {
        self.state.resume(self.signal)
    }

    fn suspend(&mut self) -> io::Result<()> {
        self.state.suspend(self.signal)
    }

    pub(super) fn finish<T>(&mut self, result: io::Result<T>) -> io::Result<T> {
        self.state.finish(self.signal, result)
    }

    pub(crate) fn take_delay_report(&mut self) -> Option<u16> {
        self.state.take_delay_report()
    }

    pub(crate) fn drive<'media>(
        &'media mut self,
        wake: &'media StreamWake,
    ) -> io::Result<Driver<'media, 'a>> {
        self.channel.enable_live_media()?;
        Ok(Driver { media: self, wake })
    }
}

pub(crate) struct Submission {
    pub(crate) started: Instant,
    pub(crate) sent: io::Result<bool>,
    pub(crate) gate_missed: bool,
}

pub(crate) struct Driver<'media, 'session> {
    media: &'media mut Media<'session>,
    wake: &'media StreamWake,
}

impl Driver<'_, '_> {
    pub(crate) fn is_suspended(&self) -> bool {
        self.media.state.is_suspended()
    }

    /// Return whether the endpoint is suspended. A rejection leaves it streaming.
    pub(crate) fn suspend(&mut self) -> io::Result<bool> {
        self.media.suspend()?;
        Ok(self.is_suspended())
    }

    pub(crate) fn resume(&mut self) -> io::Result<()> {
        self.media.resume()
    }

    pub(crate) fn wait_until(&mut self, deadline: Instant) -> io::Result<()> {
        self.media.state.wait_until(self.media.signal, deadline)
    }

    pub(crate) fn take_delay_report(&mut self) -> Option<u16> {
        self.media.take_delay_report()
    }

    /// Service signaling and wait for capture or its next deadline. Return false on stop.
    pub(crate) fn wait_for_input(
        &mut self,
        wait: InputWait,
        after_signaling: impl FnOnce(Option<u16>),
    ) -> io::Result<bool> {
        let started =
            (matches!(wait, InputWait::Idle { .. }) && enabled!(Level::TRACE)).then(Instant::now);
        let wait = match wait {
            InputWait::Ready => Wait::Check,
            InputWait::Idle { deadline, .. } => Wait::Input(deadline, self.media.channel.fd()),
        };
        let ready = turn(self.media.state, self.media.signal, self.wake, wait)?;
        after_signaling(self.take_delay_report());
        if let Some(started) = started {
            trace!(elapsed_us = started.elapsed().as_micros(), "PCM event wait");
        }
        Ok(!matches!(ready, MediaReady::Stop))
    }

    /// Exclude a peer-initiated SUSPEND and subsequent START from ABR timing.
    pub(crate) fn submit(&mut self, packet: &[u8]) -> Submission {
        let mut started = Instant::now();
        let media = &mut *self.media;
        let submission = media.channel.send_live(packet, |wait| {
            let ready = turn(media.state, media.signal, self.wake, Wait::Media(wait))?;
            if media.state.is_suspended() {
                media.state.resume(media.signal)?;
                started = Instant::now();
            }
            Ok(ready)
        });
        Submission {
            started,
            sent: submission.sent,
            gate_missed: submission.gate_missed,
        }
    }
}

#[derive(Clone, Copy)]
enum Wait<'a> {
    Check,
    Input(Option<Instant>, BorrowedFd<'a>),
    Media(MediaWait<'a>),
}

impl<'a> Wait<'a> {
    fn poll_interest(self, buffered_signal: bool) -> io::Result<(MediaInterest<'a>, i32)> {
        let (media, timeout) = match self {
            Self::Check => (MediaInterest::Skip, 0),
            Self::Input(None, fd) => (MediaInterest::Idle(fd), -1),
            Self::Input(Some(deadline), fd) => (
                MediaInterest::Idle(fd),
                poll_millis(deadline.saturating_duration_since(Instant::now())),
            ),
            Self::Media(media) => {
                let (fd, timeout) = media.poll_interest()?;
                (MediaInterest::Writable(fd), timeout)
            }
        };
        Ok((media, if buffered_signal { 0 } else { timeout }))
    }
}

fn turn(
    state: &mut State,
    signal: &mut ClassicSignaling,
    wake: &StreamWake,
    wait: Wait<'_>,
) -> io::Result<MediaReady> {
    loop {
        if stream_wake::stopping() {
            return Ok(MediaReady::Stop);
        }
        // A pending reply serializes peer commands. A complete command may
        // already be buffered even when its socket is no longer readable.
        let writing = state.has_pending_reply();
        let buffered = !writing && signal.has_buffered_packet()?;
        let (media, timeout) = wait.poll_interest(buffered)?;
        let ready = poll_live(wake.fd(), signal.fd(), writing, media, timeout);
        if stream_wake::stopping() {
            return Ok(MediaReady::Stop);
        }
        let ready = match ready {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if ready & WAKE != 0 {
            // Clear before the next read. Notifications after clearing stay readable.
            wake.clear()?;
        }
        if buffered || ready & SIGNAL != 0 {
            state.service_ready_signal(signal)?;
        }
        return Ok(if ready & MEDIA != 0 {
            MediaReady::Empty
        } else {
            MediaReady::Pending
        });
    }
}
#[cfg(test)]
#[expect(
    clippy::unwrap_used,
    reason = "pipe and socket fixture setup and poll results are test assertions"
)]
mod tests {
    use super::*;
    use std::{io::Write, os::fd::AsFd, os::unix::net::UnixStream, time::Duration};

    #[test]
    fn buffered_commands_do_not_sleep_waiting_for_pcm() {
        let (media, _peer) = UnixStream::pair().unwrap();
        assert_eq!(
            Wait::Input(None, media.as_fd())
                .poll_interest(true)
                .unwrap()
                .1,
            0
        );
    }

    #[test]
    fn timed_capture_wait_accepts_events_and_expires_without_pcm_wake() {
        let (wake, mut notify) = io::pipe().unwrap();
        let (signal, mut peer) = UnixStream::pair().unwrap();

        let (media, sink) = UnixStream::pair().unwrap();
        let deadline = Instant::now() + Duration::from_millis(10);
        let wait = Wait::Input(Some(deadline), media.as_fd());
        assert_eq!(
            poll_live(
                wake.as_fd(),
                signal.as_fd(),
                false,
                MediaInterest::Idle(media.as_fd()),
                wait.poll_interest(false).unwrap().1
            )
            .unwrap(),
            0
        );
        assert_eq!(wait.poll_interest(false).unwrap().1, 0);

        let future = Wait::Input(Some(Instant::now() + Duration::from_secs(1)), media.as_fd());
        peer.write_all(b"C").unwrap();
        notify.write_all(b"S").unwrap();
        assert_eq!(
            poll_live(
                wake.as_fd(),
                signal.as_fd(),
                false,
                MediaInterest::Idle(media.as_fd()),
                future.poll_interest(false).unwrap().1
            )
            .unwrap(),
            WAKE | SIGNAL
        );
        drop(sink);
        let (interest, _) = wait.poll_interest(false).unwrap();
        assert_eq!(
            poll_live(wake.as_fd(), signal.as_fd(), false, interest, 0)
                .unwrap_err()
                .kind(),
            io::ErrorKind::BrokenPipe
        );
    }
}
