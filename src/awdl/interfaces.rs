use rustix::net::{AddressFamily, SocketType, socket};
use std::{
    ffi::CStr,
    io,
    os::fd::{AsRawFd, OwnedFd},
};

pub(super) trait InterfaceOps {
    fn index(&self, name: &CStr) -> io::Result<u32>;
    fn is_up(&self, name: &CStr) -> io::Result<bool>;
    fn set_up(&self, name: &CStr, up: bool) -> io::Result<()>;
}

struct ManagedInterface {
    name: &'static CStr,
    restore_always_up: bool,
}

const MANAGED: [ManagedInterface; 2] = [
    ManagedInterface {
        name: c"awdl0",
        restore_always_up: true,
    },
    ManagedInterface {
        name: c"nan0",
        restore_always_up: false,
    },
];

pub(super) struct Interfaces<Ops: InterfaceOps> {
    ops: Ops,
    was_up: Option<[bool; MANAGED.len()]>,
}

impl<Ops: InterfaceOps> Interfaces<Ops> {
    pub(super) fn new(ops: Ops) -> Self {
        Self { ops, was_up: None }
    }

    pub(super) fn suppress(&mut self) {
        // Read both flags before changing either interface.
        self.was_up = Some(MANAGED.map(|interface| {
            self.ops.is_up(interface.name).unwrap_or_else(|error| {
                tracing::warn!(name = ?interface.name, %error, "Could not read interface flags");
                false
            })
        }));
        self.recheck();
    }

    pub(super) fn restore(&mut self) {
        let Some(snapshot) = self.was_up.take() else {
            return;
        };
        for (interface, was_up) in MANAGED.into_iter().zip(snapshot) {
            if interface.restore_always_up || was_up {
                self.set_up(interface.name, true);
            }
        }
    }

    pub(super) fn recheck(&self) {
        if self.was_up.is_some() {
            for interface in MANAGED {
                self.set_up(interface.name, false);
            }
        }
    }

    pub(super) fn route_message(&self, bytes: &[u8]) {
        if self.was_up.is_none() {
            return;
        }
        let Some(index) = up_interface_index(bytes) else {
            return;
        };
        for interface in MANAGED {
            if self
                .ops
                .index(interface.name)
                .is_ok_and(|current| current == index)
            {
                self.set_up(interface.name, false);
                break;
            }
        }
    }

    fn set_up(&self, name: &CStr, up: bool) {
        if let Err(error) = self.ops.set_up(name, up) {
            tracing::warn!(?name, up, %error, "Could not change interface flags");
        }
    }
}

impl<Ops: InterfaceOps> Drop for Interfaces<Ops> {
    fn drop(&mut self) {
        self.restore();
    }
}

fn up_interface_index(bytes: &[u8]) -> Option<u32> {
    let header = bytes.first_chunk::<{ size_of::<libc::if_msghdr>() }>()?;
    // SAFETY: The slice contains a complete Darwin if_msghdr. Its fields are
    // integers and the route socket imposes no alignment on our byte buffer.
    let info = unsafe { header.as_ptr().cast::<libc::if_msghdr>().read_unaligned() };
    (usize::from(info.ifm_msglen) == bytes.len()
        && i32::from(info.ifm_version) == libc::RTM_VERSION
        && i32::from(info.ifm_type) == libc::RTM_IFINFO
        && info.ifm_flags & libc::IFF_UP != 0)
        .then_some(u32::from(info.ifm_index))
}

pub(super) struct SystemInterfaces(OwnedFd);

impl SystemInterfaces {
    pub(super) fn new() -> io::Result<Self> {
        Ok(Self(socket(AddressFamily::INET, SocketType::DGRAM, None)?))
    }

    fn read_flags(&self, name: &CStr) -> io::Result<(libc::ifreq, libc::c_short)> {
        let mut request = libc::ifreq::default();
        for (slot, byte) in request.ifr_name.iter_mut().zip(name.to_bytes_with_nul()) {
            *slot = *byte as libc::c_char;
        }
        // SAFETY: The datagram socket is live and the named ifreq is writable.
        if unsafe { libc::ioctl(self.0.as_raw_fd(), libc::SIOCGIFFLAGS, &raw mut request) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: SIOCGIFFLAGS just populated the flags member of this union.
        let flags = unsafe { request.ifr_ifru.ifru_flags };
        Ok((request, flags))
    }
}

impl InterfaceOps for SystemInterfaces {
    fn index(&self, name: &CStr) -> io::Result<u32> {
        // SAFETY: The interface name is NUL-terminated and live for this call.
        match unsafe { libc::if_nametoindex(name.as_ptr()) } {
            0 => Err(io::Error::last_os_error()),
            index => Ok(index),
        }
    }

