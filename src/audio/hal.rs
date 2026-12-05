use super::core_audio::{check, global_property, read_property, status_error};
use crate::hal_protocol::{
    CHANNELS, ChunkHeader, DEVICE_UID, DRIVER_BUNDLE_ID, FRAME_BYTES, HARDWARE_VOLUME_PROPERTY,
    HardwareVolumeUpdate, MAX_CHUNK_FRAMES, OUTPUT_LATENCY_TENTHS_MS, PCM_CHUNK, READER_LEASE,
    RELEASE_HARDWARE_VOLUME, SAMPLE_RATE, SUPPORTED_SAMPLE_RATES, VOLUME_CHANGED,
};
use block2::RcBlock;
use coreaudio_sys::{
    AudioObjectAddPropertyListenerBlock, AudioObjectGetPropertyData,
    AudioObjectGetPropertyDataSize, AudioObjectHasProperty, AudioObjectID,
    AudioObjectRemovePropertyListenerBlock, AudioObjectSetPropertyData, CFDataCreate,
    CFDataGetBytePtr, CFDataGetLength, CFDataRef, CFIndex, CFNumberCreate, CFRelease,
    CFStringCreateWithCString, OSStatus, kAudioDevicePropertyNominalSampleRate,
    kAudioDeviceUnsupportedFormatError, kAudioHardwareBadPropertySizeError,
    kAudioHardwareIllegalOperationError, kAudioHardwarePropertyDefaultOutputDevice,
    kAudioHardwarePropertyTranslateBundleIDToPlugIn, kAudioHardwarePropertyTranslateUIDToDevice,
    kAudioHardwareUnknownPropertyError, kAudioHardwareUnspecifiedError,
    kAudioLevelControlPropertyScalarValue, kAudioObjectPropertyClass,
    kAudioObjectPropertyControlList, kAudioObjectSystemObject, kAudioObjectUnknown,
    kAudioVolumeControlClassID, kCFNumberIntType, kCFNumberSInt64Type, kCFStringEncodingUTF8,
};
use dispatch2::{
    _dispatch_source_type_timer, DispatchObject, DispatchQueue, DispatchRetained, DispatchSource,
    DispatchTime,
};
use objc2_core_audio::AudioObjectPropertyAddress;
use std::{
    ffi::{CStr, c_void},
    io,
    os::{fd::AsRawFd, unix::net::UnixStream},
    ptr::{self, NonNull},
    time::{Duration, Instant},
};

const BAD_SIZE: OSStatus = kAudioHardwareBadPropertySizeError as OSStatus;
const UNKNOWN_PROPERTY: OSStatus = kAudioHardwareUnknownPropertyError as OSStatus;
const UNSPECIFIED: OSStatus = kAudioHardwareUnspecifiedError as OSStatus;
const FETCH_INTERVAL: Duration = Duration::from_millis(10);
const READER_HEARTBEAT_NS: u64 = 2_000_000_000;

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

fn find_object(selector: u32, id: &CStr) -> Option<AudioObjectID> {
    // SAFETY: id is NUL-terminated and this create call returns an owned reference.
    let id = unsafe {
        CfOwned::from_owned(CFStringCreateWithCString(
            ptr::null(),
            id.as_ptr(),
            kCFStringEncodingUTF8,
        ))
    }?;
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
    (status == 0 && object != kAudioObjectUnknown).then_some(object)
}

fn driver() -> Option<AudioObjectID> {
    find_object(
        kAudioHardwarePropertyTranslateBundleIDToPlugIn,
        DRIVER_BUNDLE_ID,
    )
}

fn device() -> Option<AudioObjectID> {
    find_object(kAudioHardwarePropertyTranslateUIDToDevice, DEVICE_UID)
}

fn driver_missing() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        "btpipe Output driver is not loaded. Run `btpipe` and open More actions → HAL driver to install or reload it.",
    )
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

fn set_reader_active(driver: AudioObjectID, active: bool) -> Result<(), OSStatus> {
    set_i32_property(driver, READER_LEASE, i32::from(active))
}

fn set_i32_property(driver: AudioObjectID, selector: u32, number: i32) -> Result<(), OSStatus> {
    // SAFETY: The input is an i32. CFNumberCreate returns an owned reference.
    let value = unsafe {
        CfOwned::from_owned(CFNumberCreate(
            ptr::null(),
            kCFNumberIntType.into(),
            (&raw const number).cast(),
        ))
    }
    .ok_or(UNSPECIFIED)?;
    set_property(driver, selector, &value)
}

