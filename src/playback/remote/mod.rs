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
    sync::mpsc::{self, Receiver, Sender},
    thread::{self, JoinHandle},
    time::Instant,
};
use tracing::warn;

pub(super) struct RemoteControl {
    stop: UnixStream,
    worker: Option<JoinHandle<()>>,
}

impl RemoteControl {
    pub(super) fn start(
        device: &Device,
        sync_hal_volume: bool,
    ) -> io::Result<(Self, Receiver<VolumeState>)> {
        let address = device.classic_address()?;
        let (events, stop) = UnixStream::pair()?;
        stop.set_nonblocking(true)?;
        let notifier = stop.try_clone()?;
        let (state_tx, state_rx) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("avrcp-control".into())
            .spawn(move || {
                let run = || {
                    let channel = ControlChannel::open(&address)?;
                    let hal = if sync_hal_volume {
                        Some(HalVolume::open(notifier)?)
                    } else {
                        drop(notifier);
                        None
                    };
                    run(channel, &events, hal, &state_tx)
                };
                if let Err(error) = run() {
                    if sync_hal_volume {
                        let _ = state_tx.send(VolumeState::Software);
                        stream_wake::notify();
                    }
                    warn!(%error, "Bluetooth AVRCP worker ended");
                }
            })?;
        Ok((
            Self {
                stop,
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
        let _ = self.stop.shutdown(Shutdown::Write);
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

fn run(
    mut channel: ControlChannel,
    mut events: &UnixStream,
    hal: Option<HalVolume>,
    state_tx: &Sender<VolumeState>,
) -> io::Result<()> {
    let mut volume = hal
        .map(|hal| {
            let mut hardware = HardwareVolume {
                hal,
                state_tx,
                last_level: None,
            };
            let sync = VolumeSession::start(&mut hardware.peer(&channel))?;
            Ok::<_, io::Error>((sync, hardware))
        })
        .transpose()?;
    loop {
        let timeout = volume
            .as_ref()
            .and_then(|(sync, _)| sync.deadline())
            .map_or(-1, |deadline| {
                deadline
                    .saturating_duration_since(Instant::now())
                    .as_nanos()
                    .div_ceil(1_000_000) as c_int
            });
        let (local_ready, avrcp_ready) = poll_pair(events, &channel, timeout)?;
        if local_ready {
            let mut wakeups = [0; 256];
            if events.read(&mut wakeups)? == 0 {
                return Ok(());
            }
            if let Some((sync, hardware)) = &mut volume {
                sync.local_changed(&mut hardware.peer(&channel))?;
            }
        }
        if avrcp_ready {
            channel.read()?;
            while let Some(event) = channel.next_event()? {
                match event {
                    AvrcpEvent::Volume(label, reply) => {
                        if let Some((sync, hardware)) = &mut volume
                            && let Err(error) =
                                sync.handle_reply(&mut hardware.peer(&channel), label, reply)
                        {
                            if error.kind() != io::ErrorKind::Unsupported {
                                return Err(error);
                            }
                            let _ = state_tx.send(VolumeState::Software);
                            stream_wake::notify();
                            volume = None;
                            break;
                        }
                    }
                    AvrcpEvent::MediaKey(key) => media_keys::dispatch(key),
                }
            }
        }
        if let Some((sync, _)) = &volume {
            sync.check_deadline(Instant::now())?;
        }
    }
}

fn poll_pair(
    events: &UnixStream,
    channel: &ControlChannel,
    timeout: c_int,
) -> io::Result<(bool, bool)> {
    loop {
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
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        return Ok((descriptors[0].revents != 0, descriptors[1].revents != 0));
    }
}
