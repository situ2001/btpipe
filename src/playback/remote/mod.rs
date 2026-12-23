mod media_keys;
mod sync;

use self::sync::{VolumeIo, VolumeSession};
use super::VolumeState;
use crate::{
    audio::hal::HalVolume,
    bluetooth::{
        Device,
        avrcp::{AvrcpEvent, ControlChannel, VolumeCommand},
    },
    stream_wake,
};
use std::{
    ffi::c_int,
    io::{self, Read},
    net::Shutdown,
    os::{fd::AsRawFd, unix::net::UnixStream},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread::{self, JoinHandle},
    time::Instant,
};
use tracing::warn;

pub(super) struct RemoteControl {
    wake: UnixStream,
    stopping: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl RemoteControl {
    pub(super) fn start(
        device: &Device,
        sync_hal_volume: bool,
    ) -> io::Result<(Self, Receiver<VolumeState>)> {
        let address = device.classic_address()?;
        let (events, wake) = UnixStream::pair()?;
        events.set_nonblocking(true)?;
        wake.set_nonblocking(true)?;
        let notifier = sync_hal_volume.then(|| wake.try_clone()).transpose()?;
        let stopping = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stopping);
        let (state_tx, state_rx) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("avrcp-control".into())
            .spawn(move || {
                let result = ControlChannel::open(&address, Arc::clone(&worker_stop))
                    .and_then(|channel| run(channel, &events, notifier, &state_tx, &worker_stop));
                if let Err(error) = result
                    && !worker_stop.load(Ordering::Acquire)
                    && !stream_wake::stopping()
                {
                    if sync_hal_volume {
                        software_volume(&state_tx);
                    }
                    warn!(%error, "Bluetooth AVRCP worker ended");
                }
            })?;
        Ok((
            Self {
                wake,
                stopping,
                worker: Some(worker),
            },
            state_rx,
        ))
    }
}

impl Drop for RemoteControl {
    fn drop(&mut self) {
        // A write shutdown wakes the receiver even while the property listener
        // owns a duplicate of this endpoint.
        self.stopping.store(true, Ordering::Release);
        let _ = self.wake.shutdown(Shutdown::Write);
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            warn!("Bluetooth AVRCP worker panicked");
        }
    }
}

struct HardwareVolume<'a> {
    hal: HalVolume,
    state_tx: &'a Sender<VolumeState>,
    last_level: Option<u8>,
}

impl<'state> HardwareVolume<'state> {
    fn peer<'a>(&'a mut self, channel: &'a ControlChannel) -> VolumePeer<'a, 'state> {
        VolumePeer {
            hardware: self,
            channel,
        }
    }
}

struct VolumePeer<'a, 'state> {
    hardware: &'a mut HardwareVolume<'state>,
    channel: &'a ControlChannel,
}

impl VolumeIo for VolumePeer<'_, '_> {
    fn scalar(&self) -> io::Result<f32> {
        self.hardware.hal.scalar()
    }

    fn commit(&mut self, expected: f32, level: u8) -> io::Result<bool> {
        let committed = self.hardware.hal.commit(expected, level)?;
        if committed && self.hardware.last_level != Some(level) {
            self.hardware.last_level = Some(level);
            let _ = self.hardware.state_tx.send(VolumeState::Hardware { level });
            stream_wake::notify();
        }
        Ok(committed)
    }

    fn send(&mut self, label: u8, command: VolumeCommand) -> io::Result<Instant> {
        self.channel.send(label, command)?;
        Ok(Instant::now())
    }
}

fn software_volume(state_tx: &Sender<VolumeState>) {
    let _ = state_tx.send(VolumeState::Software);
    stream_wake::notify();
}

struct VolumeSync<'a> {
    session: VolumeSession,
    hardware: HardwareVolume<'a>,
}

impl<'a> VolumeSync<'a> {
    fn start(
        channel: &ControlChannel,
        notifier: UnixStream,
        state_tx: &'a Sender<VolumeState>,
    ) -> io::Result<Self> {
        let mut hardware = HardwareVolume {
            hal: HalVolume::open(notifier)?,
            state_tx,
            last_level: None,
        };
        let session = VolumeSession::start(&mut hardware.peer(channel))?;
        Ok(Self { session, hardware })
    }
}

// Volume is optional. Drop its HAL listener and lease without closing the
// AVCTP channel or discarding media keys already buffered by ControlChannel.
fn update_volume(
    volume: &mut Option<VolumeSync<'_>>,
    update: impl FnOnce(&mut VolumeSession, &mut HardwareVolume<'_>) -> io::Result<()>,
) {
    let Some(sync) = volume else { return };
    if let Err(error) = update(&mut sync.session, &mut sync.hardware) {
        warn!(%error, "Bluetooth volume sync disabled");
        software_volume(sync.hardware.state_tx);
        *volume = None;
    }
}

fn run(
    mut channel: ControlChannel,
    mut events: &UnixStream,
    notifier: Option<UnixStream>,
    state_tx: &Sender<VolumeState>,
    stopping: &AtomicBool,
) -> io::Result<()> {
    let stopped = || stopping.load(Ordering::Acquire) || stream_wake::stopping();
    if stopped() {
        return Ok(());
    }
    let mut volume = notifier.and_then(|notifier| {
        VolumeSync::start(&channel, notifier, state_tx)
            .inspect_err(|error| {
                warn!(%error, "Bluetooth volume sync unavailable");
                software_volume(state_tx);
            })
            .ok()
    });
    while !stopped() {
        let timeout = volume
            .as_ref()
            .and_then(|sync| sync.session.deadline())
            .map_or(-1, |deadline| {
                deadline
                    .saturating_duration_since(Instant::now())
                    .as_nanos()
                    .div_ceil(1_000_000) as c_int
            });
        let (local_ready, avrcp_ready) = match poll_pair(events, &channel, timeout) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if stopped() {
            break;
        }
        if local_ready {
            let mut wakeups = [0; 256];
            match events.read(&mut wakeups) {
                Ok(0) => break,
                Ok(_) if !stopped() => update_volume(&mut volume, |sync, hardware| {
                    sync.local_changed(&mut hardware.peer(&channel))
                }),
                Ok(_) => break,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }
        }
        if avrcp_ready {
            channel.read()?;
            while !stopped()
                && let Some(event) = channel.next_event()?
            {
                match event {
                    AvrcpEvent::Volume(label, reply) => {
                        update_volume(&mut volume, |sync, hardware| {
                            sync.handle_reply(&mut hardware.peer(&channel), label, reply)
                        });
                    }
                    AvrcpEvent::MediaKey(key) => media_keys::dispatch(key),
                }
            }
        }
        update_volume(&mut volume, |sync, _| sync.check_deadline(Instant::now()));
    }
    Ok(())
}

fn poll_pair(
    events: &UnixStream,
    channel: &ControlChannel,
    timeout: c_int,
) -> io::Result<(bool, bool)> {
    let mut descriptors = [
        libc::pollfd {
            fd: events.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: channel.fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    // SAFETY: The descriptor array is writable and both sockets stay live during poll.
    let ready = unsafe {
        libc::poll(
            descriptors.as_mut_ptr(),
            descriptors.len() as libc::nfds_t,
            timeout,
        )
    };
    if ready < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((descriptors[0].revents != 0, descriptors[1].revents != 0))
}
