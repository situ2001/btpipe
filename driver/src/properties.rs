use super::{
    BAD_OBJECT, DEVICE, HARDWARE_VOLUME, ILLEGAL_OPERATION, IO_CLIENTS, LATENCY_TENTHS_MS, LEASES,
    MUTE, MUTED, PCM, PUBLISHED, STREAM, STREAM_ENABLED, UNSPECIFIED_ERROR, VOLUME,
    VOLUME_SCALAR_BITS, current_sample_rate, driver_ref, host_ticks, lock_driver_state, notify,
    reader_is_active, request_sample_rate_change, update_leases,
};
use crate::DEFAULT_LATENCY_TENTHS_MS;
use crate::hal_protocol::{
    CHANNELS, ChunkHeader, DEVICE_UID as OUTPUT_DEVICE_UID, DRIVER_BUNDLE_ID as PLUGIN_BUNDLE_ID,
    FRAME_BYTES, HARDWARE_VOLUME_PROPERTY, HardwareVolumeUpdate, OUTPUT_LATENCY_TENTHS_MS,
    PCM_CHUNK, READER_LEASE, RELEASE_HARDWARE_VOLUME, SUPPORTED_SAMPLE_RATES, VOLUME_CHANGED,
};
use crate::pcm::RING_FRAMES;
use coreaudio_sys::{
    AudioChannelDescription, AudioChannelLayout, AudioObjectID, AudioObjectPropertyAddress,
    AudioServerPlugInCustomPropertyInfo, AudioServerPlugInDriverRef, AudioStreamBasicDescription,
    AudioStreamRangedDescription, AudioValueRange, Boolean, CFDataCreate, CFDataCreateMutable,
    CFDataGetBytePtr, CFDataGetLength, CFDataGetMutableBytePtr, CFDataGetTypeID, CFDataRef,
    CFDataSetLength, CFEqual, CFGetTypeID, CFIndex, CFNumberCreate, CFNumberGetTypeID,
    CFNumberGetValue, CFNumberType, CFRelease, CFStringCreateWithCString, CFStringRef, CFTypeRef,
    OSStatus, kAudioBooleanControlClassID as BOOLEAN_CONTROL_CLASS,
    kAudioBooleanControlPropertyValue as BOOLEAN_VALUE, kAudioChannelLabel_Left,
    kAudioChannelLabel_Right, kAudioChannelLayoutTag_UseChannelDescriptions,
    kAudioControlPropertyElement as CONTROL_ELEMENT, kAudioControlPropertyScope as CONTROL_SCOPE,
    kAudioDeviceClassID as DEVICE_CLASS,
    kAudioDevicePropertyAvailableNominalSampleRates as AVAILABLE_RATES,
    kAudioDevicePropertyClockDomain as CLOCK_DOMAIN,
    kAudioDevicePropertyDeviceCanBeDefaultDevice as CAN_BE_DEFAULT,
    kAudioDevicePropertyDeviceCanBeDefaultSystemDevice as CAN_BE_SYSTEM_DEFAULT,
    kAudioDevicePropertyDeviceIsAlive as DEVICE_ALIVE,
    kAudioDevicePropertyDeviceIsRunning as DEVICE_RUNNING,
    kAudioDevicePropertyDeviceUID as DEVICE_UID, kAudioDevicePropertyIsHidden as DEVICE_HIDDEN,
    kAudioDevicePropertyLatency as DEVICE_LATENCY, kAudioDevicePropertyModelUID as MODEL_UID,
    kAudioDevicePropertyNominalSampleRate as NOMINAL_RATE,
    kAudioDevicePropertyPreferredChannelLayout as CHANNEL_LAYOUT,
    kAudioDevicePropertyPreferredChannelsForStereo as STEREO_CHANNELS,
    kAudioDevicePropertyRelatedDevices as RELATED_DEVICES,
    kAudioDevicePropertySafetyOffset as SAFETY_OFFSET, kAudioDevicePropertyStreams as STREAMS,
    kAudioDevicePropertyTransportType as TRANSPORT_TYPE,
    kAudioDevicePropertyZeroTimeStampPeriod as ZERO_TIMESTAMP_PERIOD,
    kAudioDeviceTransportTypeVirtual as VIRTUAL_TRANSPORT, kAudioDeviceUnsupportedFormatError,
    kAudioFormatFlagIsFloat, kAudioFormatFlagIsPacked, kAudioFormatFlagsNativeEndian,
    kAudioFormatLinearPCM, kAudioHardwareBadPropertySizeError, kAudioHardwareNotReadyError,
    kAudioHardwareUnknownPropertyError, kAudioLevelControlClassID as LEVEL_CONTROL_CLASS,
    kAudioLevelControlPropertyConvertDecibelsToScalar as DECIBELS_TO_SCALAR,
    kAudioLevelControlPropertyConvertScalarToDecibels as SCALAR_TO_DECIBELS,
    kAudioLevelControlPropertyDecibelRange as VOLUME_RANGE,
    kAudioLevelControlPropertyDecibelValue as VOLUME_DECIBELS,
    kAudioLevelControlPropertyScalarValue as VOLUME_SCALAR,
    kAudioMuteControlClassID as MUTE_CONTROL_CLASS, kAudioObjectClassID as OBJECT_CLASS,
    kAudioObjectPlugInObject as PLUGIN, kAudioObjectPropertyBaseClass as BASE_CLASS,
    kAudioObjectPropertyClass as CLASS, kAudioObjectPropertyControlList as CONTROL_LIST,
    kAudioObjectPropertyCustomPropertyInfoList as CUSTOM_PROPERTIES,
    kAudioObjectPropertyElementMain, kAudioObjectPropertyManufacturer as MANUFACTURER,
    kAudioObjectPropertyName as NAME, kAudioObjectPropertyOwnedObjects as OWNED_OBJECTS,
    kAudioObjectPropertyOwner as OWNER, kAudioObjectPropertyScopeGlobal as GLOBAL,
    kAudioObjectPropertyScopeInput as INPUT, kAudioObjectPropertyScopeOutput as OUTPUT,
    kAudioObjectUnknown as UNKNOWN_OBJECT, kAudioPlugInClassID as PLUGIN_CLASS,
    kAudioPlugInPropertyBundleID as BUNDLE_ID, kAudioPlugInPropertyDeviceList as DEVICE_LIST,
    kAudioPlugInPropertyResourceBundle as RESOURCE_BUNDLE,
    kAudioPlugInPropertyTranslateUIDToDevice as TRANSLATE_DEVICE_UID,
    kAudioServerPlugInCustomPropertyDataTypeCFPropertyList,
    kAudioServerPlugInCustomPropertyDataTypeNone, kAudioStreamClassID as STREAM_CLASS,
    kAudioStreamPropertyAvailablePhysicalFormats as AVAILABLE_PHYSICAL_FORMATS,
    kAudioStreamPropertyAvailableVirtualFormats as AVAILABLE_VIRTUAL_FORMATS,
    kAudioStreamPropertyDirection as STREAM_DIRECTION,
    kAudioStreamPropertyIsActive as STREAM_ACTIVE, kAudioStreamPropertyLatency as STREAM_LATENCY,
    kAudioStreamPropertyPhysicalFormat as PHYSICAL_FORMAT,
    kAudioStreamPropertyStartingChannel as START_CHANNEL,
    kAudioStreamPropertyTerminalType as TERMINAL_TYPE,
    kAudioStreamPropertyVirtualFormat as VIRTUAL_FORMAT,
    kAudioStreamTerminalTypeHeadphones as HEADPHONES,
    kAudioVolumeControlClassID as VOLUME_CONTROL_CLASS, kCFNumberIntType, kCFNumberSInt64Type,
    kCFStringEncodingUTF8, pid_t,
};
use std::{
    ffi::{CStr, c_void},
    ptr::{null, null_mut},
    slice,
    sync::atomic::Ordering::Relaxed,
};

