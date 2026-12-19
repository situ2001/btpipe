use super::Operation;
use statig::prelude::*;
use std::{io, process::ExitStatus};

pub(super) struct Lifecycle(StateMachine<Process>);

struct Process;

#[derive(Clone, Copy)]
enum Signal {
    HandlerReady,
    Stop,
    StopFailed,
    Exited,
}

#[derive(PartialEq, Eq)]
enum Action {
    None,
    Terminate,
    ReportExit,
}

impl Lifecycle {
    pub(super) fn new(operation: Operation) -> Self {
        let mut lifecycle = Self(Process.state_machine());
        // Only stream workers defer SIGTERM until Connecting confirms that
        // the worker installed its stop handler.
        if operation != Operation::Stream {
            lifecycle.dispatch(Signal::HandlerReady);
        }
        lifecycle
    }

    fn dispatch(&mut self, signal: Signal) -> Action {
        let mut action = Action::None;
        self.0.handle_with_context(&signal, &mut action);
        action
    }

    pub(super) fn stopping(&self) -> bool {
        matches!(self.0.state(), State::StopPending {} | State::Stopping {})
    }

    pub(super) fn stop(&mut self, terminate: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        if self.dispatch(Signal::Stop) == Action::Terminate {
            terminate().inspect_err(|_| {
                self.dispatch(Signal::StopFailed);
            })?;
        }
        Ok(())
    }

    pub(super) fn handler_ready(
        &mut self,
        terminate: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        if self.dispatch(Signal::HandlerReady) == Action::Terminate {
            terminate()?;
        }
        Ok(())
    }

    pub(super) fn exited(&mut self, status: ExitStatus) -> Option<ExitStatus> {
        let report = self.dispatch(Signal::Exited) == Action::ReportExit;
        (report && !status.success()).then_some(status)
    }
}

#[state_machine(initial = "State::starting()", visibility = "pub(self)")]
impl Process {
    #[superstate]
    fn live(event: &Signal, context: &mut Action) -> Outcome<State> {
        match event {
            Signal::Exited => {
                *context = Action::ReportExit;
                Transition(State::finished())
            }
            _ => unreachable!("invalid worker transition"),
        }
    }

    #[state(superstate = "live")]
    fn starting(event: &Signal) -> Outcome<State> {
        match event {
            Signal::HandlerReady => Transition(State::running()),
            Signal::Stop => Transition(State::stop_pending()),
            _ => Super,
        }
    }

    #[state(superstate = "live")]
    fn running(event: &Signal) -> Outcome<State> {
        match event {
            Signal::HandlerReady => Handled,
            Signal::Stop => Transition(State::stopping()),
            _ => Super,
        }
    }

    #[state]
    fn stop_pending(event: &Signal) -> Outcome<State> {
        match event {
            Signal::Stop => Handled,
            Signal::HandlerReady => Transition(State::stopping()),
            Signal::Exited => Transition(State::finished()),
            Signal::StopFailed => unreachable!("SIGTERM has not been sent yet"),
        }
    }

    #[state(entry_action = "terminate")]
    fn stopping(event: &Signal) -> Outcome<State> {
        match event {
            Signal::Stop | Signal::HandlerReady => Handled,
            Signal::Exited => Transition(State::finished()),
            Signal::StopFailed => Transition(State::running()),
        }
    }

    #[action]
    fn terminate(context: &mut Action) {
        *context = Action::Terminate;
    }

    #[state]
    fn finished() -> Outcome<State> {
        unreachable!("worker was already reaped")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    #[test]
    fn early_stream_stop_waits_for_the_handler_and_signals_once() -> io::Result<()> {
        let mut lifecycle = Lifecycle::new(Operation::Stream);
        for _ in 0..2 {
            lifecycle.stop(|| panic!("handler is not ready"))?;
            assert!(lifecycle.stopping());
        }
        let mut sent = false;
        lifecycle.handler_ready(|| {
            sent = true;
            Ok(())
        })?;
        lifecycle.stop(|| panic!("duplicate SIGTERM"))?;
        assert!(sent && lifecycle.stopping());
        assert_eq!(lifecycle.exited(ExitStatus::from_raw(libc::SIGTERM)), None);
        Ok(())
    }

    #[test]
    fn failed_exit_is_reported_unless_a_stop_was_requested() -> io::Result<()> {
        let failure = ExitStatus::from_raw(1 << 8);
        let mut lifecycle = Lifecycle::new(Operation::Stream);
        assert_eq!(lifecycle.exited(failure), Some(failure));
        let mut lifecycle = Lifecycle::new(Operation::Stream);
        lifecycle.handler_ready(|| panic!("no stop requested"))?;
        assert_eq!(lifecycle.exited(failure), Some(failure));
        let mut lifecycle = Lifecycle::new(Operation::Stream);
        lifecycle.stop(|| panic!("handler is not ready"))?;
        assert_eq!(lifecycle.exited(failure), None);
        Ok(())
    }

    #[test]
    fn probe_and_test_tone_can_stop_immediately() -> io::Result<()> {
        for operation in [Operation::Probe, Operation::Test] {
            let mut lifecycle = Lifecycle::new(operation);
            let mut sent = false;
            lifecycle.stop(|| {
                sent = true;
                Ok(())
            })?;
            assert!(sent && lifecycle.stopping());
        }
        Ok(())
    }
}
