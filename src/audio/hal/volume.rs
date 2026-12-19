use super::{CfOwned, UNSPECIFIED, device, driver, set_property};
use crate::{
    audio::core_audio::{check, global_property, read_property, status_error},
    hal_protocol::{
        HARDWARE_VOLUME_PROPERTY, HardwareVolumeUpdate, RELEASE_HARDWARE_VOLUME, VOLUME_CHANGED,
    },
};
use block2::RcBlock;
use coreaudio_sys::{
    AudioObjectAddPropertyListenerBlock, AudioObjectGetPropertyData,
    AudioObjectGetPropertyDataSize, AudioObjectHasProperty, AudioObjectID,
    AudioObjectRemovePropertyListenerBlock, CFDataCreate, CFIndex, OSStatus,
    kAudioHardwareUnknownPropertyError, kAudioLevelControlPropertyScalarValue,
    kAudioObjectPropertyClass, kAudioObjectPropertyControlList, kAudioObjectUnknown,
    kAudioVolumeControlClassID,
};
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2_core_audio::AudioObjectPropertyAddress;
use std::{
    ffi::c_void,
    io,
    os::{fd::AsRawFd, unix::net::UnixStream},
    ptr,
};

const UNKNOWN_PROPERTY: OSStatus = kAudioHardwareUnknownPropertyError as OSStatus;

fn volume_control(device: AudioObjectID) -> Result<AudioObjectID, OSStatus> {
    let address = global_property(kAudioObjectPropertyControlList);
    let mut size = 0;
    // SAFETY: The control list takes no qualifier and writes its byte count to size.
    check(unsafe { AudioObjectGetPropertyDataSize(device, &address, 0, ptr::null(), &mut size) })?;
    let mut controls = vec![kAudioObjectUnknown; size as usize / size_of::<AudioObjectID>()];
    size = size_of_val(controls.as_slice()) as u32;
    // SAFETY: The controls array has size writable bytes for the AudioObjectIDs.
    check(unsafe {
        AudioObjectGetPropertyData(
            device,
            &address,
            0,
            ptr::null(),
            &mut size,
            controls.as_mut_ptr().cast(),
        )
    })?;
    controls.truncate(size as usize / size_of::<AudioObjectID>());
    controls
        .into_iter()
        .find(|control| {
            let mut class = 0_u32;
            // SAFETY: The class property is a u32 AudioClassID.
            unsafe { read_property(*control, kAudioObjectPropertyClass, &mut class) }.is_ok()
                && class == kAudioVolumeControlClassID
        })
        .ok_or(UNKNOWN_PROPERTY)
}

fn commit_volume(
    driver: AudioObjectID,
    expected_scalar: f32,
    confirmed_level: i32,
) -> Result<(), OSStatus> {
    let update = HardwareVolumeUpdate {
        expected_scalar,
        confirmed_level,
    };
    // SAFETY: CFDataCreate copies the initialized C-layout payload and returns an owned reference.
    let data = unsafe {
        CfOwned::from_owned(CFDataCreate(
            ptr::null(),
            (&raw const update).cast(),
            size_of_val(&update) as CFIndex,
        ))
    }
    .ok_or(UNSPECIFIED)?;
    set_property(driver, HARDWARE_VOLUME_PROPERTY, &data)
}

type VolumeListener = RcBlock<dyn Fn(u32, *const AudioObjectPropertyAddress)>;

pub(crate) struct HalVolume {
    driver: AudioObjectID,
    control: AudioObjectID,
    queue: DispatchRetained<DispatchQueue>,
    listener: VolumeListener,
}

impl HalVolume {
    pub(crate) fn open(notifier: UnixStream) -> io::Result<Self> {
        Self::register(notifier).map_err(|status| status_error("observe HAL volume", status))
    }

    fn register(notifier: UnixStream) -> Result<Self, OSStatus> {
        let driver = driver()?.ok_or(UNKNOWN_PROPERTY)?;
        // SAFETY: The address names the custom property on the driver object.
        if unsafe { AudioObjectHasProperty(driver, &global_property(HARDWARE_VOLUME_PROPERTY)) }
            == 0
        {
            return Err(UNKNOWN_PROPERTY);
        }
        let control = volume_control(device().ok_or(UNKNOWN_PROPERTY)?)?;
        let no_sigpipe = 1_i32;
        // SAFETY: The notifier is live and SO_NOSIGPIPE takes an int.
        if unsafe {
            libc::setsockopt(
                notifier.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                (&raw const no_sigpipe).cast(),
                size_of_val(&no_sigpipe) as libc::socklen_t,
            )
        } != 0
        {
            return Err(UNSPECIFIED);
        }

        let queue = DispatchQueue::new("dev.btpipe.hal-volume", None);
        let listener: VolumeListener = RcBlock::new(move |_, _| notify_volume(&notifier));
        // SAFETY: Core Audio retains the listener and queue. The listener owns its socket.
        check(unsafe {
            AudioObjectAddPropertyListenerBlock(
                control,
                &global_property(kAudioLevelControlPropertyScalarValue),
                DispatchRetained::as_ptr(&queue).as_ptr().cast(),
                RcBlock::as_ptr(&listener).cast::<c_void>(),
            )
        })?;
        Ok(Self {
            driver,
            control,
            queue,
            listener,
        })
    }

    pub(crate) fn scalar(&self) -> io::Result<f32> {
        let mut value = 0.0_f32;
        // SAFETY: The scalar property writes a single f32.
        unsafe {
            read_property(
                self.control,
                kAudioLevelControlPropertyScalarValue,
                &mut value,
            )
        }
        .map_err(|status| status_error("read HAL volume", status))?;
        Ok(value)
    }

    pub(crate) fn commit(&self, expected: f32, level: u8) -> io::Result<bool> {
        match commit_volume(self.driver, expected, i32::from(level)) {
            Ok(()) => Ok(true),
            Err(VOLUME_CHANGED) => Ok(false),
            Err(status) => Err(status_error("set HAL hardware volume", status)),
        }
    }
}

impl Drop for HalVolume {
    fn drop(&mut self) {
        // SAFETY: This uses the same queue, address and block as registration.
        unsafe {
            AudioObjectRemovePropertyListenerBlock(
                self.control,
                &global_property(kAudioLevelControlPropertyScalarValue),
                DispatchRetained::as_ptr(&self.queue).as_ptr().cast(),
                RcBlock::as_ptr(&self.listener).cast::<c_void>(),
            );
        }
        self.queue.exec_sync(|| {});
        let _ = commit_volume(self.driver, 0.0, RELEASE_HARDWARE_VOLUME);
    }
}

fn notify_volume(socket: &UnixStream) {
    let token = 1_u8;
    // SAFETY: The listener owns the nonblocking socket. A full socket already has a wakeup.
    unsafe {
        while libc::send(socket.as_raw_fd(), (&raw const token).cast(), 1, 0) < 0
            && *libc::__error() == libc::EINTR
        {}
    }
}
