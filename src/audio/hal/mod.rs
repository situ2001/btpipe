mod capture;
mod input;
mod volume;

pub(super) use capture::HalCapture;
pub(crate) use input::OutputRoute;
pub(crate) use volume::HalVolume;

use super::core_audio::{check, global_property};
use crate::hal_protocol::{DEVICE_UID, DRIVER_BUNDLE_ID};
use coreaudio_sys::{
    AudioObjectGetPropertyData, AudioObjectID, AudioObjectSetPropertyData, CFRelease,
    CFStringCreateWithCString, OSStatus, kAudioHardwarePropertyTranslateBundleIDToPlugIn,
    kAudioHardwarePropertyTranslateUIDToDevice, kAudioHardwareUnspecifiedError,
    kAudioObjectSystemObject, kAudioObjectUnknown, kCFStringEncodingUTF8,
};
use std::{
    ffi::CStr,
    ptr::{self, NonNull},
};

const UNSPECIFIED: OSStatus = kAudioHardwareUnspecifiedError as OSStatus;

struct CfOwned<T>(NonNull<T>);

impl<T> CfOwned<T> {
    unsafe fn from_owned(raw: *const T) -> Option<Self> {
        NonNull::new(raw.cast_mut()).map(Self)
    }

    fn as_ptr(&self) -> *const T {
        self.0.as_ptr()
    }
}

impl<T> Drop for CfOwned<T> {
    fn drop(&mut self) {
        // SAFETY: from_owned took ownership of one Core Foundation reference.
        unsafe { CFRelease(self.as_ptr().cast()) };
    }
}

fn find_object(selector: u32, id: &CStr) -> Result<Option<AudioObjectID>, OSStatus> {
    // SAFETY: id is NUL-terminated and this create call returns an owned reference.
    let id = unsafe {
        CfOwned::from_owned(CFStringCreateWithCString(
            ptr::null(),
            id.as_ptr(),
            kCFStringEncodingUTF8,
        ))
    }
    .ok_or(UNSPECIFIED)?;
    let qualifier = id.as_ptr();
    let mut object = kAudioObjectUnknown;
    let mut size = size_of::<AudioObjectID>() as u32;
    // SAFETY: Both translation properties take a CFStringRef and write an AudioObjectID.
    let status = unsafe {
        AudioObjectGetPropertyData(
            kAudioObjectSystemObject,
            &global_property(selector),
            size_of_val(&qualifier) as u32,
            (&raw const qualifier).cast(),
            &mut size,
            (&raw mut object).cast(),
        )
    };
    check(status)?;
    Ok((object != kAudioObjectUnknown).then_some(object))
}

fn driver() -> Result<Option<AudioObjectID>, OSStatus> {
    find_object(
        kAudioHardwarePropertyTranslateBundleIDToPlugIn,
        DRIVER_BUNDLE_ID,
    )
}

fn device() -> Option<AudioObjectID> {
    find_object(kAudioHardwarePropertyTranslateUIDToDevice, DEVICE_UID)
        .ok()
        .flatten()
}

fn set_property<T>(
    object: AudioObjectID,
    selector: u32,
    value: &CfOwned<T>,
) -> Result<(), OSStatus> {
    let data = value.as_ptr();
    // SAFETY: The HAL custom properties used here take a reference to a live CF object.
    check(unsafe {
        AudioObjectSetPropertyData(
            object,
            &global_property(selector),
            0,
            ptr::null(),
            size_of_val(&data) as u32,
            (&raw const data).cast(),
        )
    })
}
