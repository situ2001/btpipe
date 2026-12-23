//! Plays brief silence through macOS's native A2DP output before a forced
//! Classic takeover so the headset's ACL keeps controller high priority.
use crate::{audio, run_loop};
use coreaudio_sys::{
    AudioBuffer, AudioBufferList, AudioDeviceCreateIOProcID, AudioDeviceDestroyIOProcID,
    AudioDeviceIOProcID, AudioDeviceStart, AudioDeviceStop, AudioObjectID, AudioTimeStamp,
    OSStatus, kAudioHardwareUnspecifiedError,
};
use dispatch2::{DispatchQueue, DispatchRetained};
use std::{
    ffi::c_void,
    io, ptr,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, TryRecvError},
    },
    time::{Duration, Instant},
};

const POLL_INTERVAL: Duration = Duration::from_millis(10);
const DEFAULT_TIMING: WarmupTiming = WarmupTiming {
    // bluetoothd raises ACL priority ~4 ms after Core Audio starts A2DP output.
    silence: Duration::from_millis(150),
    start_timeout: Duration::from_secs(1),
    // Keep silence running after forced disconnect until Core Audio unpublishes
    // the device, capped so teardown finishes without hanging on a stale output.
    release_limit: Duration::from_millis(300),
};

#[derive(Clone, Copy)]
struct WarmupTiming {
    silence: Duration,
    start_timeout: Duration,
    release_limit: Duration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StartFailure {
    Cancelled,
    Status(OSStatus),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Active,
    Failed,
}

trait WarmupHal: Send + Sync + 'static {
    type Proc: Send + 'static;

    fn create_io_proc(&self, device: AudioObjectID) -> Result<Self::Proc, OSStatus>;
    fn start(&self, device: AudioObjectID, proc_id: &Self::Proc) -> Result<(), OSStatus>;
    fn stop(&self, device: AudioObjectID, proc_id: &Self::Proc);
    fn destroy_io_proc(&self, device: AudioObjectID, proc_id: Self::Proc);
    fn is_running(&self, device: AudioObjectID) -> bool;
}

struct CoreAudioProc(AudioDeviceIOProcID);

struct CoreAudioHal;

impl WarmupHal for CoreAudioHal {
    type Proc = CoreAudioProc;

    fn create_io_proc(&self, device: AudioObjectID) -> Result<Self::Proc, OSStatus> {
        let mut proc_id: AudioDeviceIOProcID = None;
        // SAFETY: silence_io_proc is an extern "C" callback with no client context.
        let status = unsafe {
            AudioDeviceCreateIOProcID(device, Some(silence_io_proc), ptr::null_mut(), &mut proc_id)
        };
        audio::check_os_status(status)?;
        if proc_id.is_none() {
            return Err(kAudioHardwareUnspecifiedError as OSStatus);
        }
        Ok(CoreAudioProc(proc_id))
    }

    fn start(&self, device: AudioObjectID, proc_id: &Self::Proc) -> Result<(), OSStatus> {
        // SAFETY: proc_id was registered on this device and has not been destroyed.
        audio::check_os_status(unsafe { AudioDeviceStart(device, proc_id.0) })
    }

    fn stop(&self, device: AudioObjectID, proc_id: &Self::Proc) {
        // SAFETY: Stopping an already-stopped or gone device simply returns an error.
        unsafe {
            AudioDeviceStop(device, proc_id.0);
        }
    }

    fn destroy_io_proc(&self, device: AudioObjectID, proc_id: Self::Proc) {
        // SAFETY: proc_id belongs to this device and is destroyed at most once.
        unsafe {
            AudioDeviceDestroyIOProcID(device, proc_id.0);
        }
    }

    fn is_running(&self, device: AudioObjectID) -> bool {
        audio::device_is_running(device)
    }
}

