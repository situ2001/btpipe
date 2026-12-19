mod hal_protocol;
mod pcm;
mod properties;

use coreaudio_sys::{
    _dispatch_source_type_timer, AudioObjectID, AudioObjectPropertyAddress,
    AudioServerPlugInClientInfo, AudioServerPlugInDriverInterface, AudioServerPlugInDriverRef,
    AudioServerPlugInHostInterface, AudioServerPlugInHostRef, AudioServerPlugInIOCycleInfo,
    Boolean, CFAllocatorRef, CFDictionaryRef, CFUUIDBytes, CFUUIDGetUUIDBytes, CFUUIDRef, OSStatus,
    dispatch_get_global_queue, dispatch_object_t, dispatch_resume, dispatch_source_create,
    dispatch_source_set_event_handler_f, dispatch_source_set_timer, dispatch_time,
    kAudioHardwareBadObjectError, kAudioHardwareIllegalOperationError,
    kAudioHardwareUnspecifiedError, kAudioHardwareUnsupportedOperationError,
    kAudioObjectPlugInObject, kAudioObjectPropertyElementMain, kAudioObjectPropertyOwnedObjects,
    kAudioObjectPropertyScopeGlobal, kAudioPlugInPropertyDeviceList,
    kAudioServerPlugInIOOperationWriteMix, pid_t,
};
use hal_protocol::{SAMPLE_RATE, SUPPORTED_SAMPLE_RATES};
use mach2::mach_time::{mach_absolute_time, mach_timebase_info};
use pcm::{PcmRing, RING_FRAMES};
use std::{
    collections::BTreeMap,
    ffi::c_void,
    ptr::null_mut,
    slice,
    sync::{
        Mutex, MutexGuard, OnceLock,
        atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering::Relaxed},
    },
};

const DEVICE: AudioObjectID = 2;
const STREAM: AudioObjectID = 4;
const VOLUME: AudioObjectID = 5;
const MUTE: AudioObjectID = 6;
const DEFAULT_LATENCY_TENTHS_MS: i32 = 2_500;

const BAD_OBJECT: OSStatus = kAudioHardwareBadObjectError as OSStatus;
const ILLEGAL_OPERATION: OSStatus = kAudioHardwareIllegalOperationError as OSStatus;
const UNSPECIFIED_ERROR: OSStatus = kAudioHardwareUnspecifiedError as OSStatus;

// The SDK defines these as C macros, so bindgen does not emit them.
const PLUGIN_TYPE: [u8; 16] = [
    0x44, 0x3a, 0xba, 0xb8, 0xe7, 0xb3, 0x49, 0x1a, 0xb9, 0x85, 0xbe, 0xb9, 0x18, 0x70, 0x30, 0xdb,
];
const DRIVER_INTERFACE: [u8; 16] = [
    0xee, 0xa5, 0x77, 0x3d, 0xcc, 0x43, 0x49, 0xf1, 0x8e, 0x00, 0x8f, 0x96, 0xe7, 0xd2, 0x3b, 0x17,
];
const IUNKNOWN: [u8; 16] = [
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
];
const NO_INTERFACE: OSStatus = 0x8000_4002_u32 as OSStatus;

static HOST: AtomicPtr<AudioServerPlugInHostInterface> = AtomicPtr::new(null_mut());
static REF_COUNT: AtomicU32 = AtomicU32::new(0);
static PCM: PcmRing = PcmRing::new();
static VOLUME_SCALAR_BITS: AtomicU32 = AtomicU32::new(1.0_f32.to_bits());
static APPLIED_GAIN_BITS: AtomicU32 = AtomicU32::new(1.0_f32.to_bits());
static HARDWARE_VOLUME: AtomicBool = AtomicBool::new(false);
static MUTED: AtomicBool = AtomicBool::new(false);
static STREAM_ENABLED: AtomicBool = AtomicBool::new(true);
static LAST_AUDIBLE: AtomicU64 = AtomicU64::new(0);
static PUBLISHED: AtomicBool = AtomicBool::new(false);
static LEASES: Mutex<Leases> = Mutex::new(Leases {
    readers: BTreeMap::new(),
    hardware_volume: None,
    wait_until_quiet: false,
});
static IO_CLIENTS: Mutex<u32> = Mutex::new(0);
static CLOCK_ANCHOR: AtomicU64 = AtomicU64::new(0);
static NOMINAL_RATE_BITS: AtomicU64 = AtomicU64::new(SAMPLE_RATE.to_bits());
static LATENCY_TENTHS_MS: AtomicU32 = AtomicU32::new(DEFAULT_LATENCY_TENTHS_MS as u32);
static CLOCK: OnceLock<ClockScale> = OnceLock::new();
static LEASE_TIMER: OnceLock<Result<(), OSStatus>> = OnceLock::new();

