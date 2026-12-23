use statig::prelude::*;
use std::time::{Duration, Instant};

pub(super) const WAIT_AFTER: Duration = Duration::from_secs(1);
pub(super) const SUSPEND_AFTER_WAIT: Duration = Duration::from_secs(4);
const INITIAL_RETRY: Duration = Duration::from_secs(1);
const MAX_RETRY: Duration = Duration::from_secs(8);

/// One machine spans link attempts and stream reconfigurations. Dropping the
/// session ends playback. Only timing and transition state live here.
pub(super) struct Lifecycle(StateMachine<Playback>);

pub(super) enum Idle {
    Sleep(Option<Instant>),
    WaitForAudio(Instant),
    RequestSuspend,
}

struct Playback {
    next_retry: Duration,
}

enum Signal {
    Connected,
    TransportFailed,
    OutputReady(Instant),
    Reconfigure,
    Pcm(Instant),
    PacketSent(Instant),
    IdleTimeout(Instant),
    Suspended,
    SuspendRejected,
    PeerStarted(Instant),
}

impl Lifecycle {
    pub(super) fn new() -> Self {
        Self(
            Playback {
                next_retry: INITIAL_RETRY,
            }
            .state_machine(),
        )
    }

    pub(super) fn connected(&mut self) {
        self.0.handle(&Signal::Connected);
    }

    pub(super) fn retry_after_transport_failure(&mut self) -> Option<Duration> {
        self.0.handle(&Signal::TransportFailed);
        match self.0.state() {
            State::Reconnecting { delay } => Some(*delay),
            _ => None,
        }
    }

    pub(super) fn output_ready(&mut self, now: Instant) {
        self.0.handle(&Signal::OutputReady(now));
    }

    pub(super) fn reconfigure(&mut self) {
        self.0.handle(&Signal::Reconfigure);
    }

    pub(super) fn is_suspended(&self) -> bool {
        matches!(self.0.state(), State::Suspended {})
    }

    pub(super) fn mark_suspended(&mut self) {
        self.0.handle(&Signal::Suspended);
    }

    pub(super) fn suspend_rejected(&mut self) {
        self.0.handle(&Signal::SuspendRejected);
    }

    pub(super) fn peer_started(&mut self, now: Instant) {
        self.0.handle(&Signal::PeerStarted(now));
    }

    /// During steady playback only a completed send advances the idle deadline.
    /// Return whether START woke a suspended stream before the first packet.
    pub(super) fn pcm_received(&mut self) -> bool {
        if matches!(self.0.state(), State::Sending { .. }) {
            return false;
        }
        let resumed = self.is_suspended();
        self.0.handle(&Signal::Pcm(Instant::now()));
        resumed
    }

    /// The first packet after a gap reports progress immediately.
    pub(super) fn packet_sent(&mut self, now: Instant) -> bool {
        let first = !matches!(self.0.state(), State::Sending { .. });
        self.0.handle(&Signal::PacketSent(now));
        first
    }

    pub(super) fn idle(&mut self, now: Instant) -> Idle {
        match self.0.state() {
            State::Sending { last } | State::Buffering { last } => {
                let deadline = *last + WAIT_AFTER;
                if now < deadline {
                    return Idle::Sleep(Some(deadline));
                }
                let suspend_at = now + SUSPEND_AFTER_WAIT;
                self.0.handle(&Signal::IdleTimeout(suspend_at));
                Idle::WaitForAudio(suspend_at)
            }
            State::Waiting {
                suspend_at: Some(at),
            } if now >= *at => Idle::RequestSuspend,
            State::Waiting { suspend_at } => Idle::Sleep(*suspend_at),
            State::Suspended {} => Idle::Sleep(None),
            _ => unreachable!("only active playback has capture deadlines"),
        }
    }
}

#[state_machine(initial = "State::connecting()")]
impl Playback {
    #[state]
    fn connecting(event: &Signal) -> Outcome<State> {
        match event {
            Signal::Connected => Transition(State::negotiating()),
            // A failed first connection is reported directly to the caller.
            Signal::TransportFailed => Handled,
            _ => unreachable!("expected a connection result"),
        }
    }

    // Once signaling has opened, even a failed reconnect can be retried.
    #[superstate]
    fn recoverable(&mut self, event: &Signal) -> Outcome<State> {
        match event {
            Signal::TransportFailed => {
                let delay = self.next_retry;
                self.next_retry = (delay * 2).min(MAX_RETRY);
                Transition(State::reconnecting(delay))
            }
            _ => unreachable!("unexpected playback signal"),
        }
    }

    #[state(superstate = "recoverable", local_storage("delay: Duration"))]
    fn reconnecting(event: &Signal) -> Outcome<State> {
        match event {
            Signal::Connected => Transition(State::negotiating()),
            _ => Super,
        }
    }

    #[state(superstate = "recoverable")]
    fn negotiating(&mut self, event: &Signal) -> Outcome<State> {
        match event {
            Signal::OutputReady(now) => {
                self.next_retry = INITIAL_RETRY;
                Transition(State::waiting(Some(*now + SUSPEND_AFTER_WAIT)))
            }
            _ => Super,
        }
    }

    #[superstate(superstate = "recoverable")]
    fn active(event: &Signal) -> Outcome<State> {
        match event {
            Signal::Reconfigure => Transition(State::negotiating()),
            Signal::Suspended => Transition(State::suspended()),
            Signal::PacketSent(now) => Transition(State::sending(*now)),
            Signal::IdleTimeout(at) => Transition(State::waiting(Some(*at))),
            _ => Super,
        }
    }

    #[state(superstate = "active")]
    fn waiting(suspend_at: &mut Option<Instant>, event: &Signal) -> Outcome<State> {
        match event {
            Signal::Pcm(now) => Transition(State::buffering(*now)),
            Signal::SuspendRejected => {
                *suspend_at = None;
                Handled
            }
            _ => Super,
        }
    }

    // START can succeed before LDAC produces a packet. Even one buffered block
    // must expire on idle without counting as playback progress.
    #[state(superstate = "active")]
    fn buffering(last: &mut Instant, event: &Signal) -> Outcome<State> {
        match event {
            Signal::Pcm(now) => {
                *last = *now;
                Handled
            }
            _ => Super,
        }
    }

    #[state(superstate = "active")]
    fn sending(last: &mut Instant, event: &Signal) -> Outcome<State> {
        match event {
            Signal::PacketSent(now) => {
                *last = *now;
                Handled
            }
            _ => Super,
        }
    }

    #[state(superstate = "active")]
    fn suspended(event: &Signal) -> Outcome<State> {
        match event {
            Signal::Pcm(now) => Transition(State::buffering(*now)),
            Signal::PeerStarted(now) => Transition(State::waiting(Some(*now + SUSPEND_AFTER_WAIT))),
            _ => Super,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconfiguring_a_suspended_stream_starts_a_fresh_idle_window() {
        let mut lifecycle = Lifecycle::new();
        lifecycle.connected();
        let start = Instant::now();
        lifecycle.output_ready(start);
        lifecycle.mark_suspended();
        lifecycle.reconfigure();

        let ready = start + SUSPEND_AFTER_WAIT;
        lifecycle.output_ready(ready);
        assert!(matches!(
            lifecycle.idle(ready),
            Idle::Sleep(Some(at)) if at == ready + SUSPEND_AFTER_WAIT
        ));
        assert!(lifecycle.packet_sent(ready));
        assert_eq!(
            lifecycle.retry_after_transport_failure(),
            Some(INITIAL_RETRY)
        );
    }
}
