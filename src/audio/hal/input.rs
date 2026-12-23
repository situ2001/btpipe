use super::{CfOwned, UNSPECIFIED, device, driver, set_property};
use crate::{
    audio::core_audio::{check, global_property, read_property, status_error},
    hal_protocol::{
        CHANNELS, ChunkHeader, FRAME_BYTES, MAX_CHUNK_FRAMES, OUTPUT_LATENCY_TENTHS_MS, PCM_CHUNK,
        READER_LEASE, SAMPLE_RATE, SUPPORTED_SAMPLE_RATES,
    },
    stream_wake,
};
use block2::RcBlock;
use coreaudio_sys::{
    AudioObjectGetPropertyData, AudioObjectID, AudioObjectSetPropertyData, CFDataGetBytePtr,
    CFDataGetLength, CFDataRef, CFNumberCreate, OSStatus, kAudioDevicePropertyNominalSampleRate,
    kAudioDeviceUnsupportedFormatError, kAudioHardwareBadPropertySizeError,
    kAudioHardwareIllegalOperationError, kAudioHardwareNotReadyError,
    kAudioHardwarePropertyDefaultOutputDevice, kAudioObjectSystemObject, kAudioObjectUnknown,
    kCFNumberIntType, kCFNumberSInt64Type,
};
use dispatch2::{
    _dispatch_source_type_timer, DispatchObject, DispatchQueue, DispatchRetained, DispatchSource,
    DispatchTime,
};
use std::{
    io, ptr,
    time::{Duration, Instant},
};

const BAD_SIZE: OSStatus = kAudioHardwareBadPropertySizeError as OSStatus;
const MIX_FRAMES: f64 = 512.0;
const RETRY_INTERVAL: Duration = Duration::from_millis(2);
const IDLE_INTERVAL: Duration = Duration::from_millis(32);
const READER_HEARTBEAT_NS: u64 = 2_000_000_000;

fn loaded_driver() -> io::Result<AudioObjectID> {
    driver()
        .map_err(|status| status_error("query btpipe Output driver", status))?
        .ok_or_else(driver_missing)
}

fn driver_missing() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        "btpipe Output driver is not loaded. Run `btpipe` and open More actions → HAL driver to install or reload it.",
    )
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
        if device() == Some(self.target) && default_output_device() == Some(self.target) {
            let _ = set_default_output_device(self.previous);
        }
    }
}

// Keep the device published until the parent restores the route, even if
// the worker releases its own lease before the parent reaps it.
pub(crate) struct OutputRoute {
    _default_output: Option<DefaultOutputGuard>,
    _heartbeat: Heartbeat,
    _lease: ReaderLease,
}

impl OutputRoute {
    pub(crate) fn switch_to_btpipe() -> Option<Self> {
        let driver = loaded_driver().ok()?;
        let lease = ReaderLease::acquire(driver).ok()?;
        Some(Self::new(
            lease,
            Some(DefaultOutputGuard::switch_to(device()?)?),
        ))
    }

    // Restore the output and stop the heartbeat before releasing the lease.
    fn new(lease: ReaderLease, default_output: Option<DefaultOutputGuard>) -> Self {
        Self {
            _default_output: default_output,
            _heartbeat: Heartbeat::start(lease.0),
            _lease: lease,
        }
    }
}

struct ReaderLease(AudioObjectID);

impl ReaderLease {
    fn acquire(driver: AudioObjectID) -> io::Result<Self> {
        set_reader_active(driver, true)
            .map_err(|status| status_error("publish btpipe Output", status))?;
        Ok(Self(driver))
    }
}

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

struct FetchSchedule {
    deadline: Instant,
    retry: Duration,
}

impl FetchSchedule {
    fn new(now: Instant) -> Self {
        Self {
            deadline: now,
            retry: RETRY_INTERVAL,
        }
    }

    fn advance(&mut self, now: Instant, frames: u32, sample_rate: f64) {
        let interval = if frames == 0 {
            let retry = self.retry;
            self.retry = (retry * 2).min(IDLE_INTERVAL);
            retry
        } else {
            self.retry = RETRY_INTERVAL;
            Duration::from_secs_f64(MIX_FRAMES / sample_rate)
        };
        // Advance from the scheduled instant so poll rounding and IPC time don't accumulate.
        self.deadline += interval;
        if self.deadline <= now {
            self.deadline = now + interval;
        }
    }
}

pub(super) struct HalInput {
    _route: OutputRoute,
    driver: AudioObjectID,
    device: AudioObjectID,
    schedule: FetchSchedule,
    state: CursorState,
    sample_rate: f64,
    rate_changed: bool,
    discontinuity: bool,
    chunk: Option<PcmChunk>,
}

