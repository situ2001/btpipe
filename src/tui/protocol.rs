use crate::{
    bluetooth::avdtp::Sink,
    playback::{self, StreamConfig},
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

pub(crate) fn controls(enabled: bool) -> io::Result<mpsc::Receiver<StreamConfig>> {
    let (sender, receiver) = mpsc::channel();
    if enabled {
        thread::Builder::new().spawn(move || {
            for line in io::stdin().lock().lines().map_while(Result::ok) {
                let decoded = serde_json::from_str(&line);
                match decoded {
                    Ok(config) => {
                        if sender.send(config).is_err() {
                            break;
                        }
                        stream_wake::notify();
                    }
                    Err(error) => tracing::warn!(%error, "Invalid stream settings command"),
                }
            }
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
