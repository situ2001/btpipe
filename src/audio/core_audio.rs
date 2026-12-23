use coreaudio_sys::{
    AudioBuffer, AudioBufferList, AudioObjectGetPropertyData, AudioObjectGetPropertyDataSize,
    AudioObjectID, AudioObjectPropertyAddress, AudioObjectPropertySelector, CFRelease,
    CFStringGetCString, CFStringGetLength, CFStringGetMaximumSizeForEncoding, CFStringRef,
    OSStatus, kAudioDevicePropertyDeviceIsRunning, kAudioDevicePropertyDeviceUID,
    kAudioDevicePropertyNominalSampleRate, kAudioDevicePropertyStreamConfiguration,
    kAudioDevicePropertyTransportType, kAudioDeviceTransportTypeBluetooth,
    kAudioHardwarePropertyDevices, kAudioObjectPropertyElementMain,
    kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyScopeOutput, kAudioObjectSystemObject,
    kCFStringEncodingUTF8,
};
use std::{ffi::CStr, io, mem::offset_of, ptr};

const MIN_A2DP_SAMPLE_RATE_HZ: f64 = 32_000.0;

pub(super) const fn global_property(
    selector: AudioObjectPropertySelector,
) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    }
}

pub(crate) fn check(status: OSStatus) -> Result<(), OSStatus> {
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

fn all_devices() -> io::Result<Vec<AudioObjectID>> {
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
    Ok(devices)
}

fn device_uid(device: AudioObjectID) -> Option<String> {
    let mut uid: CFStringRef = ptr::null();
    // SAFETY: The device UID property's output type is CFStringRef.
    let result = unsafe { read_property(device, kAudioDevicePropertyDeviceUID, &mut uid) };
    if result.is_err() || uid.is_null() {
        return None;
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
        (converted != 0).then(|| {
            CStr::from_ptr(bytes.as_ptr().cast())
                .to_string_lossy()
                .into_owned()
        })
    }
}

fn normalize_uid(value: &str) -> String {
    value.replace(':', "-").to_ascii_lowercase()
}

fn output_channels(device: AudioObjectID) -> u32 {
    let address = AudioObjectPropertyAddress {
        mSelector: kAudioDevicePropertyStreamConfiguration,
        mScope: kAudioObjectPropertyScopeOutput,
        mElement: kAudioObjectPropertyElementMain,
    };
    let mut size = 0_u32;
    // SAFETY: The property address uses SDK constants and writes the required byte size.
    let status =
        unsafe { AudioObjectGetPropertyDataSize(device, &address, 0, ptr::null(), &mut size) };
    if status != 0 || (size as usize) < size_of::<u32>() {
        return 0;
    }
    let words = (size as usize).div_ceil(size_of::<usize>());
    let mut storage = vec![0_usize; words];
    let mut byte_size = (words * size_of::<usize>()) as u32;
    // SAFETY: storage is usize-aligned (sufficient for AudioBufferList) and writable for byte_size.
    let status = unsafe {
        AudioObjectGetPropertyData(
            device,
            &address,
            0,
            ptr::null(),
            &mut byte_size,
            storage.as_mut_ptr().cast(),
        )
    };
    if status != 0 || (byte_size as usize) < size_of::<u32>() {
        return 0;
    }
    let list = storage.as_ptr().cast::<AudioBufferList>();
    // SAFETY: Core Audio wrote a valid AudioBufferList within byte_size bytes.
    unsafe {
        let count = (*list).mNumberBuffers as usize;
        let max_buffers = (byte_size as usize)
            .saturating_sub(offset_of!(AudioBufferList, mBuffers))
            / size_of::<AudioBuffer>();
        let buffers = (&raw const (*list).mBuffers).cast::<AudioBuffer>();
        (0..count.min(max_buffers))
            .map(|index| (*buffers.add(index)).mNumberChannels)
            .sum()
    }
}

fn is_bluetooth_music_output(
    uid: &str,
    prefix: &str,
    transport_type: u32,
    channels: u32,
    sample_rate: f64,
) -> bool {
    let normalized_prefix = normalize_uid(prefix);
    if normalized_prefix.is_empty() {
        return false;
    }
    let normalized_uid = normalize_uid(uid);
    if !normalized_uid.starts_with(&normalized_prefix) || normalized_uid.contains("-tsco") {
        return false;
    }
    transport_type == kAudioDeviceTransportTypeBluetooth
        && channels >= 2
        && sample_rate.is_finite()
        && sample_rate >= MIN_A2DP_SAMPLE_RATE_HZ
}

pub(crate) fn has_device_uid_prefix(prefix: &str) -> io::Result<bool> {
    let normalized_prefix = normalize_uid(prefix);
    if normalized_prefix.is_empty() {
        return Ok(false);
    }
    Ok(all_devices()?.into_iter().any(|device| {
        device_uid(device).is_some_and(|uid| normalize_uid(&uid).starts_with(&normalized_prefix))
    }))
}

pub(crate) fn device_is_running(device: AudioObjectID) -> bool {
    let mut running = 0_u32;
    // SAFETY: kAudioDevicePropertyDeviceIsRunning writes a u32 boolean flag.
    unsafe { read_property(device, kAudioDevicePropertyDeviceIsRunning, &mut running) }.is_ok()
        && running != 0
}

pub(crate) fn bluetooth_music_output(prefix: &str) -> io::Result<Option<AudioObjectID>> {
    if prefix.is_empty() {
        return Ok(None);
    }
    for device in all_devices()? {
        let Some(uid) = device_uid(device) else {
            continue;
        };
        let mut transport_type = 0_u32;
        // SAFETY: kAudioDevicePropertyTransportType writes a u32 transport identifier.
        if unsafe {
            read_property(
                device,
                kAudioDevicePropertyTransportType,
                &mut transport_type,
            )
        }
        .is_err()
        {
            continue;
        }
        let mut sample_rate = 0.0_f64;
        // SAFETY: kAudioDevicePropertyNominalSampleRate writes an f64 sample rate.
        if unsafe {
            read_property(
                device,
                kAudioDevicePropertyNominalSampleRate,
                &mut sample_rate,
            )
        }
        .is_err()
        {
            continue;
        }
        let channels = output_channels(device);
        if is_bluetooth_music_output(&uid, prefix, transport_type, channels, sample_rate) {
            return Ok(Some(device));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use coreaudio_sys::kAudioDeviceTransportTypeBuiltIn;

    #[test]
    fn matches_only_bluetooth_stereo_a2dp_outputs() {
        assert!(is_bluetooth_music_output(
            "AA-BB-CC-DD-EE-01:output",
            "aa-bb-cc-dd-ee-01",
            kAudioDeviceTransportTypeBluetooth,
            2,
            48_000.0,
        ));
        assert!(is_bluetooth_music_output(
            "AA:BB:CC:DD:EE:01:output",
            "aa-bb-cc-dd-ee-01",
            kAudioDeviceTransportTypeBluetooth,
            2,
            44_100.0,
        ));
        assert!(!is_bluetooth_music_output(
            "AA-BB-CC-DD-EE-01-tsco",
            "aa-bb-cc-dd-ee-01",
            kAudioDeviceTransportTypeBluetooth,
            2,
            48_000.0,
        ));
        assert!(!is_bluetooth_music_output(
            "AA-BB-CC-DD-EE-01:tsco",
            "aa-bb-cc-dd-ee-01",
            kAudioDeviceTransportTypeBluetooth,
            2,
            48_000.0,
        ));
        assert!(!is_bluetooth_music_output(
            "AA-BB-CC-DD-EE-01:output",
            "aa-bb-cc-dd-ee-01",
            kAudioDeviceTransportTypeBluetooth,
            1,
            48_000.0,
        ));
        assert!(!is_bluetooth_music_output(
            "AA-BB-CC-DD-EE-01:output",
            "aa-bb-cc-dd-ee-01",
            kAudioDeviceTransportTypeBluetooth,
            2,
            16_000.0,
        ));
        assert!(!is_bluetooth_music_output(
            "AA-BB-CC-DD-EE-01:output",
            "aa-bb-cc-dd-ee-01",
            kAudioDeviceTransportTypeBuiltIn,
            2,
            48_000.0,
        ));
        assert!(!is_bluetooth_music_output(
            "AA-BB-CC-DD-EE-01:output",
            "",
            kAudioDeviceTransportTypeBluetooth,
            2,
            48_000.0,
        ));
    }
}