const BAD_SIZE: OSStatus = kAudioHardwareBadPropertySizeError as OSStatus;
const UNKNOWN_PROPERTY: OSStatus = kAudioHardwareUnknownPropertyError as OSStatus;
const UNSUPPORTED_FORMAT: OSStatus = kAudioDeviceUnsupportedFormatError as OSStatus;

const DEVICE_NAME: &CStr = c"btpipe Output";
const MANUFACTURER_NAME: &CStr = c"btpipe";
const OUTPUT_MODEL_UID: &CStr = c"dev.btpipe.model";
const MAX_HARDWARE_VOLUME: i32 = 127;

const PLUGIN_CUSTOM_PROPERTIES: &[AudioServerPlugInCustomPropertyInfo] = &[
    AudioServerPlugInCustomPropertyInfo {
        mSelector: READER_LEASE,
        mPropertyDataType: kAudioServerPlugInCustomPropertyDataTypeCFPropertyList,
        mQualifierDataType: kAudioServerPlugInCustomPropertyDataTypeNone,
    },
    AudioServerPlugInCustomPropertyInfo {
        mSelector: HARDWARE_VOLUME_PROPERTY,
        mPropertyDataType: kAudioServerPlugInCustomPropertyDataTypeCFPropertyList,
        mQualifierDataType: kAudioServerPlugInCustomPropertyDataTypeNone,
    },
    AudioServerPlugInCustomPropertyInfo {
        mSelector: OUTPUT_LATENCY_TENTHS_MS,
        mPropertyDataType: kAudioServerPlugInCustomPropertyDataTypeCFPropertyList,
        mQualifierDataType: kAudioServerPlugInCustomPropertyDataTypeNone,
    },
];
const DEVICE_CUSTOM_PROPERTIES: &[AudioServerPlugInCustomPropertyInfo] =
    &[AudioServerPlugInCustomPropertyInfo {
        mSelector: PCM_CHUNK,
        mPropertyDataType: kAudioServerPlugInCustomPropertyDataTypeCFPropertyList,
        mQualifierDataType: kAudioServerPlugInCustomPropertyDataTypeCFPropertyList,
    }];