    fn is_up(&self, name: &CStr) -> io::Result<bool> {
        let (_, flags) = self.read_flags(name)?;
        Ok(i32::from(flags) & libc::IFF_UP != 0)
    }

    fn set_up(&self, name: &CStr, up: bool) -> io::Result<()> {
        let (mut request, flags) = self.read_flags(name)?;
        let mask = libc::IFF_UP as libc::c_short;
        let updated = if up { flags | mask } else { flags & !mask };
        if flags == updated {
            return Ok(());
        }
        request.ifr_ifru.ifru_flags = updated;
        // SAFETY: SIOCSIFFLAGS takes the named ifreq with the flags member set.
        if unsafe { libc::ioctl(self.0.as_raw_fd(), libc::SIOCSIFFLAGS, &raw mut request) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[derive(Default)]
    struct Mock {
        awdl: Cell<bool>,
        nan: Cell<bool>,
    }

    impl Mock {
        fn interface(&self, name: &CStr) -> (u32, &Cell<bool>) {
            match name.to_bytes() {
                b"awdl0" => (7, &self.awdl),
                b"nan0" => (9, &self.nan),
                _ => panic!("Unexpected interface {name:?}"),
            }
        }

        fn flags(&self) -> [bool; 2] {
            [self.awdl.get(), self.nan.get()]
        }
    }

    impl InterfaceOps for &Mock {
        fn index(&self, name: &CStr) -> io::Result<u32> {
            Ok(self.interface(name).0)
        }

        fn is_up(&self, name: &CStr) -> io::Result<bool> {
            Ok(self.interface(name).1.get())
        }

        fn set_up(&self, name: &CStr, up: bool) -> io::Result<()> {
            self.interface(name).1.set(up);
            Ok(())
        }
    }

    #[test]
    fn awdl_always_recovers_and_nan_uses_the_snapshot_for_each_session() {
        let mock = Mock::default();
        let mut interfaces = Interfaces::new(&mock);
        interfaces.suppress();
        mock.nan.set(true);
        interfaces.recheck();
        assert_eq!(mock.flags(), [false, false]);
        interfaces.restore();
        assert_eq!(mock.flags(), [true, false]);

        mock.nan.set(true);
        interfaces.suppress();
        assert_eq!(mock.flags(), [false, false]);
        drop(interfaces);
        assert_eq!(mock.flags(), [true, true]);
    }

    #[test]
    fn route_events_only_clear_the_reported_up_interface_during_suppression() {
        let mock = Mock::default();
        let mut interfaces = Interfaces::new(&mock);
        interfaces.suppress();
        mock.awdl.set(true);
        mock.nan.set(true);

        // Darwin if_msghdr with an offset to exercise unaligned reads.
        const HEADER: usize = size_of::<libc::if_msghdr>();
        let mut buffer = [0; HEADER + 1];
        let message = &mut buffer[1..];
        message[..2].copy_from_slice(&(HEADER as u16).to_ne_bytes());
        message[2] = libc::RTM_VERSION as u8;
        message[3] = libc::RTM_IFINFO as u8;
        message[12..14].copy_from_slice(&7_u16.to_ne_bytes());
        interfaces.route_message(message);
        assert_eq!(mock.flags(), [true, true]);

        message[8..12].copy_from_slice(&(libc::IFF_UP | libc::IFF_RUNNING).to_ne_bytes());
        interfaces.route_message(&message[..HEADER - 1]);
        message[3] = libc::RTM_NEWADDR as u8;
        interfaces.route_message(message);
        message[3] = libc::RTM_IFINFO as u8;
        message[12..14].copy_from_slice(&8_u16.to_ne_bytes());
        interfaces.route_message(message);
        assert_eq!(mock.flags(), [true, true]);

        message[12..14].copy_from_slice(&7_u16.to_ne_bytes());
        interfaces.route_message(message);
        assert_eq!(mock.flags(), [false, true]);
        message[12..14].copy_from_slice(&9_u16.to_ne_bytes());
        interfaces.route_message(message);
        assert_eq!(mock.flags(), [false, false]);

        interfaces.restore();
        assert_eq!(mock.flags(), [true, false]);
        mock.nan.set(true);
        interfaces.route_message(message);
        interfaces.recheck();
        assert_eq!(mock.flags(), [true, true]);
    }
}
