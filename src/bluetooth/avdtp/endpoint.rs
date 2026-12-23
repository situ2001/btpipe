use super::wire::{ABORT, CLOSE, Configuration};
use statig::prelude::*;

pub(super) struct Endpoint(StateMachine<Protocol>);

#[derive(Clone, Copy)]
struct Binding {
    seid: u8,
    config: Configuration,
    suspend_rejected: bool,
}

#[derive(Clone, Copy)]
pub(super) enum Change {
    Configured(u8, Configuration),
    Opened,
    Started,
    Suspended,
    SuspendRejected,
    Closed,
    Released,
}

impl Endpoint {
    pub(super) fn new() -> Self {
        Self(Protocol.state_machine())
    }

    pub(super) fn apply(&mut self, change: Change) {
        self.0.handle(&change);
    }

    // CLOSE succeeds before the peer necessarily advertises the SEID as free.
    pub(super) fn release_pending(&self) -> Option<u8> {
        match self.0.state() {
            State::Releasing { seid } => Some(*seid),
            _ => None,
        }
    }

    pub(super) fn configuration(&self) -> Option<Configuration> {
        match self.0.state() {
            State::Idle {} | State::Releasing { .. } => None,
            State::Configured { binding }
            | State::Open { binding }
            | State::Streaming { binding } => Some(binding.config),
        }
    }

    pub(super) fn open_target(&self) -> (u8, Configuration) {
        let State::Configured { binding } = self.0.state() else {
            unreachable!("AVDTP OPEN requires a configured endpoint");
        };
        (binding.seid, binding.config)
    }

    pub(super) fn is_open(&self) -> bool {
        matches!(self.0.state(), State::Open { .. } | State::Streaming { .. })
    }

    pub(super) fn is_suspended(&self) -> bool {
        matches!(self.0.state(), State::Open { .. })
    }

    pub(super) fn start_target(&self) -> Option<u8> {
        match self.0.state() {
            State::Open { binding } => Some(binding.seid),
            State::Streaming { .. } => None,
            _ => unreachable!("AVDTP START requires an open endpoint"),
        }
    }

    pub(super) fn suspend_target(&self) -> Option<u8> {
        match self.0.state() {
            State::Streaming { binding } => (!binding.suspend_rejected).then_some(binding.seid),
            State::Open { .. } => None,
            _ => unreachable!("AVDTP SUSPEND requires an open endpoint"),
        }
    }

    pub(super) fn teardown(&self) -> Option<(u8, u8)> {
        match self.0.state() {
            State::Idle {} | State::Releasing { .. } => None,
            State::Configured { binding } => Some((ABORT, binding.seid)),
            State::Open { binding } | State::Streaming { binding } => Some((CLOSE, binding.seid)),
        }
    }
}

struct Protocol;

#[state_machine(initial = "State::idle()", visibility = "pub(self)")]
impl Protocol {
    #[state]
    fn idle(event: &Change) -> Outcome<State> {
        match event {
            Change::Configured(seid, config) => Transition(State::configured(Binding {
                seid: *seid,
                config: *config,
                suspend_rejected: false,
            })),
            Change::Released => Handled,
            _ => unreachable!("no configured endpoint"),
        }
    }

    #[state(local_storage("seid: u8"))]
    fn releasing(event: &Change) -> Outcome<State> {
        match event {
            Change::Released => Transition(State::idle()),
            _ => Self::idle(event),
        }
    }

    #[state]
    fn configured(binding: &mut Binding, event: &Change) -> Outcome<State> {
        match event {
            Change::Opened => Transition(State::open(*binding)),
            Change::Released => Transition(State::idle()),
            _ => unreachable!("expected OPEN or release"),
        }
    }

    // Local acknowledgments and peer commands can cross on the signaling channel.
    #[superstate]
    fn established(binding: &mut Binding, event: &Change) -> Outcome<State> {
        match event {
            Change::SuspendRejected => {
                binding.suspend_rejected = true;
                Handled
            }
            Change::Closed => Transition(State::releasing(binding.seid)),
            Change::Released => Transition(State::idle()),
            _ => unreachable!("unexpected change to an open endpoint"),
        }
    }

    #[state(superstate = "established")]
    fn open(binding: &mut Binding, event: &Change) -> Outcome<State> {
        match event {
            Change::Started => Transition(State::streaming(*binding)),
            Change::Suspended => Handled,
            _ => Super,
        }
    }

    #[state(superstate = "established")]
    fn streaming(binding: &mut Binding, event: &Change) -> Outcome<State> {
        match event {
            Change::Suspended => Transition(State::open(*binding)),
            Change::Started => Handled,
            _ => Super,
        }
    }
}
