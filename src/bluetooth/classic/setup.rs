//! Channel setup policy. Each state names the next operation for the owner.
//! A successful open returns the channel directly and ends the machine.
use statig::prelude::*;
use std::io;

pub(super) struct Setup(StateMachine<Protocol>);

#[derive(Clone, Copy, Debug)]
pub(super) enum Event {
    Direct,
    Observed { connected: bool, published: bool },
    Published,
    Released,
    Failed(Failure),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Failure {
    PeerDisconnected,
    Connect(isize),
    Rejected(isize),
}

impl Failure {
    pub(super) fn error(self, psm: u16) -> io::Error {
        let message = match self {
            Self::PeerDisconnected => "Bluetooth Classic peer is not connected".to_owned(),
            Self::Connect(status) => format!("CoreBluetooth connect peer, status {status}"),
            Self::Rejected(status) => format!("CoreBluetooth open PSM {psm}, status {status}"),
        };
        io::Error::new(io::ErrorKind::NotConnected, message)
    }
}

impl Setup {
    pub(super) fn new() -> Self {
        Self(Protocol.state_machine())
    }

    pub(super) fn next(&mut self, event: Event) -> Action {
        self.0.handle(&event);
        *self.0.state()
    }
}

struct Protocol;

#[state_machine(
    initial = "Action::lookup()",
    state(name = "Action", derive(Clone, Copy, Debug, PartialEq, Eq)),
    visibility = "pub(super)"
)]
impl Protocol {
    #[state]
    fn lookup(event: &Event) -> Outcome<Action> {
        match event {
            Event::Direct => Transition(Action::open(false)),
            // Core Audio can still advertise A2DP after the ACL has gone away.
            Event::Observed {
                published: true, ..
            } => Transition(Action::release()),
            Event::Observed {
                connected: false, ..
            } => Transition(Action::publish(true)),
            Event::Observed { .. } => Transition(Action::open(true)),
            _ => unreachable!("expected the initial peer state"),
        }
    }

    #[state(local_storage("connect: bool"))]
    fn publish(event: &Event) -> Outcome<Action> {
        match event {
            Event::Published => Transition(Action::release()),
            Event::Failed(Failure::PeerDisconnected) => Transition(Action::lookup()),
            Event::Failed(reason) => Transition(Action::fail(*reason)),
            _ => unreachable!("expected publication or a connection failure"),
        }
    }

    #[state]
    fn release(event: &Event) -> Outcome<Action> {
        match event {
            Event::Released => Transition(Action::open(true)),
            _ => unreachable!("expected Core Audio to unpublish"),
        }
    }

    #[state]
    fn open(takeover: &mut bool, event: &Event) -> Outcome<Action> {
        // System A2DP can already be opening PSM 25 before Core Audio publishes it.
        const PSM_BUSY: isize = 0x1c6;
        match event {
            Event::Failed(Failure::Rejected(PSM_BUSY)) if *takeover => {
                Transition(Action::publish(false))
            }
            Event::Failed(Failure::PeerDisconnected) if *takeover => Transition(Action::lookup()),
            Event::Failed(reason) => Transition(Action::fail(*reason)),
            _ => unreachable!("expected an unsuccessful open"),
        }
    }

    #[state(local_storage("reason: Failure"))]
    fn fail() -> Outcome<Action> {
        unreachable!("channel setup already failed")
    }
}

#[cfg(test)]
mod tests {
    use super::{Action, Event, Event::*, Failure::*, Setup};

    const COLD: Event = Observed {
        connected: false,
        published: false,
    };
    const ACL_ONLY: Event = Observed {
        connected: true,
        published: false,
    };

    fn connect_and_open(setup: &mut Setup) {
        assert_eq!(setup.next(COLD), Action::publish(true));
        assert_eq!(setup.next(Published), Action::release());
        assert_eq!(setup.next(Released), Action::open(true));
    }

    #[test]
    fn cold_peer_connects_and_releases_system_audio_before_opening() {
        connect_and_open(&mut Setup::new());
    }

    #[test]
    fn published_device_is_released_even_if_the_acl_has_already_gone() {
        for connected in [true, false] {
            let mut setup = Setup::new();
            let device = Observed {
                connected,
                published: true,
            };
            assert_eq!(setup.next(device), Action::release());
            assert_eq!(setup.next(Released), Action::open(true));
            assert_eq!(setup.next(Failed(PeerDisconnected)), Action::lookup());
            connect_and_open(&mut setup);
        }
    }

    #[test]
    fn busy_psm_waits_for_system_a2dp_without_starting_another_connection() {
        let mut setup = Setup::new();
        assert_eq!(setup.next(ACL_ONLY), Action::open(true));
        assert_eq!(setup.next(Failed(Rejected(454))), Action::publish(false));
        assert_eq!(setup.next(Published), Action::release());
        assert_eq!(setup.next(Released), Action::open(true));
    }

    #[test]
    fn disconnect_while_waiting_for_system_a2dp_requires_a_fresh_peer() {
        let mut setup = Setup::new();
        assert_eq!(setup.next(ACL_ONLY), Action::open(true));
        assert_eq!(setup.next(Failed(Rejected(454))), Action::publish(false));
        assert_eq!(setup.next(Failed(PeerDisconnected)), Action::lookup());
        connect_and_open(&mut setup);
    }

    #[test]
    fn direct_open_never_takes_over_and_other_rejections_are_terminal() {
        for reason in [PeerDisconnected, Rejected(454)] {
            let mut setup = Setup::new();
            assert_eq!(setup.next(Direct), Action::open(false));
            assert_eq!(setup.next(Failed(reason)), Action::fail(reason));
        }
        let mut setup = Setup::new();
        assert_eq!(setup.next(ACL_ONLY), Action::open(true));
        assert_eq!(setup.next(Failed(Rejected(1))), Action::fail(Rejected(1)));
    }
}