const fn format_for_rate(rate: f64) -> AudioStreamBasicDescription {
    AudioStreamBasicDescription {
        mSampleRate: rate,
        mFormatID: kAudioFormatLinearPCM,
        mFormatFlags: kAudioFormatFlagIsFloat
            | kAudioFormatFlagIsPacked
            | kAudioFormatFlagsNativeEndian,
        mBytesPerPacket: FRAME_BYTES as u32,
        mFramesPerPacket: 1,
        mBytesPerFrame: FRAME_BYTES as u32,
        mChannelsPerFrame: CHANNELS,
        mBitsPerChannel: 32,
        mReserved: 0,
    }
}

const fn rate_range(rate: f64) -> AudioValueRange {
    AudioValueRange {
        mMinimum: rate,
        mMaximum: rate,
    }
}

const RATE_RANGES: [AudioValueRange; 4] = [
    rate_range(SUPPORTED_SAMPLE_RATES[0]),
    rate_range(SUPPORTED_SAMPLE_RATES[1]),
    rate_range(SUPPORTED_SAMPLE_RATES[2]),
    rate_range(SUPPORTED_SAMPLE_RATES[3]),
];

const RANGED_FORMATS: [AudioStreamRangedDescription; 4] = [
    AudioStreamRangedDescription {
        mFormat: format_for_rate(SUPPORTED_SAMPLE_RATES[0]),
        mSampleRateRange: RATE_RANGES[0],
    },
    AudioStreamRangedDescription {
        mFormat: format_for_rate(SUPPORTED_SAMPLE_RATES[1]),
        mSampleRateRange: RATE_RANGES[1],
    },
    AudioStreamRangedDescription {
        mFormat: format_for_rate(SUPPORTED_SAMPLE_RATES[2]),
        mSampleRateRange: RATE_RANGES[2],
    },
    AudioStreamRangedDescription {
        mFormat: format_for_rate(SUPPORTED_SAMPLE_RATES[3]),
        mSampleRateRange: RATE_RANGES[3],
    },
];

const MIN_DB: f32 = -64.0;
// AudioChannelLayout declares one trailing channel description. A stereo
// layout carries a second description immediately after that SDK struct.
#[repr(C)]
#[derive(Clone, Copy)]
struct StereoLayout {
    layout: AudioChannelLayout,
    right_channel: AudioChannelDescription,
}

const LAYOUT: StereoLayout = StereoLayout {
    layout: AudioChannelLayout {
        mChannelLayoutTag: kAudioChannelLayoutTag_UseChannelDescriptions,
        mChannelBitmap: 0,
        mNumberChannelDescriptions: CHANNELS,
        mChannelDescriptions: [AudioChannelDescription {
            mChannelLabel: kAudioChannelLabel_Left,
            mChannelFlags: 0,
            mCoordinates: [0.0; 3],
        }],
    },
    right_channel: AudioChannelDescription {
        mChannelLabel: kAudioChannelLabel_Right,
        mChannelFlags: 0,
        mCoordinates: [0.0; 3],
    },
};

