mod lifecycle;

use super::protocol::Event;
use crate::{
    audio::{capture::Input, encoder::ldac::BitrateMode, hal::OutputRoute},
    playback::{self, StreamConfig},
};
use clap::ValueEnum;
use lifecycle::Lifecycle;
use std::{
    env,
    io::{self, BufRead, BufReader, Write},
    os::unix::process::CommandExt,
    process::{Child, Command, ExitStatus, Stdio},
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Operation {
    Probe,
    Test,
    Stream,
}

#[derive(Clone, Copy)]
pub(super) struct Options {
    pub(super) takeover: bool,
    pub(super) input: Input,
    pub(super) stream: StreamConfig,
    pub(super) follow_rate: bool,
    pub(super) auto_output: bool,
    pub(super) reconnect: bool,
    pub(super) pause_awdl: bool,
}

pub(super) enum Update {
    Event(Event),
    Finished { failure: Option<ExitStatus> },
}

pub(super) struct Worker {
    child: Child,
    lifecycle: Lifecycle,
    events: Receiver<io::Result<Event>>,
    route_on_capture: bool,
    // Fields drop after Worker::drop has reaped a force-quit child.
    output_route: Option<OutputRoute>,
}

impl Worker {
    pub(super) fn start(operation: Operation, address: &str, options: Options) -> io::Result<Self> {
        let mut command = Command::new(env::current_exe()?);
        command.arg("--tui-events").arg(match operation {
            Operation::Probe => "probe",
            Operation::Test => "test",
            Operation::Stream => "stream",
        });
        if options.takeover {
            command.arg("--takeover");
        }
        if options.pause_awdl && matches!(operation, Operation::Stream | Operation::Test) {
            command.arg("--pause-awdl");
        }
        if operation == Operation::Stream {
            command.arg("--input").arg(match options.input {
                Input::Hal => "hal",
                Input::Tap => "tap",
            });
            let mode = options.stream.bitrate;
            let kbps = mode.ceiling().kbps_at(options.stream.sample_rate);
            let bitrate = match mode {
                BitrateMode::Auto => "auto".to_owned(),
                BitrateMode::AutoSq => format!("auto-max:{kbps}"),
                BitrateMode::Fixed(_) => kbps.to_string(),
            };
            let Some(depth) = options.stream.bit_depth.to_possible_value() else {
                unreachable!("all PCM formats have CLI values");
            };
            let Some(channel_mode) = options.stream.channel_mode.to_possible_value() else {
                unreachable!("all channel modes have CLI values");
            };
            let Some(crossfeed) = options.stream.crossfeed.to_possible_value() else {
                unreachable!("all crossfeed modes have CLI values");
            };
            command
                .arg("--sample-rate")
                .arg(options.stream.sample_rate.hz().to_string());
            command.arg("--bit-depth").arg(depth.get_name());
            command.arg("--bitrate").arg(bitrate);
            command.arg("--channel-mode").arg(channel_mode.get_name());
            command.arg("--crossfeed").arg(crossfeed.get_name());
            if options.follow_rate {
                command.arg("--follow-rate");
            }
            if options.reconnect {
                command.arg("--reconnect");
            }
        }
        let mut child = command
            .process_group(0)
            .env(crate::bluetooth::WORKER_GROUP, "1")
            .arg("--")
            .arg(address)
            .stdin(if operation == Operation::Stream {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()?;
        let stdout = child.stdout.take();
        let (sender, events) = mpsc::channel();
        let worker = Self {
            child,
            lifecycle: Lifecycle::new(operation),
            events,
            route_on_capture: operation == Operation::Stream
                && options.auto_output
                && matches!(options.input, Input::Hal),
            output_route: None,
        };
        thread::Builder::new().spawn(move || {
            let Some(stdout) = stdout else {
                panic!("the worker was spawned with piped stdout");
            };
            for line in BufReader::new(stdout).lines() {
                let event =
                    line.and_then(|line| serde_json::from_str(&line).map_err(io::Error::from));
                if sender.send(event).is_err() {
                    break;
                }
            }
        })?;
        Ok(worker)
    }

    pub(super) fn configure(&mut self, config: StreamConfig) -> io::Result<()> {
        let Some(input) = self.child.stdin.as_mut() else {
            unreachable!("only stream workers receive settings");
        };
        serde_json::to_writer(&mut *input, &config)?;
        input.write_all(b"\n")
    }

    pub(super) fn poll(&mut self) -> io::Result<Option<Update>> {
        match self.events.try_recv() {
            Ok(event) => {
                let event = event?;
                if matches!(event, Event::Playback(playback::Event::Connecting)) {
                    self.lifecycle
                        .handler_ready(|| terminate(&mut self.child))?;
                }
                // Restore default output while waiting for a disconnected headset.
                if matches!(event, Event::Playback(playback::Event::Reconnecting { .. }))
                    && self.output_route.take().is_some()
                {
                    self.route_on_capture = !self.stopping();
                }
                // CaptureReady repeats on reconfiguration. Never override a later manual switch.
                if matches!(event, Event::Playback(playback::Event::CaptureReady { .. }))
                    && std::mem::take(&mut self.route_on_capture)
                    && self.child.try_wait()?.is_none()
                {
                    self.output_route = OutputRoute::switch_to_btpipe();
                }
                Ok(Some(Update::Event(event)))
            }
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => {
                Ok(self.child.try_wait()?.map(|status| Update::Finished {
                    failure: self.lifecycle.exited(status),
                }))
            }
        }
    }

    pub(super) fn stopping(&self) -> bool {
        self.lifecycle.stopping()
    }

    pub(super) fn stop(&mut self) -> io::Result<()> {
        self.route_on_capture = false;
        self.lifecycle.stop(|| terminate(&mut self.child))
    }
}

fn terminate(child: &mut Child) -> io::Result<()> {
    if child.try_wait()?.is_none() {
        // SAFETY: An unreaped Child owns this PID, so it cannot have been reused.
        if unsafe { libc::kill(child.id().cast_signed(), libc::SIGTERM) } != 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                return Err(error);
            }
        }
    }
    Ok(())
}

impl Drop for Worker {
    fn drop(&mut self) {
        // Normal completion has already reaped the child in poll(). The TUI
        // also drops the worker on forced quit, when SIGTERM has not worked.
        if let Ok(None) = self.child.try_wait() {
            // SAFETY: The unreaped worker leads a private group containing its
            // Classic channel owners. SIGTERM above only targets the worker.
            if unsafe { libc::killpg(self.child.id().cast_signed(), libc::SIGKILL) } == 0 {
                let _ = self.child.wait();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    #[test]
    fn forced_quit_reaches_blocked_members_of_the_worker_group() -> io::Result<()> {
        let child = Command::new("/bin/sleep")
            .arg("5")
            .process_group(0)
            .spawn()?;
        let group = child.id().cast_signed();
        let worker = Worker {
            child,
            lifecycle: Lifecycle::new(Operation::Stream),
            events: mpsc::channel().1,
            route_on_capture: false,
            output_route: None,
        };
        let mut owner = Command::new("/bin/sleep")
            .arg("5")
            .process_group(group)
            .spawn()?;
        drop(worker);
        assert_eq!(owner.wait()?.signal(), Some(libc::SIGKILL));
        Ok(())
    }
}
