//! Private Objective-C selectors observed on macOS 27.3. CoreBluetooth
//! owns both the connection to bluetoothd and the original channel socket.
use crate::{
    bluetooth::{Device, REQUEST_TIMEOUT},
    run_loop,
};
use block2::{Block, RcBlock};
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::{
    encode::{EncodeArguments, EncodeReturn},
    msg_send,
    rc::{Allocated, Retained, autoreleasepool},
    runtime::{AnyClass, Bool, NSObject, NSObjectProtocol, Sel},
    sel,
};
use objc2_foundation::{NSArray, NSDictionary, NSString};
use rustix::net::{SocketType, sockopt::socket_type};
use std::{
    ffi::CStr,
    io,
    os::fd::{BorrowedFd, OwnedFd},
    sync::mpsc::{self, TryRecvError},
    time::{Duration, Instant},
};

#[link(name = "CoreBluetooth", kind = "framework")]
unsafe extern "C" {}

type Completion = Block<dyn Fn(*mut NSObject, isize)>;

fn class(name: &CStr) -> io::Result<&'static AnyClass> {
    AnyClass::get(name).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            format!("missing Classic SPI class {name:?}"),
        )
    })
}

fn verify<Args: EncodeArguments, Return: EncodeReturn>(
    class: &AnyClass,
    selector: Sel,
) -> io::Result<()> {
    class.verify_sel::<Args, Return>(selector).map_err(|error| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            format!("Classic SPI [{class} {selector}]: {error}"),
        )
    })
}

type Options = NSDictionary<NSString, NSObject>;
const PEER_CONNECTED: isize = 2;
const POWERED_ON: isize = 5;

fn permission_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "Allow Bluetooth access in System Settings → Privacy & Security",
    )
}

struct Manager {
    raw: Retained<NSObject>,
    queue: DispatchRetained<DispatchQueue>,
}

// SAFETY: After initialization, manager messages run exclusively on its serial
// queue. The owner can transfer the strong reference and release it on drop.
unsafe impl Send for Manager {}

impl Manager {
    fn sync<T: Send>(&mut self, work: impl FnOnce(&NSObject) -> T + Send) -> T {
        let queue = self.queue.clone();
        let mut result = None;
        let output = &mut result;
        queue.exec_sync(move || {
            *output = Some(autoreleasepool(|_| work(self.object())));
        });
        let Some(value) = result else {
            unreachable!("dispatch_sync completed without running its block")
        };
        value
    }

    fn object(&self) -> &NSObject {
        &self.raw
    }
}

fn manager(check_owner: impl Fn() -> io::Result<()>) -> io::Result<Manager> {
    let class = class(c"CBClassicManager")?;
    verify::<(&DispatchQueue, &Options), *mut NSObject>(class, sel!(initWithQueue:options:))?;
    let queue = DispatchQueue::new("dev.btpipe.classic", None);
    let options = Options::new();
    // SAFETY: CBClassicManager retains the serial queue passed to its checked initializer.
    let manager: Option<Retained<NSObject>> = unsafe {
        let allocated: Allocated<NSObject> = msg_send![class, alloc];
        msg_send![allocated, initWithQueue: &*queue, options: &*options]
    };
    let manager = manager.ok_or_else(|| io::Error::other("no Bluetooth Classic manager"))?;
    let mut manager = Manager {
        raw: manager,
        queue,
    };
    wait_for_access(&mut manager, check_owner)?;
    Ok(manager)
}

