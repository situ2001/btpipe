#![expect(
    non_snake_case,
    reason = "IOBluetooth delegate methods use their binding names"
)]

use super::Device;
use objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send,
    rc::{Retained, autoreleasepool},
    runtime::{NSObject, NSObjectProtocol},
    sel,
};
use objc2_foundation::NSString;
use objc2_io_bluetooth::{
    BluetoothHCIPowerState, IOBluetoothDevice, IOBluetoothHostController, IOBluetoothL2CAPChannel,
    IOBluetoothL2CAPChannelDelegate, kIOBluetoothConnectionAlreadyExists,
};
use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    collections::VecDeque,
    ffi::c_void,
    io, slice,
    time::{Duration, Instant},
};

#[link(name = "CoreBluetooth", kind = "framework")]
unsafe extern "C" {}

pub(crate) fn paired_devices() -> io::Result<Vec<Device>> {
    devices(false)
}

pub(crate) fn device_inventory() -> io::Result<Vec<Device>> {
    devices(true)
}

fn devices(include_connected: bool) -> io::Result<Vec<Device>> {
    autoreleasepool(|_| {
        // SAFETY: +[CBManager authorization] returns CBManagerAuthorization (NSInteger).
        let authorization: isize = unsafe { msg_send![objc2::class!(CBManager), authorization] };
        if matches!(authorization, 1 | 2) {
            // Restricted or Denied
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Allow Bluetooth access in System Settings → Privacy & Security",
            ));
        }
        let controller_error = || {
            io::Error::new(
                io::ErrorKind::NotConnected,
                "IOBluetooth did not expose a Bluetooth controller",
            )
        };
        // SAFETY: The CLI calls IOBluetooth on the main thread. These queries
        // neither retain Rust data nor change the controller or paired devices.
        unsafe {
            let controller =
                IOBluetoothHostController::defaultController().ok_or_else(controller_error)?;
            if controller
                .addressAsString()
                .is_none_or(|address| address.is_empty())
            {
                return Err(controller_error());
            }
            // The SDK enum is unsigned, but the runtime can encode this selector as signed.
            let power_state = if controller
                .class()
                .verify_sel::<(), i32>(sel!(powerState))
                .is_ok()
            {
                let state: i32 = msg_send![&*controller, powerState];
                BluetoothHCIPowerState(state.cast_unsigned())
            } else {
                controller.powerState()
            };
            if power_state == BluetoothHCIPowerState::OFF {
                return Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "Bluetooth is powered off",
                ));
            }

            let mut inventory: Vec<_> = IOBluetoothDevice::pairedDevices()
                .into_iter()
                .flat_map(|devices| devices.cast_unchecked::<IOBluetoothDevice>().to_vec())
                .filter_map(|device| describe_device(&device, true))
                .collect();
            if include_connected {
                let mut known: HashSet<_> =
                    inventory.iter().map(Device::normalized_address).collect();
                if let Some(recent) = IOBluetoothDevice::recentDevices(0) {
                    let recent = recent.cast_unchecked::<IOBluetoothDevice>();
                    inventory.extend(recent.to_vec().into_iter().filter_map(|device| {
                        let entry = describe_device(&device, device.isPaired())?;
                        (entry.connected && known.insert(entry.normalized_address()))
                            .then_some(entry)
                    }));
                }
                inventory.sort_by_key(|device| !device.connected);
            }
            Ok(inventory)
        }
    })
}

unsafe fn describe_device(device: &IOBluetoothDevice, paired: bool) -> Option<Device> {
    // SAFETY: The caller retains the device and runs on the IOBluetooth main thread.
    let (address, name, connected): (_, Option<Retained<NSString>>, _) = unsafe {
        // A device name can be absent even though its generated binding is non-null.
        (
            device.addressString()?,
            msg_send![device, name],
            device.isConnected(),
        )
    };
    Some(Device {
        address: address.to_string(),
        name: name.map_or_else(String::new, |name| name.to_string()),
        paired,
        connected,
    })
}

define_class!(
    // SAFETY: The target and its completion callback run on the main thread.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Cell<Option<i32>>]
    struct ConnectionTarget;

    impl ConnectionTarget {
        // SAFETY: Matches IOBluetoothDeviceAsyncCallbacks' completion selector and ABI.
        #[unsafe(method(connectionComplete:status:))]
        fn connectionComplete_status(&self, _: Option<&IOBluetoothDevice>, status: i32) {
            self.ivars().set(Some(status));
        }
    }
);

