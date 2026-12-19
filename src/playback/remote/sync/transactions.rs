use super::{VolumeCommand, VolumeIo};
use crate::bluetooth::REQUEST_TIMEOUT;
use statig::prelude::*;
use std::{io, time::Instant};
use subscription::{Notification, Subscription};
use write::{VolumeWrite, Write};

#[derive(Clone, Copy)]
struct Request {
    label: u8,
    deadline: Instant,
}

// REGISTER_NOTIFICATION and SET_ABSOLUTE_VOLUME can overlap. Each reserves its
// own transaction label until the matching response, including across wraparound.
pub(super) struct Transactions {
    next_label: u8,
    subscription: StateMachine<Subscription>,
    write: StateMachine<VolumeWrite>,
}

impl Transactions {
    pub(super) fn start(io: &mut impl VolumeIo) -> io::Result<Self> {
        let mut transactions = Self {
            next_label: 0,
            subscription: Subscription.state_machine(),
            write: VolumeWrite.state_machine(),
        };
        transactions.subscribe(io)?;
        Ok(transactions)
    }

    fn send(&mut self, io: &mut impl VolumeIo, command: VolumeCommand) -> io::Result<Request> {
        let mut label = self.next_label;
        if self.reserves(label) {
            label = (label + 1) & 0x0f;
        }
        let sent = io.send(label, command)?;
        self.next_label = (label + 1) & 0x0f;
        Ok(Request {
            label,
            deadline: sent + REQUEST_TIMEOUT,
        })
    }

    fn subscribe(&mut self, io: &mut impl VolumeIo) -> io::Result<()> {
        let request = self.send(io, VolumeCommand::Subscribe)?;
        self.subscription.handle(&Notification::Sent(request));
        Ok(())
    }

    pub(super) fn reserves(&self, label: u8) -> bool {
        self.subscription.state().label() == Some(label)
            || self
                .write
                .state()
                .pending()
                .is_some_and(|request| request.label == label)
    }

    pub(super) fn notification(
        &mut self,
        io: &mut impl VolumeIo,
        label: u8,
        changed: bool,
    ) -> io::Result<bool> {
        if self.subscription.state().label() != Some(label) {
            return Ok(false);
        }
        if changed {
            self.subscription.handle(&Notification::Changed);
            self.subscribe(io)?;
        } else {
            self.subscription.handle(&Notification::Interim);
        }
        Ok(true)
    }

    pub(super) fn writing(&self) -> bool {
        self.write.state().pending().is_some()
    }

    pub(super) fn set(
        &mut self,
        io: &mut impl VolumeIo,
        level: u8,
        expected: f32,
    ) -> io::Result<()> {
        let request = self.send(io, VolumeCommand::Set(level))?;
        self.write
            .handle_with_context(&Write::Sent(request, expected), &mut None);
        Ok(())
    }

    pub(super) fn acknowledge(&mut self, label: u8) -> Option<f32> {
        let mut expected = None;
        self.write
            .handle_with_context(&Write::Acknowledged(label), &mut expected);
        expected
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        let interim = match self.subscription.state() {
            subscription::State::AwaitingInterim { request } => Some(request.deadline),
            _ => None,
        };
        interim
            .into_iter()
            .chain(self.write.state().pending().map(|request| request.deadline))
            .min()
    }
}

mod subscription {
    use super::*;
    pub(super) struct Subscription;

    pub(super) enum Notification {
        Sent(Request),
        Interim,
        Changed,
    }

    #[state_machine(initial = "State::unregistered()")]
    impl Subscription {
        #[state]
        fn unregistered(event: &Notification) -> Outcome<State> {
            let Notification::Sent(request) = event else {
                unreachable!("no notification registered")
            };
            Transition(State::awaiting_interim(*request))
        }

        #[state]
        fn awaiting_interim(request: &mut Request, event: &Notification) -> Outcome<State> {
            match event {
                Notification::Interim => Transition(State::listening(request.label)),
                Notification::Changed => Transition(State::unregistered()),
                Notification::Sent(_) => unreachable!("subscription already registered"),
            }
        }

        #[state(local_storage("label: u8"))]
        fn listening(event: &Notification) -> Outcome<State> {
            match event {
                Notification::Interim => Handled,
                Notification::Changed => Transition(State::unregistered()),
                Notification::Sent(_) => unreachable!("subscription already registered"),
            }
        }
    }

    impl State {
        pub(super) fn label(&self) -> Option<u8> {
            match self {
                Self::Unregistered {} => None,
                Self::AwaitingInterim { request } => Some(request.label),
                Self::Listening { label } => Some(*label),
            }
        }
    }
}

mod write {
    use super::*;
    pub(super) struct VolumeWrite;

    pub(super) enum Write {
        Sent(Request, f32),
        Acknowledged(u8),
    }

    #[state_machine(initial = "State::idle()")]
    impl VolumeWrite {
        #[state]
        fn idle(event: &Write) -> Outcome<State> {
            match event {
                Write::Sent(request, expected) => {
                    Transition(State::awaiting_set(*request, *expected))
                }
                Write::Acknowledged(_) => Handled,
            }
        }

        #[state]
        fn awaiting_set(
            request: &mut Request,
            expected: &mut f32,
            event: &Write,
            context: &mut Option<f32>,
        ) -> Outcome<State> {
            match event {
                Write::Acknowledged(label) if *label == request.label => {
                    *context = Some(*expected);
                    Transition(State::idle())
                }
                Write::Acknowledged(_) => Handled,
                Write::Sent(..) => unreachable!("only one volume write can be pending"),
            }
        }
    }

    impl State {
        pub(super) fn pending(&self) -> Option<&Request> {
            match self {
                Self::Idle {} => None,
                Self::AwaitingSet { request, .. } => Some(request),
            }
        }
    }
}
