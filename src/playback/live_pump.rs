//! Single-owner live playback for Classic XPC. Capture is not read while a
//! media SDU is pending; the packet borrows the encoder's own storage.
use super::{ChannelMode, LdacOutput, SampleRate, StreamConfig, VolumeState, encode_packet};
use crate::{
    audio::{
        capture::SystemAudio,
        wake::{self, CaptureWake},
    },
    bluetooth::{
        avdtp::Session,
        classic_xpc::{MEDIA, MediaReady, MediaWait, SIGNAL, WAKE, poll_live, poll_millis},
    },
};
use std::{io, os::fd::BorrowedFd, sync::mpsc::Receiver, time::Instant};
use tracing::{Level, enabled, trace};

#[derive(Clone, Copy)]
enum Wait<'a> {
    Check,
    Input(Option<Instant>),
    Media(MediaWait<'a>),
}

impl<'a> Wait<'a> {
    fn poll_interest(self, buffered_signal: bool) -> io::Result<(Option<BorrowedFd<'a>>, i32)> {
        let (media, timeout) = match self {
            Self::Check => (None, 0),
            Self::Input(None) => (None, -1),
            Self::Input(Some(deadline)) => (
                None,
                poll_millis(deadline.saturating_duration_since(Instant::now())),
            ),
            Self::Media(media) => {
                let (fd, timeout) = media.poll_interest()?;
                (Some(fd), timeout)
            }
        };
        Ok((media, if buffered_signal { 0 } else { timeout }))
    }
}

fn turn(session: &mut Session, wake: &CaptureWake, wait: Wait<'_>) -> io::Result<MediaReady> {
    loop {
        if wake::stopping() {
            return Ok(MediaReady::Stop);
        }
        let (signal, writing, buffered) = session.live_signal_interest()?;
        let (media, timeout) = wait.poll_interest(buffered)?;
        let ready = poll_live(wake.fd(), signal, writing, media, timeout);
        if wake::stopping() {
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
            session.service_one_live_signal()?;
        }
        return Ok(if ready & MEDIA != 0 {
            MediaReady::Empty
        } else {
            MediaReady::Pending
        });
    }
}

pub(super) fn run(
    output: &mut LdacOutput<'_>,
    capture: &mut SystemAudio,
    wake: &CaptureWake,
    controls: &Receiver<StreamConfig>,
    volume_rx: Option<&Receiver<VolumeState>>,
    rates: &[SampleRate],
    modes: &[ChannelMode],
) -> io::Result<Option<StreamConfig>> {
    let media = output.media.xpc().live_media()?;
    let mut wait = Wait::Check;
    loop {
        let started = (matches!(wait, Wait::Input(_)) && enabled!(Level::TRACE)).then(Instant::now);
        let event = turn(output.session, wake, wait)?;
        output.flush_delay_report(Some(capture));
        output.flush_volume_state(volume_rx);
        if let Some(started) = started {
            trace!(elapsed_us = started.elapsed().as_micros(), "PCM event wait");
        }
        if matches!(event, MediaReady::Stop) {
            return Ok(None);
        }
        if let Some(next) = output.apply_controls(controls, rates, modes) {
            return Ok(Some(next));
        }
        let Some(block) = capture.read_block()? else {
            if let Some(next) = output.handle_source_rate(capture, rates) {
                return Ok(Some(next));
            }
            let deadline = [capture.next_read_deadline(), output.input_idle_deadline()]
                .into_iter()
                .flatten()
                .min();
            wait = Wait::Input(deadline);
            continue;
        };
        wait = Wait::Check; // Check control/stop once per block, even with a full ring.
        output.process_pcm(block);
        let packet = encode_packet(&mut output.encoder, output.sent_samples, block)?;
        let Some(packet) = packet else {
            if let Some(next) = output.handle_source_rate(capture, rates) {
                return Ok(Some(next));
            }
            continue;
        };
        let samples = packet.samples;
        let payload_bytes = packet.payload_len();
        let started = Instant::now();
        let submission = media.send(packet.bytes, |wait| {
            turn(output.session, wake, Wait::Media(wait))
        });
        let completed = Instant::now();
        trace!(
            sample_start = output.sent_samples,
            pcm_frames = samples,
            packet_bytes = packet.bytes.len(),
            elapsed_us = (completed - started).as_micros(),
            gate_missed = submission.gate_missed,
            submitted = matches!(submission.sent, Ok(true)),
            "LDAC media send"
        );
        output.flush_delay_report(Some(capture));
        if !submission.sent? {
            return Ok(None);
        }
        output.record_sent(samples, payload_bytes, started, completed)?;
        if let Some(next) = output.handle_source_rate(capture, rates) {
            return Ok(Some(next));
        }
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
        assert_eq!(Wait::Input(None).poll_interest(true).unwrap().1, 0);
    }

    #[test]
    fn timed_capture_wait_accepts_events_and_expires_without_pcm_wake() {
        let (wake, mut notify) = io::pipe().unwrap();
        let (signal, mut peer) = UnixStream::pair().unwrap();

        let deadline = Instant::now() + Duration::from_millis(10);
        let wait = Wait::Input(Some(deadline));
        assert_eq!(
            poll_live(
                wake.as_fd(),
                signal.as_fd(),
                false,
                None,
                wait.poll_interest(false).unwrap().1
            )
            .unwrap(),
            0
        );
        assert_eq!(wait.poll_interest(false).unwrap().1, 0);

        let future = Wait::Input(Some(Instant::now() + Duration::from_secs(1)));
        peer.write_all(b"C").unwrap();
        notify.write_all(b"S").unwrap();
        assert_eq!(
            poll_live(
                wake.as_fd(),
                signal.as_fd(),
                false,
                None,
                future.poll_interest(false).unwrap().1
            )
            .unwrap(),
            WAKE | SIGNAL
        );
    }
}
