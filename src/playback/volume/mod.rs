mod media_keys;
mod sync;

use self::sync::{VolumeIo, VolumeSession};
use super::VolumeState;
use crate::{
    audio::hal::HalVolume,
    bluetooth::{
        Device,
        avrcp::{AvrcpEvent, VolumeChannel, VolumeCommand},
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

pub(super) struct VolumeSync {
    stop: UnixStream,
    worker: Option<JoinHandle<()>>,
}

impl VolumeSync {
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
                    let channel = VolumeChannel::open(&address)?;
                    if !sync_hal_volume {
                        return run_media_only(channel, &events);
                    }
                    let hal = HalVolume::open(notifier)?;
                    Worker {
                        hal,
                        channel,
                        state_tx: state_tx.clone(),
                        last_level: None,
                    }
                    .run(&events)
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

impl Drop for VolumeSync {
    fn drop(&mut self) {
        // A write shutdown wakes the receiver even while the property listener
        // owns a duplicate of this endpoint.
        let _ = self.stop.shutdown(Shutdown::Write);
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            warn!("Bluetooth volume worker panicked");
        }
    }
}

struct Worker {
    hal: HalVolume,
    channel: VolumeChannel,
    state_tx: Sender<VolumeState>,
    last_level: Option<u8>,
}

impl VolumeIo for Worker {
    fn scalar(&self) -> io::Result<f32> {
        self.hal.scalar()
    }

    fn commit(&mut self, expected: f32, level: u8) -> io::Result<bool> {
        let committed = self.hal.commit(expected, level)?;
        if committed && self.last_level != Some(level) {
            self.last_level = Some(level);
            let _ = self.state_tx.send(VolumeState::Hardware { level });
            stream_wake::notify();
        }
        Ok(committed)
    }

    fn send(&mut self, label: u8, command: VolumeCommand) -> io::Result<Instant> {
        self.channel.send(label, command)?;
        Ok(Instant::now())
    }
}

impl Worker {
    fn run(mut self, mut events: &UnixStream) -> io::Result<()> {
        let mut sync = VolumeSession::start(&mut self)?;
        loop {
            let timeout = sync.deadline().map_or(-1, |deadline| {
                deadline
                    .saturating_duration_since(Instant::now())
                    .as_nanos()
                    .div_ceil(1_000_000) as c_int
            });
            let (local_ready, avrcp_ready) = poll_pair(events, &self.channel, timeout)?;
            if local_ready {
                let mut wakeups = [0; 256];
                if events.read(&mut wakeups)? == 0 {
                    return Ok(());
                }
                sync.local_changed(&mut self)?;
            }
            if avrcp_ready {
                self.channel.read()?;
                while let Some(event) = self.channel.next_event()? {
                    match event {
                        AvrcpEvent::Volume(label, reply) => {
                            if let Err(error) = sync.handle_reply(&mut self, label, reply) {
                                if error.kind() == io::ErrorKind::Unsupported {
                                    // Keep serving AVRCP media keys even if absolute volume is rejected.
                                    let _ = self.state_tx.send(VolumeState::Software);
                                    stream_wake::notify();
                                    drop(self.hal);
                                    return run_media_only(self.channel, events);
                                }
                                return Err(error);
                            }
                        }
                        AvrcpEvent::MediaKey(key) => media_keys::dispatch(key),
                    }
                }
            }
            sync.check_deadline(Instant::now())?;
        }
    }
}

fn run_media_only(mut channel: VolumeChannel, mut events: &UnixStream) -> io::Result<()> {
    loop {
        let (local_ready, avrcp_ready) = poll_pair(events, &channel, -1)?;
        if local_ready {
            let mut wakeups = [0; 256];
            if events.read(&mut wakeups)? == 0 {
                return Ok(());
            }
        }
        if avrcp_ready {
            channel.read()?;
            while let Some(event) = channel.next_event()? {
                if let AvrcpEvent::MediaKey(key) = event {
                    media_keys::dispatch(key);
                }
            }
        }
    }
}

fn poll_pair(
    events: &UnixStream,
    channel: &VolumeChannel,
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