pub(super) fn connect_paired_device(address: &str) -> io::Result<()> {
    // Only one baseband request runs at a time. Keep the target alive if a
    // stop signal interrupts the wait before IOBluetooth delivers completion.
    thread_local! {
        static TARGET: Retained<ConnectionTarget> = {
            let thread = MainThreadMarker::new()
                .unwrap_or_else(|| panic!("IOBluetooth requires the main thread"));
            let allocated = ConnectionTarget::alloc(thread).set_ivars(Cell::new(None));
            // SAFETY: The newly allocated target has initialized Rust ivars.
            unsafe { msg_send![super(allocated), init] }
        };
    }
    autoreleasepool(|_| {
        TARGET.with(|target| {
            let device = paired_io_device(address)?;
            target.ivars().set(None);
            // SAFETY: The main-thread target implements connectionComplete:status:.
            let status = unsafe { device.openConnection_(Some(target)) };
            if status as u32 == kIOBluetoothConnectionAlreadyExists {
                return Ok(());
            }
            check_status("connect paired Bluetooth device", status)?;
            loop {
                crate::stream_wake::check_stop()?;
                if let Some(status) = target.ivars().get() {
                    return check_status("connect paired Bluetooth device", status);
                }
                crate::run_loop::wait_until(
                    Instant::now() + crate::stream_wake::STOP_CHECK_INTERVAL,
                );
            }
        })
    })
}

fn paired_io_device(address: &str) -> io::Result<Retained<IOBluetoothDevice>> {
    let address = NSString::from_str(address);
    // SAFETY: The address is a live NSString and IOBluetooth runs on the main thread.
    unsafe {
        IOBluetoothDevice::deviceWithAddressString(Some(&address))
            .filter(|device| device.isPaired())
    }
    .ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "Bluetooth device is no longer paired",
        )
    })
}

struct ChannelState {
    channel: RefCell<Option<Retained<IOBluetoothL2CAPChannel>>>,
    open_status: Cell<Option<i32>>,
    closed: Cell<bool>,
    incoming: Option<RefCell<VecDeque<Vec<u8>>>>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements. The delegate is
    // registered on and receives callbacks through the main run loop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = ChannelState]
    struct ChannelDelegate;

    unsafe impl NSObjectProtocol for ChannelDelegate {}

    // SAFETY: These methods match the IOBluetooth delegate selectors and ABI.
    unsafe impl IOBluetoothL2CAPChannelDelegate for ChannelDelegate {
        #[unsafe(method(l2capChannelOpenComplete:status:))]
        fn l2capChannelOpenComplete_status(
            &self,
            channel: Option<&IOBluetoothL2CAPChannel>,
            status: i32,
        ) {
            if let Some(channel) = channel {
                self.ivars().channel.replace(Some(channel.retain()));
            }
            self.ivars().open_status.set(Some(status));
        }

        #[unsafe(method(l2capChannelData:data:length:))]
        unsafe fn l2capChannelData_data_length(
            &self,
            _: Option<&IOBluetoothL2CAPChannel>,
            data: *mut c_void,
            length: usize,
        ) {
            if let Some(incoming) = &self.ivars().incoming {
                let packet = if length == 0 {
                    Vec::new()
                } else {
                    // SAFETY: IOBluetooth supplies length readable bytes for the callback.
                    unsafe { slice::from_raw_parts(data.cast::<u8>(), length) }.to_vec()
                };
                incoming.borrow_mut().push_back(packet);
            }
        }

        #[unsafe(method(l2capChannelClosed:))]
        fn l2capChannelClosed(&self, _: Option<&IOBluetoothL2CAPChannel>) {
            self.ivars().closed.set(true);
        }
    }
);

pub(super) struct PublicChannel(Retained<ChannelDelegate>);