fn wait_for_access(
    manager: &mut Manager,
    check_owner: impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    // CBManagerState from CoreBluetooth/CBManager.h.
    const UNSUPPORTED: isize = 2;
    const UNAUTHORIZED: isize = 3;
    const POWERED_OFF: isize = 4;

    manager.sync(|manager| {
        let class = manager.class();
        verify::<(), isize>(class, sel!(state))?;
        verify::<(), ()>(class, sel!(checkForTCC))?;
        verify::<(), Bool>(class, sel!(tccComplete))?;
        verify::<(), Bool>(class, sel!(tccApproved))
    })?;
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    let mut checking = false;
    loop {
        check_owner()?;
        let authorized = manager.sync(|manager| {
            // SAFETY: The manager stays alive across these checked, no-argument calls.
            unsafe {
                let state: isize = msg_send![manager, state];
                match state {
                    UNSUPPORTED => {
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            "Bluetooth Classic is unavailable",
                        ));
                    }
                    UNAUTHORIZED => return Err(permission_error()),
                    POWERED_OFF => {
                        return Err(io::Error::new(
                            io::ErrorKind::NotConnected,
                            "Bluetooth is powered off",
                        ));
                    }
                    POWERED_ON if !checking => {
                        // PoweredOn alone does not authorize peer queries on a new manager.
                        let _: () = msg_send![manager, checkForTCC];
                        checking = true;
                    }
                    _ => {}
                }
                if checking && msg_send![manager, tccComplete] {
                    return if msg_send![manager, tccApproved] {
                        Ok(true)
                    } else {
                        Err(permission_error())
                    };
                }
            }
            Ok(false)
        })?;
        if authorized {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Bluetooth manager did not become ready",
            ));
        }
        run_loop::wait_until(Instant::now() + Duration::from_millis(5));
    }
}

// Reuse an authorized manager until the controller or a peer query fails.
#[derive(Default)]
pub(crate) struct DeviceInventory {
    manager: Option<Manager>,
}

impl DeviceInventory {
    pub(crate) fn refresh(&mut self) -> io::Result<Vec<Device>> {
        let cached = self
            .manager
            .take()
            .and_then(|mut manager| manager.sync(ready).then_some(manager));
        let mut manager = match cached {
            Some(manager) => manager,
            None => autoreleasepool(|_| manager(crate::stream_wake::check_stop))?,
        };
        let devices = manager.sync(paired_peers)?;
        self.manager = Some(manager);
        Ok(devices)
    }
}

fn ready(manager: &NSObject) -> bool {
    // SAFETY: wait_for_access verified these selectors before caching this manager.
    unsafe {
        let state: isize = msg_send![manager, state];
        state == POWERED_ON && msg_send![manager, tccComplete] && msg_send![manager, tccApproved]
    }
}

fn paired_peers(manager: &NSObject) -> io::Result<Vec<Device>> {
    let options = Options::new();
    verify::<(&Options,), *mut NSObject>(manager.class(), sel!(retrievePairedPeersWithOptions:))?;
    // SAFETY: The checked selector returns a nullable object. Check its class below.
    let peers: Option<Retained<NSObject>> =
        unsafe { msg_send![manager, retrievePairedPeersWithOptions: &*options] };
    let peers = peers
        .ok_or_else(|| io::Error::other("could not retrieve paired Bluetooth Classic devices"))?;
    let peers = peers.downcast::<NSArray>().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "expected an array of Classic peers",
        )
    })?;
    let mut devices = Vec::with_capacity(peers.len());
    for peer in peers.to_vec() {
        let peer = peer
            .downcast::<NSObject>()
            .map_err(|_| io::Error::other("unexpected Classic peer object"))?;
        verify_peer(&peer)?;
        verify::<(), *mut NSObject>(peer.class(), sel!(addressString))?;
        verify::<(), *mut NSObject>(peer.class(), sel!(name))?;
        // SAFETY: The checked getters return nullable objects.
        let (address, name): (Option<Retained<NSObject>>, Option<Retained<NSObject>>) =
            unsafe { (msg_send![&*peer, addressString], msg_send![&*peer, name]) };
        if let Some(address) = peer_string(address)? {
            devices.push(Device {
                address: crate::bluetooth::device_address(&address),
                name: peer_string(name)?.unwrap_or_default(),
                connected: connected(&peer)?,
            });
        }
    }
    Ok(devices)
}

fn peer_string(value: Option<Retained<NSObject>>) -> io::Result<Option<String>> {
    value
        .map(|object| {
            object
                .downcast::<NSString>()
                .map(|string| string.to_string())
                .map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "expected a Classic peer string")
                })
        })
        .transpose()
}

