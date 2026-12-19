use super::input::HalInput;
use crate::audio::{
    convert::{Converter, INPUT_NOT_READY},
    core_audio::status_error,
    pcm::{BlockBuffer, SampleRate},
};
use coreaudio_sys::{
    AudioBuffer, AudioBufferList, AudioConverterRef, AudioStreamPacketDescription, OSStatus,
};
use std::{ffi::c_void, io, ptr, time::Instant};

pub(in crate::audio) struct HalCapture {
    input: HalInput,
    resampler: Option<HalResampler>,
    output_rate: SampleRate,
    source_rate_changed: Option<u32>,
}

impl HalCapture {
    pub(in crate::audio) fn preflight() -> io::Result<()> {
        HalInput::preflight()
    }

    pub(in crate::audio) fn open(
        rate: SampleRate,
        sync_hal_rate: bool,
        auto_output: bool,
    ) -> io::Result<Self> {
        let mut capture = Self {
            input: HalInput::open(auto_output)?,
            resampler: None,
            output_rate: rate,
            source_rate_changed: None,
        };
        capture.set_rate(rate, sync_hal_rate)?;
        Ok(capture)
    }

    pub(in crate::audio) fn set_rate(
        &mut self,
        rate: SampleRate,
        sync_hal_rate: bool,
    ) -> io::Result<()> {
        self.output_rate = rate;
        if sync_hal_rate && self.input.sample_rate_hz() != rate.hz() {
            let _ = self.input.set_sample_rate(rate.hz());
        }
        self.resampler = HalResampler::at_rates(self.input.sample_rate_hz(), rate)
            .map_err(|status| status_error("create PCM converter", status))?;
        Ok(())
    }

    pub(in crate::audio) fn set_latency_tenths_ms(&self, tenths_ms: u16) {
        self.input.set_latency_tenths_ms(tenths_ms);
    }

    pub(in crate::audio) fn sample_rate_hz(&self) -> u32 {
        self.input.sample_rate_hz()
    }

    pub(in crate::audio) fn take_rate_changed(&mut self) -> Option<u32> {
        self.source_rate_changed.take()
    }

    pub(in crate::audio) fn next_fetch(&self) -> Instant {
        self.input.next_fetch()
    }

    pub(in crate::audio) fn discard_buffered(&mut self) -> Result<(), OSStatus> {
        self.input.discard_buffered();
        if let Some(resampler) = &mut self.resampler {
            resampler.converter.reset()?;
        }
        Ok(())
    }

    pub(in crate::audio) fn read(
        &mut self,
        buffer: &mut BlockBuffer,
    ) -> Result<(u32, Option<u32>), OSStatus> {
        let (frames, fetched, discontinuity) = self.read_frames(buffer.remaining())?;
        if let Some(rate_hz) = self.input.take_rate_changed() {
            self.source_rate_changed = Some(rate_hz);
            self.resampler = HalResampler::at_rates(rate_hz, self.output_rate)?;
        }
        if !discontinuity {
            return Ok((frames, fetched));
        }
        buffer.mark_discontinuity();
        let (frames, next_fetched, _) = self.read_frames(buffer.remaining())?;
        Ok((frames, combine_fetched(fetched, next_fetched)))
    }

    fn read_frames(&mut self, stereo: &mut [f32]) -> Result<(u32, Option<u32>, bool), OSStatus> {
        match &mut self.resampler {
            Some(resampler) => resampler.read(&mut self.input, stereo),
            None => {
                let (frames, fetched) = self.input.read(stereo)?;
                Ok((frames, fetched, self.input.take_discontinuity()))
            }
        }
    }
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
    fn at_rates(input_rate_hz: u32, output_rate: SampleRate) -> Result<Option<Self>, OSStatus> {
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

fn combine_fetched(first: Option<u32>, second: Option<u32>) -> Option<u32> {
    match (first, second) {
        (Some(first), Some(second)) => Some(first + second),
        (Some(count), None) | (None, Some(count)) => Some(count),
        (None, None) => None,
    }
}