unsafe extern "C" fn silence_io_proc(
    _: AudioObjectID,
    _: *const AudioTimeStamp,
    _: *const AudioBufferList,
    _: *const AudioTimeStamp,
    output: *mut AudioBufferList,
    _: *const AudioTimeStamp,
    _: *mut c_void,
) -> OSStatus {
    if output.is_null() {
        return 0;
    }
    // SAFETY: Core Audio passes a valid AudioBufferList with mNumberBuffers
    // writable buffers for the duration of this real-time callback.
    unsafe {
        let count = (*output).mNumberBuffers as usize;
        let buffers = (&raw mut (*output).mBuffers).cast::<AudioBuffer>();
        for index in 0..count {
            let buffer = &mut *buffers.add(index);
            if !buffer.mData.is_null() {
                ptr::write_bytes(buffer.mData.cast::<u8>(), 0, buffer.mDataByteSize as usize);
            }
        }
    }
    0
}

// Held by Arc so serial-queue cleanup finishes even after NativeWarmup drops.
struct SilentOutput<Hal: WarmupHal> {
    device: AudioObjectID,
    hal: Hal,
    cancelled: AtomicBool,
    proc_id: Mutex<Option<Hal::Proc>>,
}

impl<Hal: WarmupHal> SilentOutput<Hal> {
    fn new(device: AudioObjectID, hal: Hal) -> Self {
        Self {
            device,
            hal,
            cancelled: AtomicBool::new(false),
            proc_id: Mutex::new(None),
        }
    }

    // Runs exclusively on the warmup serial queue.
    fn start(&self) -> Result<(), StartFailure> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(StartFailure::Cancelled);
        }
        let proc_id = self
            .hal
            .create_io_proc(self.device)
            .map_err(StartFailure::Status)?;
        if self.cancelled.load(Ordering::Acquire) {
            self.hal.destroy_io_proc(self.device, proc_id);
            return Err(StartFailure::Cancelled);
        }
        if let Err(status) = self.hal.start(self.device, &proc_id) {
            self.hal.stop(self.device, &proc_id);
            self.hal.destroy_io_proc(self.device, proc_id);
            return Err(StartFailure::Status(status));
        }
        let mut slot = self.proc_id.lock().unwrap_or_else(PoisonError::into_inner);
        *slot = Some(proc_id);
        Ok(())
    }

    // Runs exclusively on the warmup serial queue.
    fn remove(&self) {
        let proc_id = self
            .proc_id
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(proc_id) = proc_id {
            self.hal.stop(self.device, &proc_id);
            self.hal.destroy_io_proc(self.device, proc_id);
        }
    }

    fn is_running(&self) -> bool {
        !self.cancelled.load(Ordering::Acquire) && self.hal.is_running(self.device)
    }
}

struct ActiveWarmup<Hal: WarmupHal> {
    output: Arc<SilentOutput<Hal>>,
    queue: DispatchRetained<DispatchQueue>,
}

impl<Hal: WarmupHal> ActiveWarmup<Hal> {
    fn stop(self) {
        self.output.cancelled.store(true, Ordering::Release);
        let output = self.output;
        self.queue.exec_async(move || output.remove());
    }
}

struct WarmupSession<Hal: WarmupHal> {
    active: Option<ActiveWarmup<Hal>>,
    release_limit: Duration,
}

impl<Hal: WarmupHal> WarmupSession<Hal> {
    fn inactive(release_limit: Duration) -> Self {
        Self {
            active: None,
            release_limit,
        }
    }