const LEASE_CHECK_NS: u64 = 2_000_000_000;
const LEASE_NS: u64 = 20_000_000_000;
const QUIET_NS: u64 = 5_000_000_000;

fn lock_driver_state<State>(state: &Mutex<State>) -> MutexGuard<'_, State> {
    #[expect(clippy::expect_used, reason = "poisoned driver state cannot be reused")]
    state.lock().expect("HAL driver state is poisoned")
}

struct ClockScale {
    ticks_per_ns: f64,
}

impl ClockScale {
    fn new() -> Self {
        let mut timebase = mach_timebase_info::default();
        // SAFETY: timebase is writable for the duration of the Mach call.
        let status = unsafe { mach_timebase_info(&mut timebase) };
        assert_eq!(status, 0);
        Self {
            ticks_per_ns: f64::from(timebase.denom) / f64::from(timebase.numer),
        }
    }

    fn ticks(&self, ns: u64) -> u64 {
        (ns as f64 * self.ticks_per_ns) as u64
    }

    fn period(&self, sample_rate: f64) -> f64 {
        self.ticks_per_ns * 1e9 * RING_FRAMES as f64 / sample_rate
    }
}

fn current_sample_rate() -> f64 {
    f64::from_bits(NOMINAL_RATE_BITS.load(Relaxed))
}

fn request_sample_rate_change(rate: f64) -> Result<(), OSStatus> {
    let host = HOST.load(Relaxed);
    if host.is_null() {
        return Err(UNSPECIFIED_ERROR);
    }
    // SAFETY: Core Audio keeps the host interface live. Passing the f64 bits in
    // the u64 change action avoids any heap allocation across the async callback.
    let status = unsafe {
        let Some(request_change) = (*host).RequestDeviceConfigurationChange else {
            return Err(UNSPECIFIED_ERROR);
        };
        request_change(host, DEVICE, rate.to_bits(), null_mut())
    };
    if status == 0 { Ok(()) } else { Err(status) }
}

fn clock() -> &'static ClockScale {
    CLOCK.get_or_init(ClockScale::new)
}

fn host_ticks() -> u64 {
    // SAFETY: mach_absolute_time has no inputs or preconditions.
    unsafe { mach_absolute_time() }
}

struct Leases {
    readers: BTreeMap<pid_t, u64>,
    hardware_volume: Option<(pid_t, u8)>,
    wait_until_quiet: bool,
}

impl Leases {
    fn expire(&mut self, now: u64) {
        let timeout = clock().ticks(LEASE_NS);
        let before = self.readers.len();
        self.readers.retain(|_, beat| now - *beat <= timeout);
        self.wait_until_quiet |= before != self.readers.len();
        if let Some((owner, _)) = self.hardware_volume
            && !self.readers.contains_key(&owner)
        {
            self.release_hardware_volume(owner);
        }
    }

    fn is_active(&self, pid: pid_t, now: u64) -> bool {
        pid > 0
            && self
                .readers
                .get(&pid)
                .is_some_and(|beat| now - *beat <= clock().ticks(LEASE_NS))
    }

    fn release_hardware_volume(&mut self, pid: pid_t) {
        if self.hardware_volume.is_some_and(|(owner, _)| owner == pid) {
            self.hardware_volume = None;
            HARDWARE_VOLUME.store(false, Relaxed);
        }
    }

    fn publish(&mut self, now: u64) -> bool {
        if !self.readers.is_empty() {
            self.wait_until_quiet = false;
            return true;
        }
        // A crashed reader cannot pause its player. Keep the device published while
        // audio is still playing so macOS does not immediately route it elsewhere.
        let audible = LAST_AUDIBLE.load(Relaxed);
        self.wait_until_quiet &=
            audible != 0 && now.saturating_sub(audible) <= clock().ticks(QUIET_NS);
        self.wait_until_quiet
    }
}