fn default_output_device() -> Option<AudioObjectID> {
    let mut current = kAudioObjectUnknown;
    // SAFETY: kAudioHardwarePropertyDefaultOutputDevice writes an AudioObjectID.
    unsafe {
        read_property(
            kAudioObjectSystemObject,
            kAudioHardwarePropertyDefaultOutputDevice,
            &mut current,
        )
    }
    .ok()?;
    (current != kAudioObjectUnknown).then_some(current)
}

fn set_default_output_device(device: AudioObjectID) -> Result<(), OSStatus> {
    // SAFETY: kAudioHardwarePropertyDefaultOutputDevice takes an AudioObjectID.
    check(unsafe {
        AudioObjectSetPropertyData(
            kAudioObjectSystemObject,
            &global_property(kAudioHardwarePropertyDefaultOutputDevice),
            0,
            ptr::null(),
            size_of_val(&device) as u32,
            (&raw const device).cast(),
        )
    })
}

struct DefaultOutputGuard {
    previous: AudioObjectID,
    target: AudioObjectID,
}

impl DefaultOutputGuard {
    fn switch_to(target: AudioObjectID) -> Option<Self> {
        let previous = default_output_device()?;
        if previous == target {
            return None;
        }
        set_default_output_device(target).ok()?;
        Some(Self { previous, target })
    }
}

impl Drop for DefaultOutputGuard {
    fn drop(&mut self) {
        if default_output_device() == Some(self.target) {
            let _ = set_default_output_device(self.previous);
        }
    }
}

struct ReaderLease(AudioObjectID);

impl Drop for ReaderLease {
    fn drop(&mut self) {
        let _ = set_reader_active(self.0, false);
    }
}

struct Heartbeat {
    timer: DispatchRetained<DispatchSource>,
    queue: DispatchRetained<DispatchQueue>,
}

impl Heartbeat {
    fn start(driver: AudioObjectID) -> Self {
        let queue = DispatchQueue::new("dev.btpipe.hal-reader", None);
        // SAFETY: A timer source takes zero handle and mask and targets this serial queue.
        let timer = unsafe {
            DispatchSource::new(
                (&raw const _dispatch_source_type_timer).cast_mut(),
                0,
                0,
                Some(&queue),
            )
        };
        let interval = READER_HEARTBEAT_NS;
        timer.set_timer(
            DispatchTime::NOW.time(interval as i64),
            interval,
            interval / 8,
        );
        let renew = RcBlock::new(move || {
            let _ = set_reader_active(driver, true);
        });
        // SAFETY: Dispatch copies the block. Its only capture is the driver ID.
        unsafe { timer.set_event_handler_with_block(RcBlock::as_ptr(&renew)) };
        timer.activate();
        Self { timer, queue }
    }
}

impl Drop for Heartbeat {
    fn drop(&mut self) {
        self.timer.cancel();
        self.queue.exec_sync(|| {});
    }
}

#[derive(Default)]
struct CursorState {
    generation: Option<u64>,
    cursor: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FetchDecision {
    refetch_from_zero: bool,
    discontinuity: bool,
}

impl CursorState {
    fn new() -> Self {
        Self {
            generation: None,
            cursor: -1,
        }
    }

    fn apply_header(&mut self, header: &ChunkHeader) -> FetchDecision {
        let generation_changed = self
            .generation
            .is_some_and(|previous| previous != header.generation);
        let skipped = !generation_changed
            && u64::try_from(self.cursor).is_ok_and(|cursor| header.start_sample > cursor);
        self.generation = Some(header.generation);
        if generation_changed && header.start_sample != 0 {
            self.cursor = 0;
            return FetchDecision {
                refetch_from_zero: true,
                discontinuity: true,
            };
        }
        self.cursor = (header.start_sample + u64::from(header.frames)) as i64;
        FetchDecision {
            refetch_from_zero: false,
            discontinuity: generation_changed || skipped,
        }
    }

    fn apply_refetch(&mut self, header: &ChunkHeader) {
        self.generation = Some(header.generation);
        self.cursor = (header.start_sample + u64::from(header.frames)) as i64;
    }
}

pub(super) struct HalInput {
    // Restore default output and stop the heartbeat before releasing the lease.
    _default_output: Option<DefaultOutputGuard>,
    _heartbeat: Heartbeat,
    _lease: ReaderLease,
    driver: AudioObjectID,
    device: AudioObjectID,
    next_fetch: Instant,
    state: CursorState,
    sample_rate: f64,
    rate_changed: bool,
    discontinuity: bool,
    chunk: Option<PcmChunk>,
}

impl HalInput {
    pub(super) fn preflight() -> io::Result<()> {
        driver().map(|_| ()).ok_or_else(driver_missing)
    }

