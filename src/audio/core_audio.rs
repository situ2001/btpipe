use coreaudio_sys::{
    AudioObjectGetPropertyData, AudioObjectID, AudioObjectPropertyAddress,
    AudioObjectPropertySelector, OSStatus, kAudioObjectPropertyElementMain,
    kAudioObjectPropertyScopeGlobal,
};
use std::{io, ptr};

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