fn update_leases(change: Option<(pid_t, bool)>) {
    let (changed, latency_changed) = {
        let mut leases = lock_driver_state(&LEASES);
        let now = host_ticks();
        leases.expire(now);
        match change {
            Some((pid, true)) => {
                leases.readers.insert(pid.max(0), now);
            }
            Some((pid, false)) => {
                leases.readers.remove(&pid.max(0));
                leases.release_hardware_volume(pid);
            }
            None => {}
        }
        let published = leases.publish(now);
        let default_latency = DEFAULT_LATENCY_TENTHS_MS as u32;
        let latency_changed =
            !published && LATENCY_TENTHS_MS.swap(default_latency, Relaxed) != default_latency;
        (
            PUBLISHED.swap(published, Relaxed) != published,
            latency_changed,
        )
    };
    if latency_changed {
        properties::notify_latency();
    }
    if changed {
        notify(
            kAudioObjectPlugInObject,
            kAudioObjectPropertyScopeGlobal,
            &[
                kAudioPlugInPropertyDeviceList,
                kAudioObjectPropertyOwnedObjects,
            ],
        );
    }
}

fn reader_is_active(pid: pid_t) -> bool {
    let leases = lock_driver_state(&LEASES);
    leases.is_active(pid, host_ticks())
}

extern "C" fn check_leases(_: *mut c_void) {
    update_leases(None);
}

fn start_lease_timer() -> Result<(), OSStatus> {
    // SAFETY: Dispatch supplies the global queue and timer type. The source is
    // non-null before configuration, and the handler takes no retained context.
    unsafe {
        let queue = dispatch_get_global_queue(0, 0);
        let timer = dispatch_source_create(&raw const _dispatch_source_type_timer, 0, 0, queue);
        if timer.is_null() {
            return Err(UNSPECIFIED_ERROR);
        }
        // Core Audio keeps the initialized plug-in and its host alive in coreaudiod.
        dispatch_source_set_event_handler_f(timer, Some(check_leases));
        dispatch_source_set_timer(
            timer,
            dispatch_time(0, LEASE_CHECK_NS as i64),
            LEASE_CHECK_NS,
            LEASE_CHECK_NS / 4,
        );
        dispatch_resume(dispatch_object_t { _ds: timer });
    }
    Ok(())
}

fn notify<const N: usize>(object: AudioObjectID, scope: u32, selectors: &[u32; N]) {
    let host = HOST.load(Relaxed);
    if !host.is_null() {
        let addresses = selectors.map(|selector| AudioObjectPropertyAddress {
            mSelector: selector,
            mScope: scope,
            mElement: kAudioObjectPropertyElementMain,
        });
        // SAFETY: Core Audio keeps the host interface live. This callback reads
        // the N addresses synchronously from the local array.
        unsafe {
            let Some(properties_changed) = (*host).PropertiesChanged else {
                panic!("Core Audio host must provide PropertiesChanged");
            };
            properties_changed(host, object, N as u32, addresses.as_ptr());
        }
    }
}

static mut INTERFACE: AudioServerPlugInDriverInterface = AudioServerPlugInDriverInterface {
    _reserved: null_mut(),
    QueryInterface: Some(query_interface),
    AddRef: Some(add_ref),
    Release: Some(release),
    Initialize: Some(initialize),
    CreateDevice: Some(create_device),
    DestroyDevice: Some(destroy_device),
    AddDeviceClient: Some(device_client),
    RemoveDeviceClient: Some(device_client),
    PerformDeviceConfigurationChange: Some(perform_configuration),
    AbortDeviceConfigurationChange: Some(abort_configuration),
    HasProperty: Some(properties::has_property),
    IsPropertySettable: Some(properties::is_settable),
    GetPropertyDataSize: Some(properties::get_size),
    GetPropertyData: Some(properties::get_data),
    SetPropertyData: Some(properties::set_data),
    StartIO: Some(start_io),
    StopIO: Some(stop_io),
    GetZeroTimeStamp: Some(zero_timestamp),
    WillDoIOOperation: Some(will_do_io),
    BeginIOOperation: Some(io_boundary),
    DoIOOperation: Some(do_io),
    EndIOOperation: Some(io_boundary),
};

// Core Audio uses a pointer to the vtable pointer as the callback receiver.
static mut INTERFACE_POINTER: *mut AudioServerPlugInDriverInterface = &raw mut INTERFACE;

fn driver_ref() -> AudioServerPlugInDriverRef {
    &raw mut INTERFACE_POINTER
}

fn check_device(driver: AudioServerPlugInDriverRef, device: AudioObjectID) -> OSStatus {
    if driver == driver_ref() && device == DEVICE {
        0
    } else {
        BAD_OBJECT
    }
}