    pub(super) fn open(auto_output: bool) -> io::Result<Self> {
        let driver = driver().ok_or_else(driver_missing)?;
        set_reader_active(driver, true)
            .map_err(|status| status_error("publish btpipe Output", status))?;
        let lease = ReaderLease(driver);

        // coreaudiod publishes the device asynchronously after the first lease.
        let deadline = Instant::now() + Duration::from_secs(3);
        let device = loop {
            if let Some(device) = device() {
                break device;
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(io::Error::other(
                    "coreaudiod did not publish btpipe Output",
                ));
            }
            crate::run_loop::wait_until(deadline.min(now + Duration::from_millis(50)));
        };

        let mut sample_rate = SAMPLE_RATE;
        // SAFETY: kAudioDevicePropertyNominalSampleRate writes an f64 nominal sample rate.
        let _ = unsafe {
            read_property(device, kAudioDevicePropertyNominalSampleRate, &mut sample_rate)
        };
        if !SUPPORTED_SAMPLE_RATES.contains(&sample_rate) {
            sample_rate = SAMPLE_RATE;
        }
        let default_output = auto_output
            .then(|| DefaultOutputGuard::switch_to(device))
            .flatten();

        Ok(Self {
            _default_output: default_output,
            _heartbeat: Heartbeat::start(driver),
            _lease: lease,
            driver,
            device,
            next_fetch: Instant::now(),
            state: CursorState::new(),
            sample_rate,
            rate_changed: false,
            discontinuity: false,
            chunk: None,
        })
    }

    pub(super) fn set_latency_tenths_ms(&self, tenths_ms: u16) {
        let _ = set_i32_property(
            self.driver,
            OUTPUT_LATENCY_TENTHS_MS,
            i32::from(tenths_ms),
        );
    }

    pub(super) fn sample_rate_hz(&self) -> u32 {
        self.sample_rate.round() as u32
    }

    pub(super) fn set_sample_rate(&self, rate_hz: u32) -> Result<(), OSStatus> {
        let rate = f64::from(rate_hz);
        // SAFETY: kAudioDevicePropertyNominalSampleRate takes an f64 nominal sample rate.
        check(unsafe {
            AudioObjectSetPropertyData(
                self.device,
                &global_property(kAudioDevicePropertyNominalSampleRate),
                0,
                ptr::null(),
                size_of_val(&rate) as u32,
                (&raw const rate).cast(),
            )
        })
    }

    pub(super) fn take_rate_changed(&mut self) -> Option<u32> {
        std::mem::take(&mut self.rate_changed).then(|| self.sample_rate_hz())
    }

    pub(super) fn take_discontinuity(&mut self) -> bool {
        std::mem::take(&mut self.discontinuity)
    }

    pub(super) fn read(&mut self, stereo: &mut [f32]) -> Result<(u32, Option<u32>), OSStatus> {
        if self.discontinuity {
            return Ok((0, None));
        }
        let mut fetched = None;
        if self.chunk.as_ref().is_none_or(|chunk| chunk.remaining == 0) {
            let now = Instant::now();
            if now < self.next_fetch {
                return Ok((0, None));
            }
            self.next_fetch = now + FETCH_INTERVAL;
            let (mut chunk, mut header) = PcmChunk::fetch(self.device, self.state.cursor)?;
            let decision = self.state.apply_header(&header);
            if decision.refetch_from_zero {
                (chunk, header) = PcmChunk::fetch(self.device, 0)?;
                self.state.apply_refetch(&header);
            }
            let rate_changed = (header.sample_rate - self.sample_rate).abs() >= 0.5;
            if rate_changed {
                self.sample_rate = header.sample_rate;
                self.rate_changed = true;
            }
            fetched = Some(header.frames);
            self.chunk = Some(chunk);
            if decision.discontinuity || rate_changed {
                self.discontinuity = true;
                return Ok((0, fetched));
            }
        }
        Ok((
            self.chunk.as_mut().map_or(0, |chunk| chunk.read(stereo)),
            fetched,
        ))
    }