#[derive(Clone, Copy)]
enum Property {
    Integer(u32),
    String(&'static CStr),
    ObjectList(&'static [AudioObjectID]),
    PublishedDevices,
    DeviceFromUid,
    CustomInfo(&'static [AudioServerPlugInCustomPropertyInfo]),
    ReaderLease,
    HardwareVolume,
    OutputLatency,
    PcmChunk,
    Running,
    Rate,
    RateRange,
    StereoChannels,
    ChannelLayout,
    StreamActive,
    Format,
    RangedFormat,
    Scalar,
    Decibels,
    DecibelRange,
    ScalarToDecibels,
    DecibelsToScalar,
    Mute,
}

fn property(
    object: AudioObjectID,
    address: &AudioObjectPropertyAddress,
) -> Result<Property, OSStatus> {
    use Property::*;

    let scope = address.mScope;
    let output = scope == OUTPUT;
    let (base, class, owner) = match object {
        PLUGIN => (OBJECT_CLASS, PLUGIN_CLASS, UNKNOWN_OBJECT),
        DEVICE => (OBJECT_CLASS, DEVICE_CLASS, PLUGIN),
        STREAM => (OBJECT_CLASS, STREAM_CLASS, DEVICE),
        VOLUME => (LEVEL_CONTROL_CLASS, VOLUME_CONTROL_CLASS, DEVICE),
        MUTE => (BOOLEAN_CONTROL_CLASS, MUTE_CONTROL_CLASS, DEVICE),
        _ => return Err(BAD_OBJECT),
    };

    Ok(match (object, address.mSelector) {
        (_, BASE_CLASS) => Integer(base),
        (_, CLASS) => Integer(class),
        (_, OWNER) => Integer(owner),
        (PLUGIN | DEVICE, MANUFACTURER) => String(MANUFACTURER_NAME),
        (PLUGIN, BUNDLE_ID) => String(PLUGIN_BUNDLE_ID),
        (PLUGIN, RESOURCE_BUNDLE) => String(c""),
        (PLUGIN, DEVICE_LIST | OWNED_OBJECTS) => PublishedDevices,
        (PLUGIN, TRANSLATE_DEVICE_UID) => DeviceFromUid,
        (PLUGIN, CUSTOM_PROPERTIES) => CustomInfo(PLUGIN_CUSTOM_PROPERTIES),
        (PLUGIN, READER_LEASE) => ReaderLease,
        (PLUGIN, HARDWARE_VOLUME_PROPERTY) => HardwareVolume,
        (PLUGIN, OUTPUT_LATENCY_TENTHS_MS) => OutputLatency,

        (DEVICE, NAME) => String(DEVICE_NAME),
        (DEVICE, DEVICE_UID) => String(OUTPUT_DEVICE_UID),
        (DEVICE, MODEL_UID) => String(OUTPUT_MODEL_UID),
        (DEVICE, OWNED_OBJECTS) if scope == GLOBAL || output => ObjectList(&[STREAM, VOLUME, MUTE]),
        (DEVICE, STREAMS) if scope == GLOBAL || output => ObjectList(&[STREAM]),
        (DEVICE, OWNED_OBJECTS | STREAMS) | (STREAM | VOLUME | MUTE, OWNED_OBJECTS) => {
            ObjectList(&[])
        }
        (DEVICE, CONTROL_LIST) => ObjectList(&[VOLUME, MUTE]),
        (DEVICE, TRANSPORT_TYPE) => Integer(VIRTUAL_TRANSPORT),
        (DEVICE, RELATED_DEVICES) => ObjectList(&[DEVICE]),
        (DEVICE, CLOCK_DOMAIN | DEVICE_HIDDEN) | (STREAM, STREAM_DIRECTION | STREAM_LATENCY) => {
            Integer(0)
        }
        (DEVICE, DEVICE_ALIVE) | (STREAM, START_CHANNEL) => Integer(1),
        (DEVICE, DEVICE_RUNNING) => Running,
        (DEVICE, CAN_BE_DEFAULT | CAN_BE_SYSTEM_DEFAULT) if output || scope == INPUT => {
            Integer(u32::from(output))
        }
        (DEVICE, DEVICE_LATENCY | SAFETY_OFFSET) if output || scope == INPUT => {
            Integer(if output && address.mSelector == DEVICE_LATENCY {
                let tenths = f64::from(LATENCY_TENTHS_MS.load(Relaxed));
                (current_sample_rate() * tenths / 10_000.0).round() as u32
            } else {
                0
            })
        }
        (DEVICE, NOMINAL_RATE) => Rate,
        (DEVICE, AVAILABLE_RATES) => RateRange,
        (DEVICE, STEREO_CHANNELS) if output || scope == INPUT => StereoChannels,
        (DEVICE, CHANNEL_LAYOUT) if output || scope == INPUT => ChannelLayout,
        (DEVICE, ZERO_TIMESTAMP_PERIOD) => Integer(RING_FRAMES as u32),
        (DEVICE, CUSTOM_PROPERTIES) => CustomInfo(DEVICE_CUSTOM_PROPERTIES),
        (DEVICE, PCM_CHUNK) => PcmChunk,

        (STREAM, STREAM_ACTIVE) => StreamActive,
        (STREAM, TERMINAL_TYPE) => Integer(HEADPHONES),
        (STREAM, VIRTUAL_FORMAT | PHYSICAL_FORMAT) => Format,
        (STREAM, AVAILABLE_VIRTUAL_FORMATS | AVAILABLE_PHYSICAL_FORMATS) => RangedFormat,

        (VOLUME | MUTE, CONTROL_SCOPE) => Integer(OUTPUT),
        (VOLUME | MUTE, CONTROL_ELEMENT) => Integer(kAudioObjectPropertyElementMain),
        (VOLUME, VOLUME_SCALAR) => Scalar,
        (VOLUME, VOLUME_DECIBELS) => Decibels,
        (VOLUME, VOLUME_RANGE) => DecibelRange,
        (VOLUME, SCALAR_TO_DECIBELS) => ScalarToDecibels,
        (VOLUME, DECIBELS_TO_SCALAR) => DecibelsToScalar,
        (MUTE, BOOLEAN_VALUE) => Mute,
        _ => return Err(UNKNOWN_PROPERTY),
    })
}

impl Property {
    fn is_settable(self) -> bool {
        matches!(
            self,
            Self::ReaderLease
                | Self::HardwareVolume
                | Self::OutputLatency
                | Self::Rate
                | Self::StreamActive
                | Self::Format
                | Self::Scalar
                | Self::Decibels
                | Self::Mute
        )
    }

    fn get(self, pid: pid_t, qualifier: Input, out: Output) -> Result<u32, OSStatus> {
        match self {
            Self::Integer(value) => out.write(value),
            Self::String(value) => out.write_cf(|| cf_string(value).cast()),
            Self::ObjectList(items) => Ok(out.list(items)),
            Self::PublishedDevices => Ok(out.list(if PUBLISHED.load(Relaxed) {
                &[DEVICE]
            } else {
                &[]
            })),
            Self::DeviceFromUid => out.write_with(|| {
                let uid = qualifier.read::<CFStringRef>()?;
                if !uid.is_null() && PUBLISHED.load(Relaxed) {
                    let expected = cf_string(OUTPUT_DEVICE_UID);
                    if expected.is_null() {
                        return Err(UNSPECIFIED_ERROR);
                    }
                    // SAFETY: The HAL supplies a live UID and cf_string created
                    // a non-null reference that this caller owns.
                    let matched = unsafe {
                        let matches = CFEqual(uid.cast(), expected.cast()) != 0;
                        CFRelease(expected.cast());
                        matches
                    };
                    if matched {
                        return Ok(DEVICE);
                    }
                }
                Ok(UNKNOWN_OBJECT)
            }),
            Self::CustomInfo(items) => Ok(out.list(items)),
            Self::ReaderLease => out.write_cf(|| {
                let alive = i32::from(PUBLISHED.load(Relaxed));
                // SAFETY: kind describes the initialized i32 that CFNumberCreate copies.
                unsafe {
                    CFNumberCreate(
                        null(),
                        kCFNumberIntType as CFNumberType,
                        (&raw const alive).cast(),
                    )
                    .cast()
                }
            }),
            Self::HardwareVolume => out.write_cf(hardware_volume_snapshot),
            Self::OutputLatency => out.write_cf(|| {
                let tenths = LATENCY_TENTHS_MS.load(Relaxed) as i32;
                // SAFETY: kind describes the initialized i32 that CFNumberCreate copies.
                unsafe {
                    CFNumberCreate(
                        null(),
                        kCFNumberIntType as CFNumberType,
                        (&raw const tenths).cast(),
                    )
                    .cast()
                }
            }),
            Self::PcmChunk => out.write_with(|| pcm_chunk(pid, qualifier)),
            Self::Running => out.write(u32::from(*lock_driver_state(&IO_CLIENTS) != 0)),
            Self::Rate => out.write(current_sample_rate()),
            Self::RateRange => Ok(out.list(&RATE_RANGES)),
            Self::StereoChannels => out.write([1_u32, 2]),
            Self::ChannelLayout => out.write(LAYOUT),
            Self::StreamActive => out.write(u32::from(STREAM_ENABLED.load(Relaxed))),
            Self::Format => out.write(format_for_rate(current_sample_rate())),
            Self::RangedFormat => Ok(out.list(&RANGED_FORMATS)),
            Self::Scalar => out.write(current_scalar()),
            Self::Decibels => out.write(scalar_to_db(current_scalar())),
            Self::DecibelRange => out.write(AudioValueRange {
                mMinimum: f64::from(MIN_DB),
                mMaximum: 0.0,
            }),
            Self::ScalarToDecibels => out.convert(scalar_to_db),
            Self::DecibelsToScalar => out.convert(db_to_scalar),
            Self::Mute => out.write(u32::from(MUTED.load(Relaxed))),
        }
    }

    fn set(self, pid: pid_t, input: Input) -> Result<(), OSStatus> {
        match self {
            Self::ReaderLease => {
                let active = input.cf_number::<i32>(kCFNumberIntType as CFNumberType)? != 0;
                update_leases(Some((pid, active)));
            }
            Self::HardwareVolume => set_hardware_volume(pid, input.read_hardware_volume()?)?,
            Self::OutputLatency => {
                if !reader_is_active(pid) {
                    return Err(ILLEGAL_OPERATION);
                }
                let requested = input.cf_number::<i32>(kCFNumberIntType as CFNumberType)?;
                let next = if requested <= 0 {
                    DEFAULT_LATENCY_TENTHS_MS as u32
                } else {
                    (requested as u32).clamp(10, 20_000)
                };
                if LATENCY_TENTHS_MS.swap(next, Relaxed) != next {
                    notify_latency();
                }
            }
            Self::Rate => {
                let requested = input.read::<f64>()?;
                if !SUPPORTED_SAMPLE_RATES.contains(&requested) {
                    return Err(UNSUPPORTED_FORMAT);
                }
                if requested != current_sample_rate() {
                    request_sample_rate_change(requested)?;
                }
            }
            Self::StreamActive => {
                let active = input.read::<u32>()? != 0;
                if STREAM_ENABLED.swap(active, Relaxed) != active {
                    notify(STREAM, GLOBAL, &[STREAM_ACTIVE]);
                }
            }
            Self::Format => {
                let requested = input.read::<AudioStreamBasicDescription>()?;
                if !SUPPORTED_SAMPLE_RATES.contains(&requested.mSampleRate) {
                    return Err(UNSUPPORTED_FORMAT);
                }
                let expected = format_for_rate(requested.mSampleRate);
                if requested.mFormatID != expected.mFormatID
                    || requested.mFormatFlags != expected.mFormatFlags
                    || requested.mBytesPerPacket != expected.mBytesPerPacket
                    || requested.mFramesPerPacket != expected.mFramesPerPacket
                    || requested.mBytesPerFrame != expected.mBytesPerFrame
                    || requested.mChannelsPerFrame != expected.mChannelsPerFrame
                    || requested.mBitsPerChannel != expected.mBitsPerChannel
                {
                    return Err(UNSUPPORTED_FORMAT);
                }
                if requested.mSampleRate != current_sample_rate() {
                    request_sample_rate_change(requested.mSampleRate)?;
                }
            }
            Self::Scalar => set_scalar(input.read::<f32>()?)?,
            Self::Decibels => set_scalar(db_to_scalar(input.read::<f32>()?))?,
            Self::Mute => {
                let muted = input.read::<u32>()? != 0;
                if MUTED.swap(muted, Relaxed) != muted {
                    notify(MUTE, GLOBAL, &[BOOLEAN_VALUE]);
                }
            }
            _ => return Err(ILLEGAL_OPERATION),
        }
        Ok(())
    }
}

fn cf_string(value: &CStr) -> CFStringRef {
    // SAFETY: value provides a live, NUL-terminated byte string.
    unsafe { CFStringCreateWithCString(null(), value.as_ptr(), kCFStringEncodingUTF8) }
}

fn current_scalar() -> f32 {
    f32::from_bits(VOLUME_SCALAR_BITS.load(Relaxed))
}

fn scalar_to_db(scalar: f32) -> f32 {
    (40.0 * scalar.clamp(0.0, 1.0).log10()).max(MIN_DB)
}

fn db_to_scalar(db: f32) -> f32 {
    if db <= MIN_DB {
        0.0
    } else {
        10_f32.powf(db.min(0.0) / 40.0)
    }
}

fn set_scalar(value: f32) -> Result<(), OSStatus> {
    if !value.is_finite() {
        return Err(ILLEGAL_OPERATION);
    }
    let bits = value.clamp(0.0, 1.0).to_bits();
    if VOLUME_SCALAR_BITS.swap(bits, Relaxed) != bits {
        notify_volume();
    }
    Ok(())
}

pub(super) fn notify_latency() {
    notify(DEVICE, OUTPUT, &[DEVICE_LATENCY]);
}

fn notify_volume() {
    notify(VOLUME, GLOBAL, &[VOLUME_SCALAR, VOLUME_DECIBELS]);
}

fn hardware_volume_snapshot() -> CFTypeRef {
    let leases = lock_driver_state(&LEASES);
    let volume = HardwareVolumeUpdate {
        expected_scalar: current_scalar(),
        confirmed_level: leases
            .hardware_volume
            .map_or(RELEASE_HARDWARE_VOLUME, |(_, level)| i32::from(level)),
    };
    // SAFETY: CFDataCreate copies the initialized C-layout volume value.
    unsafe {
        CFDataCreate(
            null(),
            (&raw const volume).cast(),
            size_of::<HardwareVolumeUpdate>() as CFIndex,
        )
        .cast()
    }
}

fn set_hardware_volume(pid: pid_t, update: HardwareVolumeUpdate) -> Result<(), OSStatus> {
    let mut leases = lock_driver_state(&LEASES);
    if update.confirmed_level == RELEASE_HARDWARE_VOLUME {
        leases.release_hardware_volume(pid);
        return Ok(());
    }

    let now = host_ticks();
    leases.expire(now);
    if !(0..=MAX_HARDWARE_VOLUME).contains(&update.confirmed_level)
        || !leases.is_active(pid, now)
        || leases
            .hardware_volume
            .is_some_and(|(owner, _)| owner != pid)
    {
        return Err(ILLEGAL_OPERATION);
    }

    let expected = update.expected_scalar.to_bits();
    let confirmed = (update.confirmed_level as f32 / MAX_HARDWARE_VOLUME as f32).to_bits();
    VOLUME_SCALAR_BITS
        .compare_exchange(expected, confirmed, Relaxed, Relaxed)
        .map_err(|_| VOLUME_CHANGED)?;
    leases.hardware_volume = Some((pid, update.confirmed_level as u8));
    HARDWARE_VOLUME.store(true, Relaxed);
    drop(leases);
    if expected != confirmed {
        notify_volume();
    }
    Ok(())
}

fn pcm_chunk(pid: pid_t, qualifier: Input) -> Result<CFDataRef, OSStatus> {
    if !reader_is_active(pid) {
        return Err(ILLEGAL_OPERATION);
    }

    let cursor = qualifier
        .cf_number::<i64>(kCFNumberSInt64Type as CFNumberType)
        .unwrap_or(-1);
    const ATTEMPTS: usize = 3;
    let header_size = size_of::<ChunkHeader>();
    let mut data: coreaudio_sys::CFMutableDataRef = null_mut();
    for _ in 0..ATTEMPTS {
        let Some(snapshot) = PCM.snapshot(cursor) else {
            continue;
        };
        let header = snapshot.header();
        let len = header_size + header.frames as usize * FRAME_BYTES;
        // SAFETY: We exclusively own this growable CFData until a successful copy.
        // Resizing can move its storage, so obtain the pointer on each attempt.
        unsafe {
            if data.is_null() {
                data = CFDataCreateMutable(null(), 0);
                if data.is_null() {
                    return Err(UNSPECIFIED_ERROR);
                }
            }
            CFDataSetLength(data, len as CFIndex);
            let bytes = CFDataGetMutableBytePtr(data);
            let samples = slice::from_raw_parts_mut(bytes.add(header_size), len - header_size);
            if PCM.copy(&snapshot, samples) {
                bytes.cast::<ChunkHeader>().write_unaligned(header);
                return Ok(data);
            }
        }
    }
    if !data.is_null() {
        // SAFETY: No successful copy transferred the owned reference to the caller.
        unsafe { CFRelease(data.cast()) };
    }
    Err(kAudioHardwareNotReadyError as OSStatus)
}

// The HAL owns the buffers for the duration of each callback. Their sizes and
// alignment are determined by the property and the caller's capacity.
#[derive(Clone, Copy)]
struct Input {
    size: u32,
    data: *const c_void,
}

impl Input {
    fn read<T: Copy>(self) -> Result<T, OSStatus> {
        if self.data.is_null() || (self.size as usize) < size_of::<T>() {
            return Err(BAD_SIZE);
        }
        // SAFETY: The callback supplies initialized bytes for the property type,
        // and the size check covers T. read_unaligned handles any alignment.
        Ok(unsafe { self.data.cast::<T>().read_unaligned() })
    }

    fn read_hardware_volume(self) -> Result<HardwareVolumeUpdate, OSStatus> {
        let value = self.read::<CFTypeRef>()?;
        // SAFETY: A non-null value supplied by the HAL is a live CF object.
        // The type and size checks precede the unaligned payload read.
        unsafe {
            if value.is_null() || CFGetTypeID(value) != CFDataGetTypeID() {
                return Err(ILLEGAL_OPERATION);
            }
            let data = value.cast();
            if CFDataGetLength(data) as usize != size_of::<HardwareVolumeUpdate>() {
                return Err(BAD_SIZE);
            }
            Ok(CFDataGetBytePtr(data)
                .cast::<HardwareVolumeUpdate>()
                .read_unaligned())
        }
    }

    fn cf_number<T: Default + Copy>(self, kind: CFNumberType) -> Result<T, OSStatus> {
        let value = self.read::<CFTypeRef>()?;
        let mut number = T::default();
        // SAFETY: A non-null value supplied by the HAL is a live CF object.
        // Each caller chooses a CFNumberType corresponding to the storage T.
        unsafe {
            if value.is_null()
                || CFGetTypeID(value) != CFNumberGetTypeID()
                || CFNumberGetValue(value.cast(), kind, (&raw mut number).cast()) == 0
            {
                return Err(ILLEGAL_OPERATION);
            }
        }
        Ok(number)
    }
}

struct Output {
    size: u32,
    data: *mut c_void,
}

impl Output {
    fn write<T: Copy>(self, value: T) -> Result<u32, OSStatus> {
        self.write_with(|| Ok(value))
    }

    fn write_with<T: Copy>(
        self,
        value: impl FnOnce() -> Result<T, OSStatus>,
    ) -> Result<u32, OSStatus> {
        let needed = size_of::<T>() as u32;
        if !self.data.is_null() {
            if self.size < needed {
                return Err(BAD_SIZE);
            }
            let value = value()?;
            // SAFETY: The HAL supplies writable storage whose size covers T.
            unsafe {
                self.data.cast::<T>().write_unaligned(value);
            }
        }
        Ok(needed)
    }

    fn write_cf(self, create: impl FnOnce() -> CFTypeRef) -> Result<u32, OSStatus> {
        self.write_with(|| {
            let value = create();
            if value.is_null() {
                Err(UNSPECIFIED_ERROR)
            } else {
                Ok(value)
            }
        })
    }

    fn list<T: Copy>(self, items: &[T]) -> u32 {
        let mut bytes = size_of_val(items);
        if !self.data.is_null() {
            bytes = bytes.min(self.size as usize / size_of::<T>() * size_of::<T>());
            // SAFETY: The caller's buffer is disjoint from items. The copy fits both slices.
            unsafe {
                std::ptr::copy_nonoverlapping(items.as_ptr().cast::<u8>(), self.data.cast(), bytes);
            }
        }
        bytes as u32
    }

    fn convert(self, convert: impl FnOnce(f32) -> f32) -> Result<u32, OSStatus> {
        let input = Input {
            size: self.size,
            data: self.data.cast_const(),
        };
        self.write_with(|| Ok(convert(input.read()?)))
    }
}

fn find(
    driver: AudioServerPlugInDriverRef,
    object: AudioObjectID,
    address: *const AudioObjectPropertyAddress,
) -> Result<Property, OSStatus> {
    if driver != driver_ref() {
        return Err(BAD_OBJECT);
    }
    // SAFETY: The property callbacks supply a live address when it is non-null.
    let address = unsafe { address.as_ref() }.ok_or(ILLEGAL_OPERATION)?;
    property(object, address)
}

pub unsafe extern "C" fn has_property(
    driver: AudioServerPlugInDriverRef,
    object: AudioObjectID,
    _: pid_t,
    address: *const AudioObjectPropertyAddress,
) -> Boolean {
    Boolean::from(find(driver, object, address).is_ok())
}

pub unsafe extern "C" fn is_settable(
    driver: AudioServerPlugInDriverRef,
    object: AudioObjectID,
    _: pid_t,
    address: *const AudioObjectPropertyAddress,
    out: *mut Boolean,
) -> OSStatus {
    match find(driver, object, address) {
        Ok(property) if !out.is_null() => {
            // SAFETY: A non-null out points to the caller's writable Boolean.
            unsafe {
                out.write(Boolean::from(property.is_settable()));
            }
            0
        }
        Ok(_) => ILLEGAL_OPERATION,
        Err(status) => status,
    }
}

pub unsafe extern "C" fn get_size(
    driver: AudioServerPlugInDriverRef,
    object: AudioObjectID,
    pid: pid_t,
    address: *const AudioObjectPropertyAddress,
    qualifier_size: u32,
    qualifier: *const c_void,
    out_size: *mut u32,
) -> OSStatus {
    let result = find(driver, object, address).and_then(|property| {
        property.get(
            pid,
            Input {
                size: qualifier_size,
                data: qualifier,
            },
            Output {
                size: 0,
                data: null_mut(),
            },
        )
    });
    write_size(result, out_size)
}

pub unsafe extern "C" fn get_data(
    driver: AudioServerPlugInDriverRef,
    object: AudioObjectID,
    pid: pid_t,
    address: *const AudioObjectPropertyAddress,
    qualifier_size: u32,
    qualifier: *const c_void,
    size: u32,
    out_size: *mut u32,
    data: *mut c_void,
) -> OSStatus {
    if data.is_null() || out_size.is_null() {
        return ILLEGAL_OPERATION;
    }
    let result = find(driver, object, address).and_then(|property| {
        property.get(
            pid,
            Input {
                size: qualifier_size,
                data: qualifier,
            },
            Output { size, data },
        )
    });
    write_size(result, out_size)
}

fn write_size(result: Result<u32, OSStatus>, out_size: *mut u32) -> OSStatus {
    match result {
        Ok(size) if !out_size.is_null() => {
            // SAFETY: A non-null out_size points to the caller's writable u32.
            unsafe {
                out_size.write(size);
            }
            0
        }
        Ok(_) => ILLEGAL_OPERATION,
        Err(status) => status,
    }
}

pub unsafe extern "C" fn set_data(
    driver: AudioServerPlugInDriverRef,
    object: AudioObjectID,
    pid: pid_t,
    address: *const AudioObjectPropertyAddress,
    _: u32,
    _: *const c_void,
    size: u32,
    data: *const c_void,
) -> OSStatus {
    find(driver, object, address)
        .and_then(|property| property.set(pid, Input { size, data }))
        .err()
        .unwrap_or(0)
}