/// Creates the HAL driver for its Core Foundation plug-in type.
///
/// # Safety
///
/// A non-null `uuid` must be a live Core Foundation UUID for the duration of this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn BTPipeOutput_Create(_: CFAllocatorRef, uuid: CFUUIDRef) -> *mut c_void {
    // SAFETY: A non-null UUID is live by the factory's caller contract.
    if !uuid.is_null() && uuid_bytes(unsafe { CFUUIDGetUUIDBytes(uuid) }) == PLUGIN_TYPE {
        driver_ref().cast()
    } else {
        null_mut()
    }
}

fn uuid_bytes(uuid: CFUUIDBytes) -> [u8; 16] {
    [
        uuid.byte0,
        uuid.byte1,
        uuid.byte2,
        uuid.byte3,
        uuid.byte4,
        uuid.byte5,
        uuid.byte6,
        uuid.byte7,
        uuid.byte8,
        uuid.byte9,
        uuid.byte10,
        uuid.byte11,
        uuid.byte12,
        uuid.byte13,
        uuid.byte14,
        uuid.byte15,
    ]
}

unsafe extern "C" fn query_interface(
    receiver: *mut c_void,
    uuid: CFUUIDBytes,
    out: *mut *mut c_void,
) -> OSStatus {
    if receiver != driver_ref().cast() || out.is_null() {
        return ILLEGAL_OPERATION;
    }
    // SAFETY: The caller supplies a writable interface pointer slot.
    unsafe {
        out.write(null_mut());
    }
    let uuid = uuid_bytes(uuid);
    if uuid != DRIVER_INTERFACE && uuid != IUNKNOWN {
        return NO_INTERFACE;
    }
    // SAFETY: receiver is our live driver and out is the caller's writable slot.
    unsafe {
        add_ref(receiver);
        out.write(receiver);
    }
    0
}

unsafe extern "C" fn add_ref(receiver: *mut c_void) -> u32 {
    if receiver != driver_ref().cast() {
        return 0;
    }
    REF_COUNT.fetch_add(1, Relaxed) + 1
}

unsafe extern "C" fn release(receiver: *mut c_void) -> u32 {
    if receiver != driver_ref().cast() {
        return 0;
    }
    let Ok(previous) =
        REF_COUNT.fetch_update(Relaxed, Relaxed, |count| Some(count.saturating_sub(1)))
    else {
        unreachable!("the reference count update always returns a value");
    };
    previous.saturating_sub(1)
}

unsafe extern "C" fn initialize(
    driver: AudioServerPlugInDriverRef,
    host: AudioServerPlugInHostRef,
) -> OSStatus {
    if driver != driver_ref() {
        return BAD_OBJECT;
    }
    HOST.store(host.cast_mut(), Relaxed);
    clock();
    LEASE_TIMER
        .get_or_init(start_lease_timer)
        .err()
        .unwrap_or(0)
}

unsafe extern "C" fn create_device(
    _: AudioServerPlugInDriverRef,
    _: CFDictionaryRef,
    _: *const AudioServerPlugInClientInfo,
    _: *mut AudioObjectID,
) -> OSStatus {
    kAudioHardwareUnsupportedOperationError as OSStatus
}

unsafe extern "C" fn destroy_device(_: AudioServerPlugInDriverRef, _: AudioObjectID) -> OSStatus {
    kAudioHardwareUnsupportedOperationError as OSStatus
}

unsafe extern "C" fn device_client(
    driver: AudioServerPlugInDriverRef,
    device: AudioObjectID,
    _: *const AudioServerPlugInClientInfo,
) -> OSStatus {
    check_device(driver, device)
}

unsafe extern "C" fn perform_configuration(
    driver: AudioServerPlugInDriverRef,
    device: AudioObjectID,
    action: u64,
    _: *mut c_void,
) -> OSStatus {
    let status = check_device(driver, device);
    if status != 0 {
        return status;
    }
    let next_rate = f64::from_bits(action);
    if SUPPORTED_SAMPLE_RATES.contains(&next_rate) {
        NOMINAL_RATE_BITS.store(action, Relaxed);
        PCM.reset(next_rate);
        CLOCK_ANCHOR.store(host_ticks(), Relaxed);
    }
    0
}

unsafe extern "C" fn abort_configuration(
    driver: AudioServerPlugInDriverRef,
    device: AudioObjectID,
    _: u64,
    _: *mut c_void,
) -> OSStatus {
    check_device(driver, device)
}