    pub(super) fn next_fetch(&self) -> Instant {
        self.next_fetch
    }
}

impl Drop for HalInput {
    fn drop(&mut self) {
        let _ = set_i32_property(self.driver, OUTPUT_LATENCY_TENTHS_MS, 0);
    }
}

struct PcmChunk {
    data: CfOwned<coreaudio_sys::__CFData>,
    offset: usize,
    remaining: u32,
}

impl PcmChunk {
    fn fetch(device: AudioObjectID, cursor: i64) -> Result<(Self, ChunkHeader), OSStatus> {
        // SAFETY: The input is an i64. CFNumberCreate returns an owned reference.
        let qualifier = unsafe {
            CfOwned::from_owned(CFNumberCreate(
                ptr::null(),
                kCFNumberSInt64Type.into(),
                (&raw const cursor).cast(),
            ))
        }
        .ok_or(UNSPECIFIED)?;
        let cursor_ref = qualifier.as_ptr();
        let mut raw: CFDataRef = ptr::null();
        let mut size = size_of::<CFDataRef>() as u32;
        // SAFETY: The PCM property takes a CFNumberRef and returns an owned CFDataRef.
        check(unsafe {
            AudioObjectGetPropertyData(
                device,
                &global_property(PCM_CHUNK),
                size_of_val(&cursor_ref) as u32,
                (&raw const cursor_ref).cast(),
                &mut size,
                (&raw mut raw).cast(),
            )
        })?;
        // SAFETY: A successful PCM property read transfers ownership to the client.
        let data = unsafe { CfOwned::from_owned(raw) }
            .ok_or(kAudioHardwareIllegalOperationError as OSStatus)?;
        // SAFETY: data is a live CFData returned by the driver.
        let len = unsafe { CFDataGetLength(data.as_ptr()) } as usize;
        let header_len = size_of::<ChunkHeader>();
        if len < header_len {
            return Err(BAD_SIZE);
        }
        // SAFETY: The bytes cover an entire C-layout header whose fields accept all bit patterns.
        let header = unsafe {
            CFDataGetBytePtr(data.as_ptr())
                .cast::<ChunkHeader>()
                .read_unaligned()
        };
        if header.channels != CHANNELS || !SUPPORTED_SAMPLE_RATES.contains(&header.sample_rate) {
            return Err(kAudioDeviceUnsupportedFormatError as OSStatus);
        }
        if u64::from(header.frames) > MAX_CHUNK_FRAMES
            || len != header_len + header.frames as usize * FRAME_BYTES
        {
            return Err(BAD_SIZE);
        }
        let chunk = Self {
            data,
            offset: header_len,
            remaining: header.frames,
        };
        Ok((chunk, header))
    }

    fn read(&mut self, stereo: &mut [f32]) -> u32 {
        let frames = self
            .remaining
            .min((stereo.len() / CHANNELS as usize) as u32);
        let bytes = frames as usize * FRAME_BYTES;
        // SAFETY: fetch validated the payload length. The destination has room for frames.
        unsafe {
            let source = CFDataGetBytePtr(self.data.as_ptr()).add(self.offset);
            ptr::copy_nonoverlapping(source, stereo.as_mut_ptr().cast(), bytes);
        }
        self.offset += bytes;
        self.remaining -= frames;
        frames
    }
}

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
        let driver = driver().ok_or(UNKNOWN_PROPERTY)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn header(generation: u64, start_sample: u64, frames: u32) -> ChunkHeader {
        ChunkHeader {
            generation,
            start_sample,
            frames,
            channels: CHANNELS,
            sample_rate: SAMPLE_RATE,
        }
    }

    #[test]
    fn cursor_state_refetches_from_zero_when_generation_bumps() {
        let mut state = CursorState::new();
        assert_eq!(
            state.apply_header(&header(1, 500_000, 0)),
            FetchDecision {
                refetch_from_zero: false,
                discontinuity: false,
            }
        );
        assert_eq!(state.cursor, 500_000);

        // Normal continuous read.
        assert_eq!(
            state.apply_header(&header(1, 500_000, 512)),
            FetchDecision {
                refetch_from_zero: false,
                discontinuity: false,
            }
        );
        assert_eq!(state.cursor, 500_512);

        // Pause/resume bumped generation and already wrote 512 frames from sample 0;
        // driver rejected the stale cursor and returned start_sample = 512, frames = 0.
        assert_eq!(
            state.apply_header(&header(2, 512, 0)),
            FetchDecision {
                refetch_from_zero: true,
                discontinuity: true,
            }
        );
        assert_eq!(state.cursor, 0);

        state.apply_refetch(&header(2, 0, 512));
        assert_eq!(state.generation, Some(2));
        assert_eq!(state.cursor, 512);
    }

    #[test]
    fn cursor_state_skips_refetch_when_new_generation_starts_at_zero_and_detects_gaps() {
        let mut state = CursorState::new();
        state.apply_header(&header(1, 1_000, 0));

        // Ring overrun jumped forward within the same generation.
        assert_eq!(
            state.apply_header(&header(1, 20_000, 512)),
            FetchDecision {
                refetch_from_zero: false,
                discontinuity: true,
            }
        );
        assert_eq!(state.cursor, 20_512);

        // Generation bumped before WriteMix delivered any frames (start_sample == 0).
        assert_eq!(
            state.apply_header(&header(2, 0, 0)),
            FetchDecision {
                refetch_from_zero: false,
                discontinuity: true,
            }
        );
        assert_eq!(state.cursor, 0);
    }
}
