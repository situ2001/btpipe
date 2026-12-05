pub(crate) mod avdtp;
pub(crate) mod avrcp;
pub(crate) mod classic_xpc;
mod public;

pub(crate) use self::public::{device_inventory, paired_devices};
use std::{ffi::CString, io, time::Duration};

pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub struct Device {
    pub address: String,
    pub name: String,
    pub paired: bool,
    pub connected: bool,
}

impl Device {
    pub fn classic_address(&self) -> io::Result<CString> {
        CString::new(self.normalized_address()).map_err(io::Error::other)
    }

    pub(crate) fn normalized_address(&self) -> String {
        self.address.replace('-', ":").to_ascii_lowercase()
    }
}

pub fn paired_device(query: &str) -> io::Result<Device> {
    let address = query.replace(':', "-");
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

#[derive(Clone, Copy, Debug)]
pub enum Backend {
    Public,
    ClassicXpc { takeover: bool },
}

enum Handle {
    Public(public::PublicChannel),
    ClassicXpc(classic_xpc::Channel),
}

pub struct Channel {
    handle: Handle,
    pub outgoing_mtu: u16,
}

impl Channel {
    pub fn avdtp(device: &Device, signaling: bool, backend: Backend) -> io::Result<Self> {
        const AVDTP_PSM: u16 = 0x0019;
        const LINK_WAIT: Duration = Duration::from_secs(20);
        let kind = if signaling { "signaling" } else { "media" };
        let (handle, outgoing_mtu) = match backend {
            Backend::Public => {
                public::PublicChannel::open(&device.address, AVDTP_PSM, signaling, LINK_WAIT)
                    .map(|(channel, mtu)| (Handle::Public(channel), mtu))
            }
            Backend::ClassicXpc { takeover } => {
                let classic_address = device.classic_address()?;
                let role = if signaling {
                    classic_xpc::Role::Signaling { takeover }
                } else {
                    classic_xpc::Role::Media
                };
                classic_xpc::Channel::open(&classic_address, AVDTP_PSM, role, LINK_WAIT)
                    .map(|(channel, mtu)| (Handle::ClassicXpc(channel), mtu))
            }
        }
        .map_err(|error| {
            io::Error::new(error.kind(), format!("open AVDTP {kind} channel: {error}"))
        })?;
        Ok(Self {
            handle,
            outgoing_mtu,
        })
    }

    pub fn backend(&self) -> Backend {
        match self.handle {
            Handle::Public(_) => Backend::Public,
            Handle::ClassicXpc(_) => Backend::ClassicXpc { takeover: false },
        }
    }

    pub fn send(&self, packet: &[u8]) -> io::Result<()> {
        let length = self.packet_length(packet)?;
        match &self.handle {
            Handle::Public(channel) => channel.send(packet, length),
            Handle::ClassicXpc(channel) => channel.send(packet),
        }
    }

    pub fn try_send_signaling(&self, packet: &[u8]) -> io::Result<bool> {
        self.packet_length(packet)?;
        let Handle::ClassicXpc(channel) = &self.handle else {
            unreachable!("only Classic XPC uses nonblocking signaling");
        };
        channel.try_send_signaling(packet)
    }

    pub fn xpc(&self) -> &classic_xpc::Channel {
        let Handle::ClassicXpc(channel) = &self.handle else {
            unreachable!("only the Classic XPC playback pump uses socket readiness");
        };
        channel
    }

    fn packet_length(&self, packet: &[u8]) -> io::Result<u16> {
        u16::try_from(packet.len())
            .ok()
            .filter(|length| *length <= self.outgoing_mtu)
            .ok_or_else(|| io::Error::other("packet exceeds outgoing L2CAP MTU"))
    }

    pub fn receive(&mut self, buffer: &mut [u8], timeout: Duration) -> io::Result<Option<usize>> {
        match &mut self.handle {
            Handle::Public(channel) => channel.receive(buffer, timeout),
            Handle::ClassicXpc(channel) => channel.receive(buffer, timeout),
        }
    }
}
