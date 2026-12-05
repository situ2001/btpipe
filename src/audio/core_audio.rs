use coreaudio_sys::{
    AudioObjectGetPropertyData, AudioObjectGetPropertyDataSize, AudioObjectID,
    AudioObjectPropertyAddress, AudioObjectPropertySelector, CFRelease, CFStringGetCString,
    CFStringGetLength, CFStringGetMaximumSizeForEncoding, CFStringRef, OSStatus,
    kAudioDevicePropertyDeviceUID, kAudioHardwarePropertyDevices, kAudioObjectPropertyElementMain,
    kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject, kCFStringEncodingUTF8,
};
use std::{ffi::CStr, io, ptr};

pub(super) const fn global_property(
    selector: AudioObjectPropertySelector,
) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    }
}

pub(super) fn check(status: OSStatus) -> Result<(), OSStatus> {
    if status == 0 { Ok(()) } else { Err(status) }
}

pub(super) fn status_error(operation: &str, status: OSStatus) -> io::Error {
    io::Error::other(format!("{operation}: OSStatus {:#010x}", status as u32))
}

pub(super) unsafe fn read_property<T>(
    object: AudioObjectID,
    selector: AudioObjectPropertySelector,
    value: &mut T,
) -> Result<(), OSStatus> {
    let mut size = size_of::<T>() as u32;
    // SAFETY: The caller supplies the output type for this property. No qualifier is used.
    check(unsafe {
        AudioObjectGetPropertyData(
            object,
            &global_property(selector),
            0,
            ptr::null(),
            &mut size,
            ptr::from_mut(value).cast(),
        )
    })
}

pub(crate) fn has_device_uid_prefix(prefix: &str) -> io::Result<bool> {
    let list_property = global_property(kAudioHardwarePropertyDevices);
    let mut size = 0;
    // SAFETY: The system object and property selector are SDK constants; size is writable.
    let status = unsafe {
        AudioObjectGetPropertyDataSize(
            kAudioObjectSystemObject,
            &list_property,
            0,
            ptr::null(),
            &mut size,
        )
    };
    check(status).map_err(|status| status_error("read Core Audio device list size", status))?;
    let id_size = size_of::<AudioObjectID>() as u32;
    let mut devices = vec![0; (size / id_size) as usize];
    size = devices.len() as u32 * id_size;
    // SAFETY: The array is writable for exactly size bytes, with no property qualifier.
    let status = unsafe {
        AudioObjectGetPropertyData(
            kAudioObjectSystemObject,
            &list_property,
            0,
            ptr::null(),
            &mut size,
            devices.as_mut_ptr().cast(),
        )
    };
    check(status).map_err(|status| status_error("read Core Audio device list", status))?;
    devices.truncate((size / id_size) as usize);
    Ok(devices.into_iter().any(|device| {
        let mut uid: CFStringRef = ptr::null();
        // SAFETY: The device UID property's output type is CFStringRef.
        let result = unsafe { read_property(device, kAudioDevicePropertyDeviceUID, &mut uid) };
        if result.is_err() || uid.is_null() {
            return false;
        }
        // SAFETY: On success Core Audio gives us a retained CFStringRef.
        unsafe {
            let capacity =
                CFStringGetMaximumSizeForEncoding(CFStringGetLength(uid), kCFStringEncodingUTF8);
            let mut bytes = vec![0; capacity as usize + 1];
            let converted = CFStringGetCString(
                uid,
                bytes.as_mut_ptr(),
                bytes.len() as _,
                kCFStringEncodingUTF8,
            );
            CFRelease(uid.cast());
            converted != 0
                && CStr::from_ptr(bytes.as_ptr().cast())
                    .to_string_lossy()
                    .get(..prefix.len())
                    .is_some_and(|candidate| candidate.eq_ignore_ascii_case(prefix))
        }
    }))
}
