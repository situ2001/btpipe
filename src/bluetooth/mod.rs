pub(crate) mod avdtp;
pub(crate) mod avrcp;
mod classic;
mod errors;

pub(crate) use errors::transport_failed;

pub(crate) use classic::{DeviceInventory, run_channel_owner};
use std::{ffi::CString, io, time::Duration};

pub(crate) const WORKER_GROUP: &str = "BTPIPE_TUI_WORKER_GROUP";
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub(crate) struct Device {
    pub address: String,
    pub name: String,
    pub connected: bool,
}

impl Device {
    pub(crate) fn classic_address(&self) -> io::Result<CString> {
        CString::new(self.normalized_address()).map_err(io::Error::other)
    }

    pub(crate) fn normalized_address(&self) -> String {
        self.address.replace('-', ":").to_ascii_lowercase()
    }
}

fn device_address(address: &str) -> String {
    address.replace(':', "-").to_ascii_lowercase()
}

pub(crate) fn paired_devices() -> io::Result<Vec<Device>> {
    DeviceInventory::default().refresh()
}

pub(crate) fn paired_device(query: &str) -> io::Result<Device> {
    let address = device_address(query);
    let mut matches = paired_devices()?.into_iter().filter(|device| {
        device.address.eq_ignore_ascii_case(&address) || device.name.eq_ignore_ascii_case(query)
    });
    let device = matches.next().ok_or_else(|| {
        io::Error::other(format!(
            "no paired device matches {query:?}; run btpipe list"
        ))
    })?;
    if matches.next().is_some() {
        return Err(io::Error::other(
            "multiple devices match; use the Bluetooth address",
        ));
    }
    Ok(device)
}