fn verify_peer(peer: &NSObject) -> io::Result<()> {
    if !peer.isKindOfClass(class(c"CBClassicPeer")?) {
        return Err(io::Error::other("unexpected Bluetooth Classic peer"));
    }
    Ok(())
}

fn connected(peer: &NSObject) -> io::Result<bool> {
    verify::<(), isize>(peer.class(), sel!(state))?;
    // SAFETY: CBClassicPeer.state is a checked NSInteger getter.
    let state: isize = unsafe { msg_send![peer, state] };
    Ok(state == PEER_CONNECTED)
}

pub(super) struct Peer {
    state: PeerState,
    manager: Manager,
}

struct PeerState {
    raw: Retained<NSObject>,
    callback: Option<RcBlock<dyn Fn(*mut NSObject, isize)>>,
}

// SAFETY: The peer and its callback slot are only accessed on the manager
// queue. The block captures only a SyncSender and the PSM.
unsafe impl Send for PeerState {}

impl Peer {
    fn sync<T: Send>(&mut self, work: impl FnOnce(&NSObject, &mut PeerState) -> T + Send) -> T {
        let state = &mut self.state;
        self.manager.sync(|manager| work(manager, state))
    }

    pub(super) fn lookup(
        address: &str,
        check_owner: impl Fn() -> io::Result<()>,
    ) -> io::Result<Self> {
        check_owner()?;
        let mut manager = manager(&check_owner)?;
        check_owner()?;
        let state = manager.sync(|manager| {
            let address = NSString::from_str(address);
            verify::<(&NSString,), *mut NSObject>(manager.class(), sel!(retrievePeerWithAddress:))?;
            // SAFETY: The checked selector takes a colon-separated address and returns a nullable peer.
            let peer: Option<Retained<NSObject>> =
                unsafe { msg_send![manager, retrievePeerWithAddress: &*address] };
            let peer = peer.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotConnected,
                    "no Bluetooth Classic peer for address",
                )
            })?;
            verify_peer(&peer)?;
            Ok::<_, io::Error>(PeerState {
                raw: peer,
                callback: None,
            })
        })?;
        Ok(Self { state, manager })
    }

    pub(super) fn connected(&mut self) -> io::Result<bool> {
        self.sync(|_, state| connected(&state.raw))
    }

    pub(super) fn connect(&mut self) -> io::Result<()> {
        self.sync(|manager, state| {
            verify::<(&NSObject, &Options), ()>(manager.class(), sel!(connectPeer:options:))?;
            let options = Options::new();
            // SAFETY: This manager owns the peer. The channel owner waits for HAL publication.
            unsafe {
                let _: () = msg_send![manager, connectPeer: &*state.raw, options: &*options];
            }
            Ok(())
        })
    }

    pub(super) fn cancel(&mut self) -> io::Result<()> {
        self.sync(|manager, state| {
            verify::<(&NSObject, Bool), ()>(manager.class(), sel!(cancelPeerConnection:force:))?;
            // SAFETY: The peer belongs to this manager and stays live through cancellation.
            unsafe {
                let _: () = msg_send![manager, cancelPeerConnection: &*state.raw, force: true];
            }
            Ok(())
        })
    }
}

// Only the callback queue inspects the channel. The owner holds a strong
// reference until playback closes its copy of the socket.
pub(super) struct Channel {
    _channel: Retained<NSObject>,
    pub(super) socket: OwnedFd,
    pub(super) mtu: u16,
}

// SAFETY: The only cross-thread operation on the private CBL2CAPChannel
// reference is its final release. Objective-C retain/release are thread-safe
// and this channel has no main-thread affinity. No object reference escapes.
unsafe impl Send for Channel {}

