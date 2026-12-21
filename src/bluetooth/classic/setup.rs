//! Channel setup policy. Each state names the next operation for the owner.
//! A successful open returns the channel directly and ends the machine.
use statig::prelude::*;
use std::io;

pub(super) struct Setup(StateMachine<Protocol>);

#[derive(Clone, Copy, Debug)]
pub(super) enum Event {
    Direct,
    Observed { disconnected: bool, published: bool },
    Disconnected,
    Published,
    Released,
    Failed(Failure),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Failure {
    PeerDisconnected,
    Connect(isize),
    Rejected(isize),
    NoChannel,
}

impl Failure {
    pub(super) fn error(self, psm: u16) -> io::Error {
        let message = match self {
            Self::PeerDisconnected => "Bluetooth Classic peer is not connected".to_owned(),
            Self::Connect(status) => format!("CoreBluetooth connect peer, status {status}"),
            Self::Rejected(status) => format!("CoreBluetooth open PSM {psm}, status {status}"),
            Self::NoChannel => format!("CoreBluetooth could not open PSM {psm}"),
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
            Event::Observed {
                disconnected: true,
                published: false,
            } => Transition(Action::connect()),
            // A pre-existing ACL can drop after Core Audio unpublishes. An
            // open in that window can finish on the next ACL without an owner.
            Event::Observed { .. } => Transition(Action::disconnect()),
            _ => unreachable!("expected the initial peer state"),
        }
    }

    #[state]
    fn disconnect(event: &Event) -> Outcome<Action> {
        match event {
            Event::Disconnected => Transition(Action::lookup()),
            _ => unreachable!("expected the previous connection to close"),
        }
    }

    #[state]
    fn connect(event: &Event) -> Outcome<Action> {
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
        const PSM_BUSY: isize = 0x1c6;
        match event {
            Event::Failed(
                Failure::PeerDisconnected | Failure::Rejected(PSM_BUSY) | Failure::NoChannel,
            ) if *takeover => Transition(Action::lookup()),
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
        disconnected: true,
        published: false,
    };

    fn connect_and_open(setup: &mut Setup) {
        assert_eq!(setup.next(COLD), Action::connect());
        assert_eq!(setup.next(Published), Action::release());
        assert_eq!(setup.next(Released), Action::open(true));
    }

    #[test]
    fn cold_peer_connects_and_releases_system_audio_before_opening() {
        connect_and_open(&mut Setup::new());
    }

    #[test]
    fn takeover_never_opens_on_the_previous_acl() {
        // An existing A2DP route, an ACL alone, or a stale Core Audio route.
        for (disconnected, published) in [(false, true), (false, false), (true, true)] {
            let mut setup = Setup::new();
            let device = Observed {
                disconnected,
                published,
            };
            assert_eq!(setup.next(device), Action::disconnect());
            assert_eq!(setup.next(Disconnected), Action::lookup());
            connect_and_open(&mut setup);
        }
    }

    #[test]
    fn interrupted_takeover_rechecks_the_peer_before_connecting_again() {
        for reason in [PeerDisconnected, Rejected(454), NoChannel] {
            let mut setup = Setup::new();
            connect_and_open(&mut setup);
            assert_eq!(setup.next(Failed(reason)), Action::lookup());
            connect_and_open(&mut setup);
        }
    }

    #[test]
    fn direct_open_never_takes_over_and_other_rejections_are_terminal() {
        for reason in [PeerDisconnected, Rejected(454), NoChannel] {
            let mut setup = Setup::new();
            assert_eq!(setup.next(Direct), Action::open(false));
            assert_eq!(setup.next(Failed(reason)), Action::fail(reason));
        }
        let mut setup = Setup::new();
        connect_and_open(&mut setup);
        assert_eq!(setup.next(Failed(Rejected(1))), Action::fail(Rejected(1)));
    }
}