    fn start_device(
        device: AudioObjectID,
        hal: Hal,
        timing: WarmupTiming,
        check_owner: &impl Fn() -> io::Result<()>,
    ) -> io::Result<(Self, Outcome)> {
        let started_at = Instant::now();
        let output = Arc::new(SilentOutput::new(device, hal));
        let queue = DispatchQueue::new("dev.btpipe.native-warmup", None);
        let mut session = Self {
            active: Some(ActiveWarmup {
                output: Arc::clone(&output),
                queue: queue.clone(),
            }),
            release_limit: timing.release_limit,
        };

        let (start_sender, start_receiver) = mpsc::sync_channel(1);
        let start_output = Arc::clone(&output);
        queue.exec_async(move || {
            let _ = start_sender.try_send(start_output.start());
        });

        match wait_for_reply(
            &start_receiver,
            started_at + timing.start_timeout,
            check_owner,
        )? {
            Some(Ok(())) => {}
            Some(Err(StartFailure::Status(status))) => {
                tracing::warn!(
                    device,
                    elapsed_ms = elapsed_ms(started_at),
                    status,
                    "ACL priority warmup failed to start output; continuing takeover"
                );
                session.stop();
                return Ok((session, Outcome::Failed));
            }
            Some(Err(StartFailure::Cancelled)) => {
                session.stop();
                return Ok((session, Outcome::Failed));
            }
            None => {
                tracing::warn!(
                    device,
                    elapsed_ms = elapsed_ms(started_at),
                    timeout_ms = timing.start_timeout.as_millis() as u64,
                    "ACL priority warmup timed out starting output; continuing takeover"
                );
                session.stop();
                return Ok((session, Outcome::Failed));
            }
        }

        let playing_since = Instant::now();
        wait_silence(playing_since + timing.silence, check_owner)?;

        let (running_sender, running_receiver) = mpsc::sync_channel(1);
        let running_output = Arc::clone(&output);
        queue.exec_async(move || {
            let _ = running_sender.try_send(running_output.is_running());
        });

        let running = wait_for_reply(
            &running_receiver,
            Instant::now() + timing.start_timeout,
            check_owner,
        )?
        .unwrap_or(false);
        if !running {
            tracing::warn!(
                device,
                elapsed_ms = elapsed_ms(started_at),
                "ACL priority warmup output stopped before disconnect; continuing takeover"
            );
            session.stop();
            return Ok((session, Outcome::Failed));
        }

        tracing::info!(
            device,
            start_ms = playing_since
                .saturating_duration_since(started_at)
                .as_millis() as u64,
            silence_ms = elapsed_ms(playing_since),
            "ACL priority warmup active"
        );
        Ok((session, Outcome::Active))
    }

    fn stop_if_release_elapsed(&mut self, since_cancel: Duration) {
        if since_cancel >= self.release_limit {
            self.stop();
        }
    }

    fn stop(&mut self) {
        if let Some(active) = self.active.take() {
            active.stop();
        }
    }
}

impl<Hal: WarmupHal> Drop for WarmupSession<Hal> {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Keeps silent output running on macOS's native A2DP device across a forced
/// takeover disconnect, then stops and destroys the IOProc on release or drop.
pub(crate) struct NativeWarmup(WarmupSession<CoreAudioHal>);

impl NativeWarmup {
    /// Starts brief silence on the headset's native A2DP output if present.
    /// Warmup failures degrade to a no-op so takeover still proceeds; only
    /// parent cancellation via `check_owner` returns an error.
    pub(crate) fn start(
        prefix: &str,
        check_owner: impl Fn() -> io::Result<()>,
    ) -> io::Result<Self> {
        check_owner()?;
        let device = match audio::bluetooth_music_output(prefix) {
            Ok(Some(device)) => device,
            Ok(None) => {
                tracing::debug!(
                    prefix,
                    "ACL priority warmup skipped: no macOS A2DP output device"
                );
                return Ok(Self(WarmupSession::inactive(DEFAULT_TIMING.release_limit)));
            }
            Err(error) => {
                tracing::warn!(
                    prefix,
                    %error,
                    "ACL priority warmup skipped: could not inspect Core Audio devices"
                );
                return Ok(Self(WarmupSession::inactive(DEFAULT_TIMING.release_limit)));
            }
        };
        let (session, _) =
            WarmupSession::start_device(device, CoreAudioHal, DEFAULT_TIMING, &check_owner)?;
        Ok(Self(session))
    }

    pub(crate) fn stop_if_release_elapsed(&mut self, since_cancel: Duration) {
        self.0.stop_if_release_elapsed(since_cancel);
    }