unsafe extern "C" fn start_io(
    driver: AudioServerPlugInDriverRef,
    device: AudioObjectID,
    _: u32,
) -> OSStatus {
    let status = check_device(driver, device);
    if status != 0 {
        return status;
    }

    let mut clients = lock_driver_state(&IO_CLIENTS);
    if *clients == 0 {
        PCM.reset(current_sample_rate());
        APPLIED_GAIN_BITS.store(target_gain().to_bits(), Relaxed);
        LAST_AUDIBLE.store(0, Relaxed);
        CLOCK_ANCHOR.store(host_ticks(), Relaxed);
    }
    *clients += 1;
    0
}

fn target_gain() -> f32 {
    if MUTED.load(Relaxed) {
        0.0
    } else if HARDWARE_VOLUME.load(Relaxed) {
        1.0
    } else {
        let scalar = f32::from_bits(VOLUME_SCALAR_BITS.load(Relaxed));
        scalar * scalar
    }
}

unsafe extern "C" fn stop_io(
    driver: AudioServerPlugInDriverRef,
    device: AudioObjectID,
    _: u32,
) -> OSStatus {
    let status = check_device(driver, device);
    if status != 0 {
        return status;
    }

    let mut clients = lock_driver_state(&IO_CLIENTS);
    *clients = clients.saturating_sub(1);
    0
}

unsafe extern "C" fn zero_timestamp(
    driver: AudioServerPlugInDriverRef,
    device: AudioObjectID,
    _: u32,
    sample: *mut f64,
    host: *mut u64,
    seed: *mut u64,
) -> OSStatus {
    let status = check_device(driver, device);
    if status != 0 {
        return status;
    }

    let anchor = CLOCK_ANCHOR.load(Relaxed);
    let elapsed = host_ticks().saturating_sub(anchor);
    let period = clock().period(current_sample_rate());
    let periods_elapsed = (elapsed as f64 / period).floor();
    // SAFETY: Core Audio supplies writable sample-time, host-time, and seed outputs.
    unsafe {
        sample.write(periods_elapsed * RING_FRAMES as f64);
        host.write(anchor + (periods_elapsed * period) as u64);
        seed.write(anchor);
    }
    0
}

unsafe extern "C" fn will_do_io(
    driver: AudioServerPlugInDriverRef,
    device: AudioObjectID,
    _: u32,
    operation: u32,
    will_do: *mut Boolean,
    in_place: *mut Boolean,
) -> OSStatus {
    let status = check_device(driver, device);
    if status != 0 {
        return status;
    }

    // SAFETY: The callback contract makes each non-null output writable.
    unsafe {
        if !will_do.is_null() {
            will_do.write(Boolean::from(
                operation == kAudioServerPlugInIOOperationWriteMix,
            ));
        }
        if !in_place.is_null() {
            in_place.write(1);
        }
    }
    0
}

unsafe extern "C" fn io_boundary(
    driver: AudioServerPlugInDriverRef,
    device: AudioObjectID,
    _: u32,
    _: u32,
    _: u32,
    _: *const AudioServerPlugInIOCycleInfo,
) -> OSStatus {
    check_device(driver, device)
}

unsafe extern "C" fn do_io(
    driver: AudioServerPlugInDriverRef,
    device: AudioObjectID,
    stream: AudioObjectID,
    _: u32,
    operation: u32,
    frames: u32,
    cycle: *const AudioServerPlugInIOCycleInfo,
    main: *mut c_void,
    _: *mut c_void,
) -> OSStatus {
    let status = check_device(driver, device);
    if status != 0 {
        return status;
    }

    if operation == kAudioServerPlugInIOOperationWriteMix && stream == STREAM && frames != 0 {
        if main.is_null() {
            return ILLEGAL_OPERATION;
        }
        // SAFETY: Core Audio's WriteMix buffer contains frames of the stream's
        // physical format, which is interleaved stereo f32.
        let pcm = unsafe { slice::from_raw_parts(main.cast::<[f32; 2]>(), frames as usize) };
        // SAFETY: Core Audio supplies the live cycle info for WriteMix.
        let start = unsafe { (*cycle).mOutputTime.mSampleTime };
        let start_gain = f32::from_bits(APPLIED_GAIN_BITS.load(Relaxed));
        let (audible, end_gain) = PCM.write(
            start as u64,
            pcm,
            start_gain,
            target_gain(),
            current_sample_rate(),
        );
        APPLIED_GAIN_BITS.store(end_gain.to_bits(), Relaxed);
        if audible {
            LAST_AUDIBLE.store(host_ticks(), Relaxed);
        }
    }
    0
}
