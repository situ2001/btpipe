use super::{
    super::{
        classic_xpc::{
            self, MEDIA, MediaInterest, MediaReady, MediaWait, SIGNAL, WAKE, poll_live, poll_millis,
        },
        public::PublicChannel,
    },
    session::State,
    signaling::{ClassicSignaling, PublicSocket, Signaling, packet_length},
};
use crate::stream_wake::{self, StreamWake};
use std::{
    io,
    os::fd::BorrowedFd,
    time::{Duration, Instant},
};
use tracing::{Level, enabled, trace};

pub(crate) struct Media<'a> {
    state: &'a mut State,
    channels: Channels<'a>,
    mtu: u16,
}

enum Channels<'a> {
    Public {
        signal: &'a mut PublicSocket,
        media: PublicSocket,
    },
    ClassicXpc {
        signal: &'a mut ClassicSignaling,
        media: classic_xpc::Channel,
    },
}

impl Channels<'_> {
    fn signaling(&mut self) -> &mut dyn Signaling {
        match self {
            Self::Public { signal, .. } => *signal,
            Self::ClassicXpc { signal, .. } => *signal,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum InputWait {
    Ready,
    Idle {
        poll_interval: Duration,
        deadline: Option<Instant>,
    },
}

pub(crate) enum Submission {
    Blocking(io::Result<()>),
    Live {
        sent: io::Result<bool>,
        gate_missed: bool,
    },
}

impl<'a> Media<'a> {
    pub(super) fn public(
        state: &'a mut State,
        signal: &'a mut PublicSocket,
        media: PublicChannel,
        mtu: u16,
    ) -> Self {
        Self {
            state,
            channels: Channels::Public {
                signal,
                media: PublicSocket::new(media, mtu),
            },
            mtu,
        }
    }

    pub(super) fn classic(
        state: &'a mut State,
        signal: &'a mut ClassicSignaling,
        media: classic_xpc::Channel,
        mtu: u16,
    ) -> Self {
        Self {
            state,
            channels: Channels::ClassicXpc { signal, media },
            mtu,
        }
    }

    pub(crate) fn mtu(&self) -> u16 {
        self.mtu
    }

    pub(crate) fn resume(&mut self) -> io::Result<()> {
        self.state.resume(self.channels.signaling())
    }

    fn suspend(&mut self) -> io::Result<()> {
        self.state.suspend(self.channels.signaling())
    }

    pub(super) fn finish<T>(&mut self, result: io::Result<T>) -> io::Result<T> {
        self.state.finish(self.channels.signaling(), result)
    }

    pub(crate) fn take_delay_report(&mut self) -> Option<u16> {
        self.state.take_delay_report()
    }

    pub(crate) fn drive<'media>(
        &'media mut self,
        wake: Option<&'media StreamWake>,
    ) -> io::Result<Driver<'media, 'a>> {
        if wake.is_some()
            && let Channels::ClassicXpc { media, .. } = &self.channels
        {
            media.enable_live_media()?;
        }
        Ok(Driver { media: self, wake })
    }
}

pub(crate) struct Driver<'media, 'session> {
    media: &'media mut Media<'session>,
    wake: Option<&'media StreamWake>,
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
        self.media
            .state
            .wait_until(self.media.channels.signaling(), deadline)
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
        if let (Channels::ClassicXpc { signal, media }, Some(wake)) =
            (&mut self.media.channels, self.wake)
        {
            let started = (matches!(wait, InputWait::Idle { .. }) && enabled!(Level::TRACE))
                .then(Instant::now);
            let wait = match wait {
                InputWait::Ready => Wait::Check,
                InputWait::Idle { deadline, .. } => Wait::Input(deadline, media.fd()),
            };
            let ready = turn(self.media.state, signal, wake, wait)?;
            after_signaling(self.take_delay_report());
            if let Some(started) = started {
                trace!(elapsed_us = started.elapsed().as_micros(), "PCM event wait");
            }
            return Ok(!matches!(ready, MediaReady::Stop));
        }

        if let InputWait::Idle {
            poll_interval,
            deadline,
        } = wait
        {
            // IOBluetooth delivers its callbacks through the main run loop.
            let started = enabled!(Level::TRACE).then(Instant::now);
            let now = Instant::now();
            let poll_interval = deadline.map_or(poll_interval, |at| {
                poll_interval.min(at.saturating_duration_since(now))
            });
            let result = self.wait_until(now + poll_interval);
            if let Some(started) = started {
                trace!(
                    requested_us = poll_interval.as_micros(),
                    elapsed_us = started.elapsed().as_micros(),
                    ok = result.is_ok(),
                    "PCM poll wait"
                );
            }
            result?;
            if let Channels::Public { media, .. } = &self.media.channels {
                media.check_open()?;
            }
            after_signaling(self.take_delay_report());
        }
        Ok(!stream_wake::stopping())
    }

    /// Keep the encoder's packet borrowed while Classic XPC waits for an empty
    /// media queue and services signaling and stop requests.
    pub(crate) fn submit(&mut self, packet: &[u8]) -> (Instant, Submission) {
        let mut started = Instant::now();
        let submission = match (&mut self.media.channels, self.wake) {
            (Channels::Public { media, .. }, _) => Submission::Blocking(media.send(packet)),
            (Channels::ClassicXpc { media, .. }, None) => Submission::Blocking(
                packet_length(packet, self.media.mtu).and_then(|_| media.send(packet)),
            ),
            (Channels::ClassicXpc { signal, media }, Some(wake)) => {
                let submission = media.send_live(packet, |wait| {
                    let ready = turn(self.media.state, signal, wake, Wait::Media(wait))?;
                    // A peer SUSPEND can arrive together with media writability.
                    // Keep this packet and exclude START latency from ABR.
                    if self.media.state.is_suspended() {
                        self.media.state.resume(*signal)?;
                        started = Instant::now();
                    }
                    Ok(ready)
                });
                Submission::Live {
                    sent: submission.sent,
                    gate_missed: submission.gate_missed,
                }
            }
        };
        (started, submission)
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
    use std::{io::Write, os::fd::AsFd, os::unix::net::UnixStream};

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
