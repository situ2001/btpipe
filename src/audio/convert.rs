use super::core_audio::check;
use coreaudio_sys::{
    AudioBuffer, AudioBufferList, AudioConverterComplexInputDataProc, AudioConverterDispose,
    AudioConverterFillComplexBuffer, AudioConverterNew, AudioConverterRef, AudioConverterReset,
    AudioConverterSetProperty, AudioStreamBasicDescription, OSStatus, kAudioConverterQuality_Max,
    kAudioConverterSampleRateConverterQuality, kAudioFormatFlagIsFloat, kAudioFormatFlagIsPacked,
    kAudioFormatFlagsNativeEndian, kAudioFormatLinearPCM,
};
use std::ptr;

pub(super) const INPUT_NOT_READY: OSStatus = u32::from_be_bytes(*b"wait") as OSStatus;
type StereoFrame = [f32; 2];

pub(super) struct Converter(AudioConverterRef);

impl Converter {
    pub(super) fn new(input_rate: f64, output_rate: f64) -> Result<Self, OSStatus> {
        let mut raw = ptr::null_mut();
        // SAFETY: The PCM format descriptions and output pointer are valid.
        check(unsafe {
            AudioConverterNew(
                &stereo_float_format(input_rate),
                &stereo_float_format(output_rate),
                &mut raw,
            )
        })?;
        let converter = Self(raw);
        let quality = kAudioConverterQuality_Max;
        // SAFETY: quality is a u32 AudioConverter property value for this live converter.
        check(unsafe {
            AudioConverterSetProperty(
                converter.0,
                kAudioConverterSampleRateConverterQuality,
                size_of_val(&quality) as u32,
                (&raw const quality).cast(),
            )
        })?;
        Ok(converter)
    }

    pub(super) fn reset(&mut self) -> Result<(), OSStatus> {
        // SAFETY: This object owns the converter and no read is in progress.
        check(unsafe { AudioConverterReset(self.0) })
    }
    // The callback must satisfy Core Audio's input buffer lifetime contract
    // and accept the context type supplied here.
    pub(super) unsafe fn read<T>(
        &mut self,
        stereo: &mut [f32],
        context: &mut T,
        callback: AudioConverterComplexInputDataProc,
    ) -> Result<u32, OSStatus> {
        let mut frames = (stereo.len() / 2) as u32;
        let mut output = AudioBufferList {
            mNumberBuffers: 1,
            mBuffers: [AudioBuffer {
                mNumberChannels: 2,
                mDataByteSize: size_of_val(stereo) as u32,
                mData: stereo.as_mut_ptr().cast(),
            }],
        };
        // SAFETY: Core Audio calls the supplied callback synchronously; the
        // context and correctly sized output buffer stay live for the call.
        let status = unsafe {
            AudioConverterFillComplexBuffer(
                self.0,
                callback,
                (context as *mut T).cast(),
                &mut frames,
                &mut output,
                ptr::null_mut(),
            )
        };
        if status != INPUT_NOT_READY {
            check(status)?;
        }
        Ok(frames)
    }
}

impl Drop for Converter {
    fn drop(&mut self) {
        // SAFETY: This object owns the converter and no read is in progress.
        unsafe { AudioConverterDispose(self.0) };
    }
}

pub(super) fn stereo_float_format(rate: f64) -> AudioStreamBasicDescription {
    AudioStreamBasicDescription {
        mSampleRate: rate,
        mFormatID: kAudioFormatLinearPCM,
        mFormatFlags: kAudioFormatFlagIsFloat
            | kAudioFormatFlagIsPacked
            | kAudioFormatFlagsNativeEndian,
        mBytesPerPacket: size_of::<StereoFrame>() as u32,
        mFramesPerPacket: 1,
        mBytesPerFrame: size_of::<StereoFrame>() as u32,
        mChannelsPerFrame: 2,
        mBitsPerChannel: 32,
        mReserved: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::core_audio::status_error;
    use coreaudio_sys::AudioStreamPacketDescription;
    use std::{ffi::c_void, io};

    struct Input {
        remaining: usize,
        frames: [[f32; 2]; 1024],
    }

    unsafe extern "C" fn read_input(
        _: AudioConverterRef,
        packets: *mut u32,
        data: *mut AudioBufferList,
        _: *mut *mut AudioStreamPacketDescription,
        context: *mut c_void,
    ) -> OSStatus {
        // SAFETY: The test passes a live Input and Core Audio supplies
        // one writable buffer descriptor and packet count.
        let (input, packets) = unsafe { (&mut *context.cast::<Input>(), &mut *packets) };
        let frames = (*packets as usize)
            .min(input.remaining)
            .min(input.frames.len());
        input.remaining -= frames;
        *packets = frames as u32;
        // SAFETY: Input owns the samples until the conversion completes.
        unsafe {
            data.write(AudioBufferList {
                mNumberBuffers: 1,
                mBuffers: [AudioBuffer {
                    mNumberChannels: 2,
                    mDataByteSize: (frames * size_of::<StereoFrame>()) as u32,
                    mData: input.frames.as_mut_ptr().cast(),
                }],
            });
        }
        if frames == 0 { INPUT_NOT_READY } else { 0 }
    }

    #[test]
    fn core_audio_resampling_resumes_after_input_runs_dry() -> io::Result<()> {
        let mut converter = Converter::new(48_000.0, 96_000.0)
            .map_err(|status| status_error("create PCM converter", status))?;
        let mut input = Input {
            remaining: 0,
            frames: [[0.25, -0.25]; 1024],
        };
        let mut output = [0.0; 2 * 1024];
        // SAFETY: read_input accepts Input and returns its stable sample storage.
        let read = |converter: &mut Converter, output: &mut [f32], input: &mut Input| unsafe {
            converter
                .read(output, input, Some(read_input))
                .map_err(|status| status_error("convert PCM fixture", status))
        };
        assert_eq!(read(&mut converter, &mut output, &mut input)?, 0);
        input.remaining = input.frames.len();
        assert_eq!(read(&mut converter, &mut output, &mut input)?, 1024);
        assert!(
            input.remaining > 0,
            "upsampling should consume fewer than 1024 frames"
        );
        assert!((output[1024] - 0.25).abs() < 0.01);
        assert!((output[1025] + 0.25).abs() < 0.01);
        Ok(())
    }
}