    pub(crate) fn stop(&mut self) {
        self.0.stop();
    }
}

fn elapsed_ms(since: Instant) -> u64 {
    since.elapsed().as_millis() as u64
}

fn wait_for_reply<Value>(
    receiver: &mpsc::Receiver<Value>,
    deadline: Instant,
    check_owner: &impl Fn() -> io::Result<()>,
) -> io::Result<Option<Value>> {
    loop {
        check_owner()?;
        match receiver.try_recv() {
            Ok(value) => return Ok(Some(value)),
            Err(TryRecvError::Disconnected) => return Ok(None),
            Err(TryRecvError::Empty) => {}
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        run_loop::wait_until(Instant::now() + remaining.min(POLL_INTERVAL));
    }
}

fn wait_silence(deadline: Instant, check_owner: &impl Fn() -> io::Result<()>) -> io::Result<()> {
    loop {
        check_owner()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        run_loop::wait_until(Instant::now() + remaining.min(POLL_INTERVAL));
    }
}

#[cfg(test)]
#[expect(
    clippy::unwrap_used,
    reason = "fake HAL synchronization in unit tests must not be poisoned"
)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    const FAST_TIMING: WarmupTiming = WarmupTiming {
        silence: Duration::from_millis(25),
        start_timeout: Duration::from_millis(80),
        release_limit: Duration::from_millis(50),
    };

    #[derive(Default)]
    struct FakeState {
        created: usize,
        started: usize,
        stopped: usize,
        destroyed: usize,
        create_status: OSStatus,
        start_status: OSStatus,
        running: bool,
        start_gate: Option<Arc<Barrier>>,
    }

    #[derive(Clone, Default)]
    struct FakeHal {
        state: Arc<Mutex<FakeState>>,
    }

    impl FakeHal {
        fn running() -> Self {
            Self {
                state: Arc::new(Mutex::new(FakeState {
                    running: true,
                    ..FakeState::default()
                })),
            }
        }

