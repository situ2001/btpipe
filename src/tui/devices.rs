use crate::bluetooth::{Device, DeviceInventory};
use ratatui::widgets::ListState;
use std::{
    io,
    sync::mpsc::{self, Receiver, SyncSender, TryRecvError},
    thread,
    time::{Duration, Instant},
};

pub(super) struct Devices {
    pub(super) entries: Vec<Device>,
    pub(super) error: Option<String>,
    pub(super) list: ListState,
    requests: SyncSender<()>,
    results: Receiver<io::Result<Vec<Device>>>,
    next_refresh: Option<Instant>,
}

impl Devices {
    pub(super) fn new() -> io::Result<Self> {
        let (requests, pending) = mpsc::sync_channel(1);
        let (updates, results) = mpsc::channel();
        thread::Builder::new()
            .name("btpipe-device-inventory".into())
            .spawn(move || {
                let mut inventory = DeviceInventory::default();
                while pending.recv().is_ok() {
                    if updates.send(inventory.refresh()).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            entries: Vec::new(),
            error: None,
            list: ListState::default(),
            requests,
            results,
            next_refresh: Some(Instant::now()),
        })
    }

    pub(super) fn refresh_now(&mut self) {
        self.next_refresh = Some(Instant::now());
    }

    pub(super) fn tick(
        &mut self,
        now: Instant,
        active_device: Option<&Device>,
        last_takeover: Option<&str>,
    ) {
        // Never wait on the Bluetooth manager or queue repeated refresh requests.
        if self.next_refresh.is_some_and(|at| now >= at) {
            let _ = self.requests.try_send(());
            self.next_refresh = None;
        }
        let result = match self.results.try_recv() {
            Ok(result) => {
                self.next_refresh = Some(now + Duration::from_secs(2));
                result
            }
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                Err(io::Error::other("Bluetooth device inventory stopped"))
            }
        };
        // Preserve the selection made while the query was in flight.
        let current = self.selected().map(Device::normalized_address);
        match result {
            Ok(mut entries) => {
                entries.sort_by_key(|device| !device.connected);
                self.entries = entries;
                self.error = None;
            }
            Err(error) => {
                self.entries.clear();
                self.error = Some(error.to_string());
            }
        }
        let selection = if let Some(device) = active_device {
            self.index_of(&device.normalized_address())
        } else {
            [current.as_deref(), last_takeover]
                .into_iter()
                .flatten()
                .find_map(|address| self.index_of(address))
                .or_else(|| (!self.entries.is_empty()).then_some(0))
        };
        self.list.select(selection);
    }

    fn index_of(&self, address: &str) -> Option<usize> {
        self.entries
            .iter()
            .position(|device| device.normalized_address() == address)
    }

    pub(super) fn selected(&self) -> Option<&Device> {
        self.list
            .selected()
            .and_then(|index| self.entries.get(index))
    }

    pub(super) fn move_selection(&mut self, direction: isize) {
        if let Some(index) = self.list.selected() {
            let next = index
                .saturating_add_signed(direction)
                .min(self.entries.len() - 1);
            self.list.select(Some(next));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_inventory_does_not_block_or_override_a_new_selection() {
        let (requests, pending) = mpsc::sync_channel(1);
        let (updates, results) = mpsc::channel();
        let device = |address: &str| Device {
            address: address.to_owned(),
            name: String::new(),
            connected: false,
        };
        let now = Instant::now();
        let mut devices = Devices {
            entries: vec![device("aa"), device("bb")],
            error: None,
            list: ListState::default().with_selected(Some(0)),
            requests,
            results,
            next_refresh: Some(now),
        };
        devices.tick(now, None, None);
        assert!(pending.try_recv().is_ok());
        devices.move_selection(1);
        devices.tick(now + Duration::from_secs(3), None, None);
        assert!(pending.try_recv().is_err());
        assert!(updates.send(Ok(vec![device("bb"), device("aa")])).is_ok());
        devices.tick(now + Duration::from_secs(4), None, None);
        assert_eq!(devices.list.selected(), Some(0));
    }
}