impl HalInput {
    pub(super) fn preflight() -> io::Result<()> {
        loaded_driver().map(|_| ())
    }

    pub(super) fn open(auto_output: bool) -> io::Result<Self> {
        let driver = loaded_driver()?;
        let lease = ReaderLease::acquire(driver)?;

        // coreaudiod publishes the device asynchronously after the first lease.
        let deadline = Instant::now() + Duration::from_secs(3);
        let device = loop {
            stream_wake::check_stop()?;
            if let Some(device) = device() {
                break device;
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(io::Error::other("coreaudiod did not publish btpipe Output"));
            }
            crate::run_loop::wait_until(deadline.min(now + stream_wake::STOP_CHECK_INTERVAL));
        };

        let mut sample_rate = SAMPLE_RATE;
        // SAFETY: kAudioDevicePropertyNominalSampleRate writes an f64 nominal sample rate.
        let _ = unsafe {
            read_property(
                device,
                kAudioDevicePropertyNominalSampleRate,
                &mut sample_rate,
            )
        };
        if !SUPPORTED_SAMPLE_RATES.contains(&sample_rate) {
            sample_rate = SAMPLE_RATE;
        }
        let default_output = auto_output
            .then(|| DefaultOutputGuard::switch_to(device))
            .flatten();

        Ok(Self {
            _route: OutputRoute::new(lease, default_output),
            driver,
            device,
            schedule: FetchSchedule::new(Instant::now()),
            state: CursorState::new(),
            sample_rate,
            rate_changed: false,
            discontinuity: false,
            chunk: None,
        })
    }

    pub(super) fn set_latency_tenths_ms(&self, tenths_ms: u16) {
        let _ = set_i32_property(self.driver, OUTPUT_LATENCY_TENTHS_MS, i32::from(tenths_ms));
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

    pub(super) fn discard_buffered(&mut self) {
        self.chunk = None;
        // A negative cursor snapshots the current end of the driver ring.
        self.state = CursorState::new();
        self.schedule = FetchSchedule::new(Instant::now());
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
            if now < self.schedule.deadline {
                return Ok((0, None));
            }
            let frames = match self.fetch_chunk() {
                Ok(frames) => frames,
                // The driver couldn't get a stable snapshot during WriteMix or reset.
                Err(status) if status == kAudioHardwareNotReadyError as OSStatus => 0,
                Err(status) => return Err(status),
            };
            self.schedule.advance(now, frames, self.sample_rate);
            fetched = Some(frames);
            if self.discontinuity {
                return Ok((0, fetched));
            }
        }
        Ok((
            self.chunk.as_mut().map_or(0, |chunk| chunk.read(stereo)),
            fetched,
        ))
    }

    fn fetch_chunk(&mut self) -> Result<u32, OSStatus> {
        let (mut chunk, mut header) = PcmChunk::fetch(self.device, self.state.cursor)?;
        let decision = self.state.apply_header(&header);
        self.discontinuity = decision.discontinuity;
        if decision.refetch_from_zero {
            (chunk, header) = PcmChunk::fetch(self.device, 0)?;
            self.state.apply_refetch(&header);
        }
        if (header.sample_rate - self.sample_rate).abs() >= 0.5 {
            self.sample_rate = header.sample_rate;
            self.rate_changed = true;
            self.discontinuity = true;
        }
        self.chunk = Some(chunk);
        Ok(header.frames)
    }

    pub(super) fn next_fetch(&self) -> Instant {
        self.schedule.deadline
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fetch_tracks_mix_deadlines_and_backs_off_only_while_idle() {
        let start = Instant::now();
        let mut schedule = FetchSchedule::new(start);
        let cycle = Duration::from_secs_f64(512.0 / 48_000.0);
        schedule.advance(start + Duration::from_millis(1), 512, 48_000.0);
        assert_eq!(schedule.deadline, start + cycle);
        schedule.advance(schedule.deadline, 0, 48_000.0);
        assert_eq!(schedule.deadline, start + cycle + RETRY_INTERVAL);
        for _ in 0..5 {
            let before = schedule.deadline;
            schedule.advance(before, 0, 48_000.0);
            assert!(schedule.deadline <= before + IDLE_INTERVAL);
        }
        let resume = schedule.deadline;
        assert!(resume > start + cycle * 6);
        schedule.advance(resume, 512, 96_000.0);
        assert_eq!(
            schedule.deadline,
            resume + Duration::from_secs_f64(512.0 / 96_000.0)
        );
        let before = schedule.deadline;
        schedule.advance(before, 0, 96_000.0);
        assert_eq!(schedule.deadline, before + RETRY_INTERVAL);
    }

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