impl Channel {
    fn from_callback(channel: Retained<NSObject>, psm: u16) -> io::Result<Self> {
        if !channel.isKindOfClass(class(c"CBL2CAPChannel")?) {
            return Err(io::Error::other("unexpected Classic channel object"));
        }
        let cls = channel.class();
        verify::<(), u16>(cls, sel!(PSM))?;
        verify::<(), Bool>(cls, sel!(isPacketBased))?;
        verify::<(), i32>(cls, sel!(socketFD))?;
        verify::<(), u16>(cls, sel!(outgoingMTU))?;
        // SAFETY: These scalar getters have the checked signatures on this channel.
        let (actual, packet_based, fd, mtu): (u16, bool, i32, u16) = unsafe {
            (
                msg_send![&*channel, PSM],
                msg_send![&*channel, isPacketBased],
                msg_send![&*channel, socketFD],
                msg_send![&*channel, outgoingMTU],
            )
        };
        if actual != psm || packet_based || fd < 0 || mtu == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "invalid Classic channel for PSM {psm}: PSM {actual}, packet-based {packet_based}, MTU {mtu}"
                ),
            ));
        }
        // SAFETY: The live channel owns socketFD. Duplicate it during the
        // successful open callback, without taking ownership of the original.
        let socket = unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()?;
        if socket_type(&socket)? != SocketType::STREAM {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "expected Classic stream socket",
            ));
        }
        Ok(Self {
            _channel: channel,
            socket,
            mtu,
        })
    }
}

impl Peer {
    pub(super) fn open(
        &mut self,
        psm: u16,
        check_owner: impl Fn() -> io::Result<()>,
    ) -> io::Result<Channel> {
        let receiver = self.sync(|_, state| {
            let peer = &*state.raw;
            verify::<(&Completion,), ()>(peer.class(), sel!(setConnectL2CAPCallback:))?;
            verify::<(u16,), ()>(peer.class(), sel!(openL2CAPChannel:))?;

            let (sender, receiver) = mpsc::sync_channel(1);
            // The selector encodes the block as @? only. Its observed parameters
            // are CBL2CAPChannel * (nullable) and NSInteger status.
            let callback: RcBlock<dyn Fn(*mut NSObject, isize)> =
                RcBlock::new(move |raw, status| {
                    let result = if status != 0 {
                        Err(io::Error::new(
                            io::ErrorKind::NotConnected,
                            format!("CoreBluetooth open PSM {psm}, status {status}"),
                        ))
                    } else {
                        // SAFETY: The framework lends a nullable object for the callback.
                        unsafe { Retained::retain(raw) }
                            .ok_or_else(|| io::Error::other("missing Classic channel"))
                            .and_then(|channel| Channel::from_callback(channel, psm))
                    };
                    let _ = sender.try_send(result);
                });
            // SAFETY: Both signatures were verified. This isolated process owns the
            // peer's callback slot, and the block owns its sender across queue hops.
            unsafe {
                let _: () = msg_send![peer, setConnectL2CAPCallback: &*callback];
                let _: () = msg_send![peer, openL2CAPChannel: psm];
            }
            state.callback = Some(callback);
            Ok::<_, io::Error>(receiver)
        })?;
        let result = loop {
            match receiver.try_recv() {
                Ok(result) => break result,
                Err(TryRecvError::Disconnected) => break Err(io::ErrorKind::BrokenPipe.into()),
                Err(TryRecvError::Empty) => {}
            }
            if let Err(error) = check_owner() {
                break Err(error);
            }
            run_loop::wait_until(Instant::now() + Duration::from_millis(5));
        };
        self.sync(|_, state| {
            // SAFETY: The setter accepts nil. Unregister on success and cancellation.
            unsafe {
                let _: () = msg_send![&*state.raw, setConnectL2CAPCallback: None::<&Completion>];
            }
            state.callback = None;
        });
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_strings_check_the_runtime_class_and_allow_nil() -> io::Result<()> {
        assert_eq!(peer_string(None)?, None);
        assert_eq!(
            peer_string(Some(NSString::from_str("Headset").into_super()))?.as_deref(),
            Some("Headset")
        );
        assert!(
            peer_string(Some(NSObject::new()))
                .is_err_and(|error| error.kind() == io::ErrorKind::InvalidData)
        );
        Ok(())
    }
}
