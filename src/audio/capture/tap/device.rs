use super::StereoFrame;
use crate::{
    audio::{
        convert::stereo_float_format,
        core_audio::{check, global_property, read_property, status_error},
    },
    stream_wake,
};
use block2::RcBlock;
use coreaudio_sys::{
    AudioBuffer, AudioBufferList, AudioDeviceCreateIOProcID, AudioDeviceDestroyIOProcID,
    AudioDeviceIOProcID, AudioDeviceStart, AudioDeviceStop, AudioHardwareCreateAggregateDevice,
    AudioHardwareDestroyAggregateDevice, AudioObjectAddPropertyListenerBlock, AudioObjectID,
    AudioObjectRemovePropertyListenerBlock, AudioTimeStamp, OSStatus,
    kAudioDevicePropertyNominalSampleRate, kAudioDeviceUnsupportedFormatError,
    kAudioFormatFlagIsFloat, kAudioFormatLinearPCM, kAudioObjectUnknown, kAudioTapPropertyFormat,
};
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::{AnyThread, runtime::AnyObject};
use objc2_core_audio::{
    AudioHardwareCreateProcessTap, AudioHardwareDestroyProcessTap, AudioObjectPropertyAddress,
    CATapDescription, CATapMuteBehavior,
};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSUUID, ns_string};
use rtrb::Producer;
use std::{
    ffi::c_void,
    io, ptr, slice,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

type PropertyListener = RcBlock<dyn Fn(u32, *const AudioObjectPropertyAddress)>;
const UNSUPPORTED_FORMAT: OSStatus = kAudioDeviceUnsupportedFormatError as OSStatus;

pub(super) struct RateListener {
    device: AudioObjectID,
    queue: DispatchRetained<DispatchQueue>,
    listener: PropertyListener,
}

impl RateListener {
    pub(super) fn start(device: AudioObjectID, changed: Arc<AtomicBool>) -> io::Result<Self> {
        let queue = DispatchQueue::new("dev.btpipe.tap-rate", None);
        let listener: PropertyListener = RcBlock::new(move |_, _| {
            changed.store(true, Ordering::Release);
            stream_wake::notify();
        });
        // SAFETY: Core Audio retains the listener and queue until removal in Drop.
        check(unsafe {
            AudioObjectAddPropertyListenerBlock(
                device,
                &global_property(kAudioDevicePropertyNominalSampleRate),
                DispatchRetained::as_ptr(&queue).as_ptr().cast(),
                RcBlock::as_ptr(&listener).cast::<c_void>(),
            )
        })
        .map_err(|status| status_error("observe Process Tap sample rate", status))?;
        Ok(Self {
            device,
            queue,
            listener,
        })
    }
}

impl Drop for RateListener {
    fn drop(&mut self) {
        // SAFETY: Uses the same queue, property address, and block as registration.
        unsafe {
            AudioObjectRemovePropertyListenerBlock(
                self.device,
                &global_property(kAudioDevicePropertyNominalSampleRate),
                DispatchRetained::as_ptr(&self.queue).as_ptr().cast(),
                RcBlock::as_ptr(&self.listener).cast::<c_void>(),
            );
        }
        self.queue.exec_sync(|| {});
    }
}

pub(super) struct TapObject(AudioObjectID);

impl TapObject {
    pub(super) fn create() -> io::Result<(Self, objc2::rc::Retained<CATapDescription>)> {
        let mut tap = kAudioObjectUnknown;
        // SAFETY: The description is initialized with an empty exclusion list
        // and lives through tap creation. The output receives one AudioObjectID.
        let (description, status) = unsafe {
            let description = CATapDescription::initStereoGlobalTapButExcludeProcesses(
                CATapDescription::alloc(),
                &NSArray::new(),
            );
            description.setName(ns_string!("btpipe System Audio"));
            description.setPrivate(true);
            description.setMuteBehavior(CATapMuteBehavior::MutedWhenTapped);
            let status = AudioHardwareCreateProcessTap(Some(&description), &mut tap);
            (description, status)
        };
        check(status).map_err(|status| status_error("create Core Audio Process Tap", status))?;
        Ok((Self(tap), description))
    }

    pub(super) fn check_format(&self) -> io::Result<()> {
        let mut format = stereo_float_format(0.0);
        // SAFETY: This property writes an AudioStreamBasicDescription.
        unsafe { read_property(self.0, kAudioTapPropertyFormat, &mut format) }
            .map_err(|status| status_error("read Process Tap format", status))?;
        if format.mFormatID != kAudioFormatLinearPCM
            || format.mFormatFlags & kAudioFormatFlagIsFloat == 0
            || format.mBitsPerChannel != 32
            || format.mChannelsPerFrame != 2
        {
            return Err(status_error("read Process Tap format", UNSUPPORTED_FORMAT));
        }
        Ok(())
    }
}

impl Drop for TapObject {
    fn drop(&mut self) {
        // SAFETY: This object owns the tap, and the aggregate has been destroyed.
        unsafe { AudioHardwareDestroyProcessTap(self.0) };
    }
}

pub(super) struct AggregateDevice(pub(super) AudioObjectID);

impl AggregateDevice {
    pub(super) fn create(description: &CATapDescription) -> io::Result<Self> {
        // SAFETY: The description owns a live UUID.
        let tap_uid = unsafe { description.UUID() }.UUIDString();
        let tap_entry = NSDictionary::from_slices(&[ns_string!("uid")], &[&*tap_uid]);
        let taps = NSArray::from_retained_slice(&[tap_entry]);
        let device_uid = NSUUID::UUID().UUIDString();
        let private = NSNumber::numberWithBool(true);
        // The private aggregate has only the tap as input. A physical subdevice
        // could also expose microphone streams.
        let properties: objc2::rc::Retained<NSDictionary<_, AnyObject>> = NSDictionary::from_slices(
            &[
                ns_string!("name"),
                ns_string!("uid"),
                ns_string!("private"),
                ns_string!("taps"),
            ],
            &[
                ns_string!("btpipe System Audio").as_ref(),
                (*device_uid).as_ref(),
                (*private).as_ref(),
                (*taps).as_ref(),
            ],
        );
        let mut device = kAudioObjectUnknown;
        // SAFETY: NSDictionary and CFDictionary are toll-free bridged. This
        // dictionary contains only the supported aggregate properties.
        let status = unsafe {
            AudioHardwareCreateAggregateDevice(ptr::from_ref(&*properties).cast(), &mut device)
        };
        check(status).map_err(|status| status_error("create private tap aggregate", status))?;
        Ok(Self(device))
    }

    pub(super) fn sample_rate(&self) -> io::Result<f64> {
        self.sample_rate_status()
            .map_err(|status| status_error("read capture device sample rate", status))
    }

    pub(super) fn sample_rate_status(&self) -> Result<f64, OSStatus> {
        let mut rate = 0.0_f64;
        // SAFETY: This property writes the device's f64 nominal sample rate.
        unsafe { read_property(self.0, kAudioDevicePropertyNominalSampleRate, &mut rate) }?;
        if rate <= 0.0 || !rate.is_finite() {
            return Err(UNSUPPORTED_FORMAT);
        }
        Ok(rate)
    }
}

impl Drop for AggregateDevice {
    fn drop(&mut self) {
        // SAFETY: This object owns the aggregate, and the IOProc has stopped.
        unsafe { AudioHardwareDestroyAggregateDevice(self.0) };
    }
}

struct IoContext {
    producer: Producer<StereoFrame>,
    overflowed: Arc<AtomicBool>,
}

pub(super) struct IoProc {
    device: AudioObjectID,
    id: AudioDeviceIOProcID,
    running: bool,
    context: *mut IoContext,
}

impl IoProc {
    pub(super) fn start(
        device: AudioObjectID,
        producer: Producer<StereoFrame>,
        overflowed: Arc<AtomicBool>,
    ) -> io::Result<Self> {
        let mut io = Self {
            device,
            id: None,
            running: false,
            context: Box::into_raw(Box::new(IoContext {
                producer,
                overflowed,
            })),
        };
        // SAFETY: The context address stays stable. Core Audio runs the IOProc
        // serially for this device. Only that callback accesses the producer.
        let status = unsafe {
            AudioDeviceCreateIOProcID(device, Some(copy_tap_audio), io.context.cast(), &mut io.id)
        };
        check(status).map_err(|status| status_error("register Process Tap callback", status))?;
        // SAFETY: The IOProc was registered with this aggregate device.
        check(unsafe { AudioDeviceStart(device, io.id) })
            .map_err(|status| status_error("start system audio capture", status))?;
        io.running = true;
        Ok(io)
    }
}

impl Drop for IoProc {
    fn drop(&mut self) {
        // SAFETY: The live IOProc is stopped and unregistered before reclaiming
        // the context. The aggregate outlives this IoProc.
        unsafe {
            if self.running {
                AudioDeviceStop(self.device, self.id);
            }
            if self.id.is_some() {
                AudioDeviceDestroyIOProcID(self.device, self.id);
            }
            drop(Box::from_raw(self.context));
        }
    }
}

unsafe extern "C" fn copy_tap_audio(
    _: AudioObjectID,
    _: *const AudioTimeStamp,
    input: *const AudioBufferList,
    _: *const AudioTimeStamp,
    _: *mut AudioBufferList,
    _: *const AudioTimeStamp,
    context: *mut c_void,
) -> OSStatus {
    // SAFETY: Core Audio provides the declared number of buffers for this call.
    let (count, buffers) = unsafe {
        if input.is_null() || (*input).mNumberBuffers == 0 {
            return 0;
        }
        (
            (*input).mNumberBuffers,
            (&raw const (*input).mBuffers).cast::<AudioBuffer>(),
        )
    };
    // SAFETY: At least one buffer is present and only the IOProc uses IoContext.
    let (first, io) = unsafe { (&*buffers, &mut *context.cast::<IoContext>()) };
    if first.mData.is_null() {
        return 0;
    }

    let written = if first.mNumberChannels == 2 {
        // SAFETY: The validated tap format is stereo f32. Core Audio supplies
        // interleaved frames when the buffer has both channels.
        let frames = unsafe {
            slice::from_raw_parts(
                first.mData.cast::<StereoFrame>(),
                first.mDataByteSize as usize / size_of::<StereoFrame>(),
            )
        };
        enqueue(io, frames.iter().copied())
    } else if first.mNumberChannels == 1 && count == 2 {
        // SAFETY: The reported count guarantees a second buffer in this list.
        let second = unsafe { &*buffers.add(1) };
        if second.mNumberChannels != 1 || second.mData.is_null() {
            return 0;
        }
        let frames = first.mDataByteSize.min(second.mDataByteSize) as usize / size_of::<f32>();
        // SAFETY: Both buffers provide frames f32 samples for the duration of this callback.
        let (left, right) = unsafe {
            (
                slice::from_raw_parts(first.mData.cast::<f32>(), frames),
                slice::from_raw_parts(second.mData.cast::<f32>(), frames),
            )
        };
        enqueue(
            io,
            left.iter().zip(right).map(|(&left, &right)| [left, right]),
        )
    } else {
        return 0;
    };
    if written != 0 {
        stream_wake::notify();
    }
    0
}

fn enqueue(io: &mut IoContext, frames: impl ExactSizeIterator<Item = StereoFrame>) -> usize {
    // The consumer can only free slots. Discard excess input without blocking.
    let incoming = frames.len();
    let count = incoming.min(io.producer.slots());
    if count < incoming {
        io.overflowed.store(true, Ordering::Release);
    }
    let Ok(chunk) = io.producer.write_chunk_uninit(count) else {
        unreachable!("producer has this many slots")
    };
    chunk.fill_from_iter(frames)
}

#[cfg(test)]
mod tests {
    use super::super::buffer::{read_direct, trim_backlog};
    use super::*;
    use rtrb::RingBuffer;

    #[test]
    fn direct_read_and_backlog_trim_preserve_newest_frames() {
        let (producer, mut consumer) = RingBuffer::new(32);
        let overflowed = Arc::new(AtomicBool::new(false));
        let mut io = IoContext {
            producer,
            overflowed: Arc::clone(&overflowed),
        };

        let frames: Vec<StereoFrame> = (0..40)
            .map(|index| [index as f32, -(index as f32)])
            .collect();
        let written = enqueue(&mut io, frames.into_iter());
        assert_eq!(written, 32);
        assert!(overflowed.load(Ordering::Acquire));

        let dropped = trim_backlog(&mut consumer, 16, 4);
        assert_eq!(dropped, 28);
        assert_eq!(consumer.slots(), 4);

        let mut stereo = [0.0_f32; 8];
        assert_eq!(read_direct(&mut consumer, &mut stereo), 4);
        assert_eq!(stereo, [28.0, -28.0, 29.0, -29.0, 30.0, -30.0, 31.0, -31.0]);
    }
}
