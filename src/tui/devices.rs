use crate::bluetooth::{self, Device};
use ratatui::widgets::ListState;

#[derive(Default)]
pub(super) struct Devices {
    pub(super) entries: Vec<Device>,
    pub(super) error: Option<String>,
    pub(super) list: ListState,
}

impl Devices {
    pub(super) fn refresh(&mut self, active_device: Option<&Device>, last_takeover: Option<&str>) {
        let current = self.selected().map(Device::normalized_address);
        match bluetooth::device_inventory() {
            Ok(entries) => {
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
