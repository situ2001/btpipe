use super::{
    convert::{Converter, INPUT_NOT_READY},
    core_audio::status_error,
    encoder::{FRAMES_PER_BLOCK, PcmBlock, SAMPLES_PER_BLOCK, SampleRate},
    hal::HalInput,
    tap::ProcessTap,
};
use coreaudio_sys::{
    AudioBuffer, AudioBufferList, AudioConverterRef, AudioStreamPacketDescription, OSStatus,
};
use serde::{Deserialize, Serialize};
use std::{ffi::c_void, io, ptr, time::Instant};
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
            Self::Hal => HalInput::preflight(),
        }
    }
}

enum Source {
    Tap(ProcessTap),
    Hal {
        input: HalInput,
        resampler: Option<HalResampler>,
    },
}

struct HalResampler {
    converter: Converter,
    staging: Vec<f32>,
}

struct HalRead<'a> {
    input: &'a mut HalInput,
    staging: &'a mut Vec<f32>,
    fetched: Option<u32>,
}

unsafe extern "C" fn read_hal(
    _: AudioConverterRef,
    packets: *mut u32,
    data: *mut AudioBufferList,
    _: *mut *mut AudioStreamPacketDescription,
    context: *mut c_void,
) -> OSStatus {
    // SAFETY: Converter::read supplies a live HalRead and Core Audio supplies
    // a writable packet count and one buffer descriptor for interleaved stereo.
    let (read, requested) = unsafe { (&mut *context.cast::<HalRead<'_>>(), &mut *packets) };
    read.staging.resize(*requested as usize * 2, 0.0);
    let (frames, fetched) = match read.input.read(read.staging) {
        Ok(value) => value,
        Err(status) => return status,
    };
    if let Some(fetched) = fetched {
        *read.fetched.get_or_insert(0) += fetched;
    }
    *requested = frames;
    // SAFETY: The staging data remains valid until the next callback.
    unsafe {
        data.write(AudioBufferList {
            mNumberBuffers: 1,
            mBuffers: [AudioBuffer {
                mNumberChannels: 2,
                mDataByteSize: frames * 2 * size_of::<f32>() as u32,
                mData: if frames == 0 {
                    ptr::null_mut()
                } else {
                    read.staging.as_mut_ptr().cast()
                },
            }],
        });
    }
    if frames == 0 { INPUT_NOT_READY } else { 0 }
}

impl HalResampler {
    fn at_rates(input_rate_hz: u32, output_rate: SampleRate) -> io::Result<Option<Self>> {
        Self::at_rates_status(input_rate_hz, output_rate)
            .map_err(|status| status_error("create PCM converter", status))
    }

    fn at_rates_status(
        input_rate_hz: u32,
        output_rate: SampleRate,
    ) -> Result<Option<Self>, OSStatus> {
        if input_rate_hz == output_rate.hz() {
            return Ok(None);
        }
        Ok(Some(Self {
            converter: Converter::new(f64::from(input_rate_hz), f64::from(output_rate.hz()))?,
            staging: Vec::new(),
        }))
    }

    fn read(
        &mut self,
        input: &mut HalInput,
        stereo: &mut [f32],
    ) -> Result<(u32, Option<u32>, bool), OSStatus> {
        let mut read = HalRead {
            input,
            staging: &mut self.staging,
            fetched: None,
        };
        // SAFETY: read_hal expects HalRead and returns staging memory that
        // stays live until the next callback.
        let frames = unsafe { self.converter.read(stereo, &mut read, Some(read_hal)) }?;
        let discontinuity = read.input.take_discontinuity();
        if discontinuity {
            self.converter.reset()?;
            return Ok((0, read.fetched, true));
        }
        Ok((frames, read.fetched, false))
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CaptureOptions {
    pub sync_hal_rate: bool,
    pub auto_output: bool,
}

pub struct SystemAudio {
    source: Source,
    output_rate: SampleRate,
    source_rate_changed: Option<u32>,
    buffer: PcmBlock,
    buffered_frames: usize,
}

impl SystemAudio {
    pub fn start(input: Input, rate: SampleRate, options: CaptureOptions) -> io::Result<Self> {
        let source = match input {
            Input::Tap => Source::Tap(ProcessTap::open(f64::from(rate.hz()))?),
            Input::Hal => {
                let hal = HalInput::open(options.auto_output)?;
                if options.sync_hal_rate && hal.sample_rate_hz() != rate.hz() {
                    let _ = hal.set_sample_rate(rate.hz());
                }
                let resampler = HalResampler::at_rates(hal.sample_rate_hz(), rate)?;
                Source::Hal {
                    input: hal,
                    resampler,
                }
            }
        };
        debug!(?input, "audio input opened");
        Ok(Self {
            source,
            output_rate: rate,
            source_rate_changed: None,
            buffer: [0.0; SAMPLES_PER_BLOCK],
            buffered_frames: 0,
        })
    }

    pub fn set_reported_latency_tenths_ms(&self, tenths_ms: u16) {
        if let Source::Hal { input, .. } = &self.source {
            input.set_latency_tenths_ms(tenths_ms);
        }
    }

    pub fn source_rate_hz(&self) -> u32 {
        match &self.source {
            Source::Tap(tap) => tap.input_rate_hz(),
            Source::Hal { input, .. } => input.sample_rate_hz(),
        }
    }

    pub fn take_source_rate_change(&mut self) -> Option<u32> {
        self.source_rate_changed.take()
    }

    pub fn set_rate(&mut self, rate: SampleRate, sync_hal_rate: bool) -> io::Result<()> {
        self.output_rate = rate;
        match &mut self.source {
            Source::Tap(tap) => tap.set_rate(f64::from(rate.hz()))?,
            Source::Hal { input, resampler } => {
                if sync_hal_rate && input.sample_rate_hz() != rate.hz() {
                    let _ = input.set_sample_rate(rate.hz());
                }
                *resampler = HalResampler::at_rates(input.sample_rate_hz(), rate)?;
            }
        }
        self.buffered_frames = 0;
        Ok(())
    }

    /// Collect exactly one encoder block without padding short capture reads.
    pub fn read_block(&mut self) -> io::Result<Option<&mut PcmBlock>> {
        let requested_frames = FRAMES_PER_BLOCK - self.buffered_frames;
        let started = enabled!(Level::TRACE).then(Instant::now);
        let (input, result) = self.read_source();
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
                Input::Hal => "read ldac-mac Output",
            };
            status_error(operation, status)
        })?;
        self.buffered_frames += frames as usize;
        if self.buffered_frames < FRAMES_PER_BLOCK {
            return Ok(None);
        }
        self.buffered_frames = 0;
        Ok(Some(&mut self.buffer))
    }

    fn read_source(&mut self) -> (Input, Result<(u32, Option<u32>), OSStatus>) {
        match &mut self.source {
            Source::Tap(tap) => {
                let result = tap.prepare().and_then(|discontinuity| {
                    if let Some(rate_hz) = tap.take_rate_changed() {
                        self.source_rate_changed = Some(rate_hz);
                    }
                    if discontinuity {
                        self.buffered_frames = 0;
                    }
                    let rest = &mut self.buffer[self.buffered_frames * 2..];
                    tap.read(rest).map(|frames| (frames, None))
                });
                (Input::Tap, result)
            }
            Source::Hal { input, resampler } => {
                let rest = &mut self.buffer[self.buffered_frames * 2..];
                let result = read_hal_source(input, resampler.as_mut(), rest).and_then(
                    |(frames, fetched, discontinuity)| {
                        if let Some(rate_hz) = input.take_rate_changed() {
                            self.source_rate_changed = Some(rate_hz);
                            *resampler = HalResampler::at_rates_status(rate_hz, self.output_rate)?;
                        }
                        if !discontinuity {
                            return Ok((frames, fetched));
                        }
                        self.buffered_frames = 0;
                        let (next_frames, next_fetched, _) =
                            read_hal_source(input, resampler.as_mut(), &mut self.buffer)?;
                        Ok((next_frames, combine_fetched(fetched, next_fetched)))
                    },
                );
                (Input::Hal, result)
            }
        }
    }

    /// After a short read, Tap wakes the stream; HAL needs another fetch.
    pub fn next_read_deadline(&self) -> Option<Instant> {
        match &self.source {
            Source::Tap(_) => None,
            Source::Hal { input, .. } => Some(input.next_fetch()),
        }
    }
}

fn read_hal_source(
    input: &mut HalInput,
    resampler: Option<&mut HalResampler>,
    stereo: &mut [f32],
) -> Result<(u32, Option<u32>, bool), OSStatus> {
    match resampler {
        Some(resampler) => resampler.read(input, stereo),
        None => {
            let (frames, fetched) = input.read(stereo)?;
            Ok((frames, fetched, input.take_discontinuity()))
        }
    }
}

fn combine_fetched(first: Option<u32>, second: Option<u32>) -> Option<u32> {
    match (first, second) {
        (Some(first), Some(second)) => Some(first + second),
        (Some(count), None) | (None, Some(count)) => Some(count),
        (None, None) => None,
    }
}