        fn wait_destroyed(&self, expected: usize) {
            let deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < deadline {
                if self.state.lock().unwrap().destroyed == expected {
                    return;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            panic!(
                "expected {expected} destroyed procs, saw {}",
                self.state.lock().unwrap().destroyed
            );
        }
    }

    impl WarmupHal for FakeHal {
        type Proc = usize;

        fn create_io_proc(&self, _: AudioObjectID) -> Result<Self::Proc, OSStatus> {
            let mut state = self.state.lock().unwrap();
            if state.create_status != 0 {
                return Err(state.create_status);
            }
            state.created += 1;
            Ok(state.created)
        }

        fn start(&self, _: AudioObjectID, _: &Self::Proc) -> Result<(), OSStatus> {
            let (status, gate) = {
                let mut state = self.state.lock().unwrap();
                state.started += 1;
                (state.start_status, state.start_gate.clone())
            };
            if let Some(gate) = gate {
                gate.wait();
            }
            audio::check_os_status(status)
        }

        fn stop(&self, _: AudioObjectID, _: &Self::Proc) {
            self.state.lock().unwrap().stopped += 1;
        }

        fn destroy_io_proc(&self, _: AudioObjectID, _: Self::Proc) {
            self.state.lock().unwrap().destroyed += 1;
        }

        fn is_running(&self, _: AudioObjectID) -> bool {
            self.state.lock().unwrap().running
        }
    }

    #[test]
    fn silence_io_proc_zeroes_output_buffers_and_ignores_nulls() {
        // SAFETY: Null output pointer is explicitly guarded.
        let null_status = unsafe {
            silence_io_proc(
                0,
                ptr::null(),
                ptr::null(),
                ptr::null(),
                ptr::null_mut(),
                ptr::null(),
                ptr::null_mut(),
            )
        };
        assert_eq!(null_status, 0);

        let mut samples = [0xAA_u8; 16];
        let mut list = AudioBufferList {
            mNumberBuffers: 1,
            mBuffers: [AudioBuffer {
                mNumberChannels: 2,
                mDataByteSize: samples.len() as u32,
                mData: samples.as_mut_ptr().cast(),
            }],
        };
        // SAFETY: list is a valid single-buffer AudioBufferList pointing to writable samples.
        let status = unsafe {
            silence_io_proc(
                0,
                ptr::null(),
                ptr::null(),
                ptr::null(),
                &raw mut list,
                ptr::null(),
                ptr::null_mut(),
            )
        };
        assert_eq!(status, 0);
        assert_eq!(samples, [0_u8; 16]);
    }

    #[test]
    fn active_warmup_stays_running_until_release_limit_or_stop_and_stops_once() -> io::Result<()> {
        let hal = FakeHal::running();
        let (mut session, outcome) =
            WarmupSession::start_device(42, hal.clone(), FAST_TIMING, &|| Ok(()))?;
        assert_eq!(outcome, Outcome::Active);
        assert_eq!(hal.state.lock().unwrap().created, 1);
        assert_eq!(hal.state.lock().unwrap().started, 1);
        assert_eq!(hal.state.lock().unwrap().stopped, 0);
        assert_eq!(hal.state.lock().unwrap().destroyed, 0);

        session.stop_if_release_elapsed(Duration::from_millis(20));
        assert_eq!(hal.state.lock().unwrap().stopped, 0);

        session.stop_if_release_elapsed(FAST_TIMING.release_limit);
        session.stop();
        drop(session);

        hal.wait_destroyed(1);
        let state = hal.state.lock().unwrap();
        assert_eq!(state.stopped, 1);
        assert_eq!(state.destroyed, 1);
        Ok(())
    }

    #[test]
    fn start_failure_cleans_up_io_proc_and_degrades() -> io::Result<()> {
        let hal = FakeHal::running();
        hal.state.lock().unwrap().start_status = -1;
        let (session, outcome) =
            WarmupSession::start_device(42, hal.clone(), FAST_TIMING, &|| Ok(()))?;
        assert_eq!(outcome, Outcome::Failed);
        drop(session);
        hal.wait_destroyed(1);
        assert_eq!(hal.state.lock().unwrap().stopped, 1);
        Ok(())
    }

    #[test]
    fn output_stopping_by_itself_fails_and_cleans_up() -> io::Result<()> {
        let hal = FakeHal::default();
        let (session, outcome) =
            WarmupSession::start_device(42, hal.clone(), FAST_TIMING, &|| Ok(()))?;
        assert_eq!(outcome, Outcome::Failed);
        drop(session);
        hal.wait_destroyed(1);
        assert_eq!(hal.state.lock().unwrap().stopped, 1);
        Ok(())
    }

    #[test]
    fn slow_start_times_out_and_removes_proc_once_start_returns() -> io::Result<()> {
        let hal = FakeHal::running();
        let gate = Arc::new(Barrier::new(2));
        hal.state.lock().unwrap().start_gate = Some(Arc::clone(&gate));

        let (session, outcome) =
            WarmupSession::start_device(42, hal.clone(), FAST_TIMING, &|| Ok(()))?;
        assert_eq!(outcome, Outcome::Failed);
        drop(session);

        gate.wait();
        hal.wait_destroyed(1);
        assert_eq!(hal.state.lock().unwrap().stopped, 1);
        Ok(())
    }

    #[test]
    fn owner_cancellation_interrupts_warmup_and_cleans_up() {
        let hal = FakeHal::running();
        let cancelled = AtomicBool::new(false);
        let calls = AtomicBool::new(false);
        let result = WarmupSession::start_device(42, hal.clone(), FAST_TIMING, &|| {
            if calls.swap(true, Ordering::AcqRel) {
                cancelled.store(true, Ordering::Release);
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            Ok(())
        });
        assert!(result.is_err_and(|error| error.kind() == io::ErrorKind::BrokenPipe));
        assert!(cancelled.load(Ordering::Acquire));
        // If create_io_proc ran before cancellation, it must be destroyed cleanly.
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            let state = hal.state.lock().unwrap();
            if state.created == state.destroyed {
                return;
            }
            drop(state);
            std::thread::sleep(Duration::from_millis(2));
        }
        let state = hal.state.lock().unwrap();
        assert_eq!(state.created, state.destroyed);
    }
}
