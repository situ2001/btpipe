use super::StereoFrame;
use crate::audio::convert::INPUT_NOT_READY;
use coreaudio_sys::{
    AudioBuffer, AudioBufferList, AudioConverterRef, AudioStreamPacketDescription, OSStatus,
};
use rtrb::Consumer;
use std::{ffi::c_void, ptr};

const CONVERTER_STAGING_FRAMES: usize = 4096;

pub(super) fn backlog_frames(rate_hz: f64, seconds: f64) -> usize {
    (rate_hz * seconds).ceil() as usize
}

pub(super) fn drain_all(consumer: &mut Consumer<StereoFrame>) -> usize {
    let available = consumer.slots();
    if available == 0 {
        return 0;
    }
    if let Ok(chunk) = consumer.read_chunk(available) {
        chunk.commit_all();
    }
    available
}

pub(super) fn trim_backlog(
    consumer: &mut Consumer<StereoFrame>,
    max_frames: usize,
    target: usize,
) -> usize {
    let available = consumer.slots();
    if available <= max_frames {
        return 0;
    }
    let drop_frames = available.saturating_sub(target);
    if drop_frames == 0 {
        return 0;
    }
    if let Ok(chunk) = consumer.read_chunk(drop_frames) {
        chunk.commit_all();
    }
    drop_frames
}

pub(super) fn read_direct(consumer: &mut Consumer<StereoFrame>, stereo: &mut [f32]) -> u32 {
    let frames = consumer.slots().min(stereo.len() / 2);
    if frames == 0 {
        return 0;
    }
    let Ok(chunk) = consumer.read_chunk(frames) else {
        unreachable!("consumer has this many frames")
    };
    let (first, second) = chunk.as_slices();
    let (dest, _) = stereo.as_chunks_mut::<2>();
    let (beginning, rest) = dest[..frames].split_at_mut(first.len());
    beginning.copy_from_slice(first);
    rest.copy_from_slice(second);
    chunk.commit_all();
    frames as u32
}

pub(super) struct ConverterInput {
    pub(super) consumer: Consumer<StereoFrame>,
    staging: Vec<StereoFrame>,
}

impl ConverterInput {
    pub(super) fn new(consumer: Consumer<StereoFrame>) -> Self {
        Self {
            consumer,
            staging: vec![[0.0; 2]; CONVERTER_STAGING_FRAMES],
        }
    }
}

pub(super) unsafe extern "C" fn read_input(
    _: AudioConverterRef,
    packets: *mut u32,
    data: *mut AudioBufferList,
    _: *mut *mut AudioStreamPacketDescription,
    context: *mut c_void,
) -> OSStatus {
    // SAFETY: ProcessTap::read supplies the live input. AudioConverter
    // provides a writable packet count and one output buffer descriptor.
    let (input, requested) = unsafe { (&mut *context.cast::<ConverterInput>(), &mut *packets) };
    let frames = input
        .consumer
        .slots()
        .min(*requested as usize)
        .min(input.staging.len());
    *requested = frames as u32;
    let mut buffer = AudioBuffer {
        mNumberChannels: 2,
        mDataByteSize: 0,
        mData: ptr::null_mut(),
    };
    if frames == 0 {
        // SAFETY: The converter provides space for one buffer description.
        unsafe {
            data.write(AudioBufferList {
                mNumberBuffers: 1,
                mBuffers: [buffer],
            })
        };
        return INPUT_NOT_READY;
    }

    // Staging stays valid until the next callback, so the IOProc can reuse
    // the ring slots immediately after this copy.
    let Ok(chunk) = input.consumer.read_chunk(frames) else {
        unreachable!("consumer has this many frames")
    };
    let (first, second) = chunk.as_slices();
    let (beginning, end) = input.staging[..frames].split_at_mut(first.len());
    beginning.copy_from_slice(first);
    end.copy_from_slice(second);
    chunk.commit_all();
    buffer.mDataByteSize = (frames * size_of::<StereoFrame>()) as u32;
    buffer.mData = input.staging.as_mut_ptr().cast();
    // SAFETY: The converter provides space for one buffer description.
    unsafe {
        data.write(AudioBufferList {
            mNumberBuffers: 1,
            mBuffers: [buffer],
        })
    };
    0
}
