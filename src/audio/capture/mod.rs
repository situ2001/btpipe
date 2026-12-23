mod tap;

use self::tap::ProcessTap;
use super::{
    core_audio::status_error,
    hal::HalCapture,
    pcm::{BlockBuffer, CapturedBlock, SampleRate},
};
use serde::{Deserialize, Serialize};
use std::{io, time::Instant};
use tracing::{Level, debug, enabled, trace};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, clap::ValueEnum)]
pub enum Input {
    Tap,
    Hal,
}

impl Input {
    pub fn preflight(self) -> io::Result<()> {
        match self {
            Self::Tap => Ok(()),
            Self::Hal => HalCapture::preflight(),
        }
    }
}

enum Source {
    Tap(ProcessTap),
    Hal(HalCapture),
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CaptureOptions {
    pub sync_hal_rate: bool,
    pub auto_output: bool,
}

pub struct SystemAudio {
    source: Source,
    buffer: BlockBuffer,
}

impl SystemAudio {
    pub fn start(input: Input, rate: SampleRate, options: CaptureOptions) -> io::Result<Self> {
        let source = match input {
            Input::Tap => Source::Tap(ProcessTap::open(f64::from(rate.hz()))?),
            Input::Hal => Source::Hal(HalCapture::open(
                rate,
                options.sync_hal_rate,
                options.auto_output,
            )?),
        };
        debug!(?input, "audio input opened");
        Ok(Self {
            source,
            buffer: BlockBuffer::new(),
        })
    }

    pub fn set_reported_latency_tenths_ms(&self, tenths_ms: u16) {
        if let Source::Hal(hal) = &self.source {
            hal.set_latency_tenths_ms(tenths_ms);
        }
    }

    pub fn source_rate_hz(&self) -> u32 {
        match &self.source {
            Source::Tap(tap) => tap.input_rate_hz(),
            Source::Hal(hal) => hal.sample_rate_hz(),
        }
    }

    pub fn take_source_rate_change(&mut self) -> Option<u32> {
        match &mut self.source {
            Source::Tap(tap) => tap.take_rate_changed(),
            Source::Hal(hal) => hal.take_rate_changed(),
        }
    }

    pub fn set_rate(&mut self, rate: SampleRate, sync_hal_rate: bool) -> io::Result<()> {
        match &mut self.source {
            Source::Tap(tap) => tap.set_rate(f64::from(rate.hz()))?,
            Source::Hal(hal) => hal.set_rate(rate, sync_hal_rate)?,
        }
        self.mark_discontinuity()
    }

    pub(crate) fn mark_discontinuity(&mut self) -> io::Result<()> {
        self.buffer.mark_discontinuity();
        match &mut self.source {
            Source::Tap(tap) => tap.discard_buffered(),
            Source::Hal(hal) => hal.discard_buffered(),
        }
        .map_err(|status| status_error("reset PCM converter", status))
    }

    /// Collect exactly one encoder block without padding short capture reads.
    pub fn read_block(&mut self) -> io::Result<Option<CapturedBlock<'_>>> {
        let requested_frames = self.buffer.remaining_frames();
        let started = enabled!(Level::TRACE).then(Instant::now);
        let (input, result) = match &mut self.source {
            Source::Tap(tap) => (
                Input::Tap,
                tap.read(&mut self.buffer).map(|frames| (frames, None)),
            ),
            Source::Hal(hal) => (Input::Hal, hal.read(&mut self.buffer)),
        };
        if let Some(started) = started {
            let elapsed_us = started.elapsed().as_micros();
            let (frames, fetched) = result.unwrap_or_default();
            trace!(
                ?input,
                requested_frames,
                received_frames = frames,
                hal_fetched_frames = fetched,
                elapsed_us,
                status = result.err().unwrap_or_default(),
                "PCM read"
            );
        }
        let (frames, _) = result.map_err(|status| {
            let operation = match input {
                Input::Tap => "read Process Tap",
                Input::Hal => "read btpipe Output",
            };
            status_error(operation, status)
        })?;
        Ok(self.buffer.finish_read(frames))
    }

    /// After a short read, Tap wakes the stream; HAL needs another fetch.
    pub fn next_read_deadline(&self) -> Option<Instant> {
        match &self.source {
            Source::Tap(_) => None,
            Source::Hal(hal) => Some(hal.next_fetch()),
        }
    }
}