impl PublicChannel {
    pub(super) fn open(
        address: &str,
        psm: u16,
        receive: bool,
        timeout: Duration,
    ) -> io::Result<(Self, u16)> {
        autoreleasepool(|_| {
            let thread = MainThreadMarker::new()
                .unwrap_or_else(|| panic!("IOBluetooth requires the main thread"));
            let device = paired_io_device(address)?;
            let allocated = ChannelDelegate::alloc(thread).set_ivars(ChannelState {
                channel: RefCell::new(None),
                open_status: Cell::new(None),
                closed: Cell::new(false),
                incoming: receive.then(RefCell::default),
            });
            // SAFETY: The newly allocated delegate has initialized Rust ivars.
            let delegate = Self(unsafe { msg_send![super(allocated), init] });
            let mut channel = None;
            // SAFETY: The channel out parameter is writable. The delegate is
            // retained through open and until the channel is detached in Drop.
            let status = unsafe {
                device.openL2CAPChannelAsync_withPSM_delegate(
                    Some(&mut channel),
                    psm,
                    Some((*delegate.0).as_ref()),
                )
            };
            if delegate.0.ivars().channel.borrow().is_none() {
                delegate.0.ivars().channel.replace(channel);
            }
            check_status("start L2CAP channel open", status)?;

            let deadline = Instant::now() + timeout;
            let state = delegate.0.ivars();
            while state.open_status.get().is_none()
                && !state.closed.get()
                && Instant::now() < deadline
            {
                crate::stream_wake::check_stop()?;
                crate::run_loop::wait_until(
                    deadline.min(Instant::now() + crate::stream_wake::STOP_CHECK_INTERVAL),
                );
            }
            crate::stream_wake::check_stop()?;
            if state.closed.get() {
                return Err(channel_closed());
            }
            let status = state.open_status.get().ok_or_else(|| {
                io::Error::new(io::ErrorKind::TimedOut, "L2CAP channel open timed out")
            })?;
            check_status("complete L2CAP channel open", status)?;
            let channel = delegate.channel().ok_or_else(channel_closed)?;
            // SAFETY: The open callback completed successfully for this channel.
            let mtu = unsafe { channel.outgoingMTU() };
            Ok((delegate, mtu))
        })
    }

    fn channel(&self) -> Option<Retained<IOBluetoothL2CAPChannel>> {
        self.0.ivars().channel.borrow().clone()
    }

    pub(super) fn check_open(&self) -> io::Result<()> {
        if self.0.ivars().closed.get() {
            return Err(channel_closed());
        }
        Ok(())
    }

    pub(super) fn send(&self, packet: &[u8], length: u16) -> io::Result<()> {
        autoreleasepool(|_| {
            self.check_open()?;
            let channel = self.channel().ok_or_else(channel_closed)?;
            // SAFETY: Channel::send validates length against the slice and MTU.
            // IOBluetooth reads the packet synchronously.
            let status =
                unsafe { channel.writeSync_length(packet.as_ptr().cast_mut().cast(), length) };
            check_status("write L2CAP packet", status)
        })
    }

    pub(super) fn receive(
        &self,
        buffer: &mut [u8],
        timeout: Duration,
    ) -> io::Result<Option<usize>> {
        let deadline = Instant::now() + timeout;
        let state = self.0.ivars();
        let incoming = state
            .incoming
            .as_ref()
            .unwrap_or_else(|| panic!("receive requires a signaling channel"));
        loop {
            {
                let mut incoming = incoming.borrow_mut();
                if let Some(packet) = incoming.front() {
                    let length = packet.len();
                    let destination = buffer
                        .get_mut(..length)
                        .ok_or_else(|| io::Error::other("L2CAP packet exceeds receive buffer"))?;
                    destination.copy_from_slice(packet);
                    incoming.pop_front();
                    return Ok(Some(length));
                }
            }
            if state.closed.get() {
                return Err(channel_closed());
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            // Pump one slice even during shutdown so the peer can acknowledge CLOSE.
            crate::run_loop::wait_until(
                deadline.min(Instant::now() + crate::stream_wake::STOP_CHECK_INTERVAL),
            );
            if incoming.borrow().is_empty() {
                crate::stream_wake::check_stop()?;
            }
        }
    }
}

impl Drop for PublicChannel {
    fn drop(&mut self) {
        autoreleasepool(|_| {
            if let Some(channel) = self.channel() {
                // SAFETY: The channel and its delegate are live on the main
                // thread. Detaching the delegate breaks the retain cycle.
                unsafe {
                    channel.setDelegate(None);
                    if !self.0.ivars().closed.get() {
                        channel.closeChannel();
                    }
                }
                self.0.ivars().channel.take();
            }
        });
    }
}

fn channel_closed() -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, "L2CAP channel closed")
}

fn check_status(operation: &str, status: i32) -> io::Result<()> {
    if status == 0 {
        Ok(())
    } else {
        let kind = match status as u32 {
            // kIOReturnNotPrivileged and kIOReturnNotPermitted (IOKit/IOReturn.h).
            0xe000_02c1 | 0xe000_02e2 => io::ErrorKind::PermissionDenied,
            // kIOReturnBadArgument and kIOReturnUnsupported are permanent.
            0xe000_02c2 => io::ErrorKind::InvalidInput,
            0xe000_02c7 => io::ErrorKind::Unsupported,
            _ => io::ErrorKind::NotConnected,
        };
        Err(io::Error::new(
            kind,
            format!("{operation}: IOReturn {:#010x}", status as u32),
        ))
    }
}
