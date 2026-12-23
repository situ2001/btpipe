use crate::{
    bluetooth::avdtp::Sink,
    playback::{self, Control},
    stream_wake,
};
use serde::{Deserialize, Serialize};
use std::{
    io::{self, BufRead, Write},
    sync::mpsc,
    thread,
};

#[derive(Deserialize, Serialize)]
pub(crate) enum Event {
    Playback(playback::Event),
    Probe { device: String, sinks: Vec<Sink> },
    Error(String),
}

pub(crate) fn controls(enabled: bool) -> io::Result<mpsc::Receiver<Control>> {
    let (sender, receiver) = mpsc::channel();
    if enabled {
        thread::Builder::new().spawn(move || {
            for line in io::stdin().lock().lines().map_while(Result::ok) {
                let decoded = serde_json::from_str(&line);
                match decoded {
                    Ok(control) => {
                        if sender.send(control).is_err() {
                            return;
                        }
                        stream_wake::notify();
                    }
                    Err(error) => tracing::warn!(%error, "Invalid playback command"),
                }
            }
            // The TUI may exit without sending SIGTERM to our process group.
            // EOF also wakes a worker blocked waiting for audio.
            stream_wake::request_stop();
        })?;
    }
    Ok(receiver)
}

pub(crate) fn report(run: impl FnOnce(&mut dyn FnMut(Event)) -> io::Result<()>) -> io::Result<()> {
    let (sender, receiver) = mpsc::channel();
    // Pipe I/O runs outside the playback loop. Progress is emitted once per second of audio.
    let writer = thread::Builder::new().spawn(move || -> io::Result<()> {
        let mut output = io::stdout().lock();
        for event in receiver {
            serde_json::to_writer(&mut output, &event)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
        Ok(())
    })?;
    let result = run(&mut |event| {
        let _ = sender.send(event);
    });
    if let Err(error) = &result {
        let _ = sender.send(Event::Error(error.to_string()));
    }
    drop(sender);
    let written = writer
        .join()
        .map_err(|_| io::Error::other("playback event writer panicked"))?;
    result.and(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::File,
        io::Read,
        process::{Command, Stdio},
    };

    #[test]
    fn tui_eof_stops_and_wakes_an_idle_worker() -> io::Result<()> {
        // Stop state and signal handlers are process-wide.
        const CHILD: &str = "BTPIPE_TEST_TUI_EOF";
        if std::env::var_os(CHILD).is_some() {
            let wake = stream_wake::watch_stop()?;
            let receiver = controls(true)?;
            assert!(receiver.recv().is_err());
            assert!(stream_wake::stopping());
            let mut pipe = File::from(wake.fd().try_clone_to_owned()?);
            return pipe.read_exact(&mut [0]);
        }

        let mut worker = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "tui::protocol::tests::tui_eof_stops_and_wakes_an_idle_worker",
            ])
            .env(CHILD, "1")
            .stdin(Stdio::piped())
            .spawn()?;
        drop(worker.stdin.take());
        assert!(worker.wait()?.success());
        Ok(())
    }
}
