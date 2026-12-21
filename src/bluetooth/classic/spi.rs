//! Private Objective-C selectors observed on macOS 27.3. CoreBluetooth
//! owns both the connection to bluetoothd and the original channel socket.
use super::setup::{Event, Failure};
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
type Callback = RcBlock<dyn Fn(*mut NSObject, isize)>;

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
const PEER_DISCONNECTED: isize = 0;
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
                connected: peer_state(&peer)? == PEER_CONNECTED,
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

fn peer_state(peer: &NSObject) -> io::Result<isize> {
    verify::<(), isize>(peer.class(), sel!(state))?;
    // SAFETY: CBClassicPeer.state is a checked NSInteger getter.
    Ok(unsafe { msg_send![peer, state] })
}

fn internal_state(peer: &NSObject) -> io::Result<isize> {
    verify::<(), isize>(peer.class(), sel!(internalState))?;
    // SAFETY: CBClassicPeer.internalState is a checked NSInteger getter.
    Ok(unsafe { msg_send![peer, internalState] })
}

pub(super) struct Peer {
    state: PeerState,
    manager: Manager,
}

struct PeerState {
    raw: Retained<NSObject>,
    callback: Option<Callback>,
    disconnect_callback: Option<Callback>,
}

// SAFETY: The peer and its callback slots are only accessed on the manager
// queue. Both blocks capture only a SyncSender and scalar values.
unsafe impl Send for PeerState {}

// CBClassicManager reports all peers through the same callback slot.
fn peer_callback(peer: &NSObject, notify: impl Fn(isize) + Send + 'static) -> Callback {
    let address = std::ptr::from_ref(peer) as usize;
    RcBlock::new(move |raw, status| {
        if raw as usize == address {
            notify(status);
        }
    })
}

fn disconnect_callback(peer: &NSObject, notify: impl Fn() + Send + 'static) -> Callback {
    peer_callback(peer, move |status| {
        tracing::debug!(status, "CBClassicManager disconnectCallback");
        notify();
    })
}

fn connect_callback(peer: &NSObject, sender: mpsc::SyncSender<Failure>) -> Callback {
    peer_callback(peer, move |status| {
        tracing::debug!(status, "CBClassicManager connectCallback");
        // Success establishes the ACL. Only Core Audio can confirm publication.
        if status != 0 {
            let _ = sender.try_send(Failure::Connect(status));
        }
    })
}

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
                disconnect_callback: None,
            })
        })?;
        Ok(Self { state, manager })
    }

    pub(super) fn disconnected(&mut self) -> io::Result<bool> {
        self.sync(|_, state| {
            // The profile state can clear before the manager reports ACL loss.
            Ok(peer_state(&state.raw)? == PEER_DISCONNECTED
                && internal_state(&state.raw)? == PEER_DISCONNECTED)
        })
    }

    pub(super) fn connect_and_wait_for_publication(
        &mut self,
        check_owner: impl Fn() -> io::Result<()>,
        published: impl Fn() -> io::Result<bool>,
    ) -> io::Result<Event> {
        let receiver = self.sync(|manager, state| {
            let peer = &*state.raw;
            verify::<(&Completion,), ()>(manager.class(), sel!(setDisconnectCallback:))?;
            verify::<(&Completion,), ()>(manager.class(), sel!(setConnectCallback:))?;
            verify::<(&NSObject, &Options), ()>(manager.class(), sel!(connectPeer:options:))?;
            let (sender, receiver) = mpsc::sync_channel(1);
            let callback = connect_callback(peer, sender.clone());
            let disconnect = disconnect_callback(peer, move || {
                let _ = sender.try_send(Failure::PeerDisconnected);
            });
            // SAFETY: Install the checked callbacks on the manager queue before
            // starting the request. The owner keeps both blocks alive during the wait.
            unsafe {
                let _: () = msg_send![manager, setDisconnectCallback: &*disconnect];
                let _: () = msg_send![manager, setConnectCallback: &*callback];
                let _: () = msg_send![manager, connectPeer: peer, options: &*Options::new()];
            }
            state.callback = Some(callback);
            state.disconnect_callback = Some(disconnect);
            Ok::<_, io::Error>(receiver)
        })?;
        let result = wait_for_publication(&receiver, check_owner, published);
        self.sync(|manager, state| {
            // SAFETY: The verified setters accept nil, including after cancellation.
            unsafe {
                let _: () = msg_send![manager, setConnectCallback: None::<&Completion>];
                let _: () = msg_send![manager, setDisconnectCallback: None::<&Completion>];
            }
            state.callback = None;
            state.disconnect_callback = None;
        });
        result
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

fn wait_for_publication(
    receiver: &mpsc::Receiver<Failure>,
    check_owner: impl Fn() -> io::Result<()>,
    published: impl Fn() -> io::Result<bool>,
) -> io::Result<Event> {
    loop {
        check_owner()?;
        match receiver.try_recv() {
            Ok(reason) => return Ok(Event::Failed(reason)),
            Err(TryRecvError::Disconnected) => return Err(io::ErrorKind::BrokenPipe.into()),
            Err(TryRecvError::Empty) => {}
        }
        if published()? {
            return Ok(Event::Published);
        }
        run_loop::wait_until(Instant::now() + Duration::from_millis(20));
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

pub(super) enum OpenOutcome {
    Channel(Channel),
    Failed(Failure),
}

fn open_callback(psm: u16, sender: mpsc::SyncSender<io::Result<OpenOutcome>>) -> Callback {
    // The selector encodes the block as @? only. Its observed parameters
    // are CBL2CAPChannel * (nullable) and NSInteger status.
    RcBlock::new(move |raw: *mut NSObject, status| {
        tracing::debug!(
            psm,
            status,
            has_channel = !raw.is_null(),
            "openL2CAPChannel: completion"
        );
        let result = if status != 0 {
            Ok(OpenOutcome::Failed(Failure::Rejected(status)))
        } else {
            // SAFETY: The framework lends a nullable object for the callback.
            match unsafe { Retained::retain(raw) } {
                Some(channel) => Channel::from_callback(channel, psm).map(OpenOutcome::Channel),
                // CoreBluetooth maps unrecognized bluetoothd errors (including
                // 454) to CBErrorUnknown (0), with no channel.
                None => Ok(OpenOutcome::Failed(Failure::NoChannel)),
            }
        };
        let _ = sender.try_send(result);
    })
}

impl Peer {
    pub(super) fn open(
        &mut self,
        psm: u16,
        check_owner: impl Fn() -> io::Result<()>,
    ) -> io::Result<OpenOutcome> {
        let receiver = self.sync(|manager, state| {
            let peer = &*state.raw;
            // CBClassicPeer ignores L2CAP_OPENED unless internalState == PEER_CONNECTED.
            let internal_state = internal_state(peer)?;
            if internal_state != PEER_CONNECTED {
                tracing::debug!(
                    psm,
                    internal_state,
                    "Skipping openL2CAPChannel: disconnected"
                );
                return Ok::<_, io::Error>(None);
            }
            verify::<(&Completion,), ()>(peer.class(), sel!(setConnectL2CAPCallback:))?;
            verify::<(u16,), ()>(peer.class(), sel!(openL2CAPChannel:))?;
            verify::<(&Completion,), ()>(manager.class(), sel!(setDisconnectCallback:))?;

            let (sender, receiver) = mpsc::sync_channel(1);
            let disconnect_sender = sender.clone();
            let callback = open_callback(psm, sender);
            // CBClassicManager clears peer.internalState on disconnect, causing
            // CBClassicPeer to drop any later L2CAP_OPENED for this session.
            let disconnect = disconnect_callback(peer, move || {
                let _ =
                    disconnect_sender.try_send(Ok(OpenOutcome::Failed(Failure::PeerDisconnected)));
            });
            // SAFETY: All selectors were verified. This isolated process owns the
            // manager and peer callback slots, and both blocks own their senders.
            unsafe {
                let _: () = msg_send![manager, setDisconnectCallback: &*disconnect];
                let _: () = msg_send![peer, setConnectL2CAPCallback: &*callback];
                let _: () = msg_send![peer, openL2CAPChannel: psm];
            }
            state.callback = Some(callback);
            state.disconnect_callback = Some(disconnect);
            Ok(Some(receiver))
        })?;
        let Some(receiver) = receiver else {
            return Ok(OpenOutcome::Failed(Failure::PeerDisconnected));
        };
        let result = wait_for_open(&receiver, check_owner);
        self.sync(|manager, state| {
            // SAFETY: Both setters accept nil. Unregister on completion and cancellation.
            unsafe {
                let _: () = msg_send![&*state.raw, setConnectL2CAPCallback: None::<&Completion>];
                let _: () = msg_send![manager, setDisconnectCallback: None::<&Completion>];
            }
            state.callback = None;
            state.disconnect_callback = None;
        });
        result
    }
}

fn wait_for_open(
    receiver: &mpsc::Receiver<io::Result<OpenOutcome>>,
    check_owner: impl Fn() -> io::Result<()>,
) -> io::Result<OpenOutcome> {
    loop {
        check_owner()?;
        match receiver.try_recv() {
            Ok(result) => return result,
            Err(TryRecvError::Disconnected) => return Err(io::ErrorKind::BrokenPipe.into()),
            Err(TryRecvError::Empty) => {}
        }
        run_loop::wait_until(Instant::now() + Duration::from_millis(5));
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

    #[test]
    fn connect_failure_stops_cold_takeover_before_the_next_audio_poll() -> io::Result<()> {
        use super::super::setup::{Action, Setup};
        let mut setup = Setup::new();
        let action = setup.next(Event::Observed {
            disconnected: true,
            published: false,
        });
        assert_eq!(action, Action::Connect {});

        let peer = NSObject::new();
        let (sender, receiver) = mpsc::sync_channel(1);
        let callback = connect_callback(&peer, sender);
        callback.call((Retained::as_ptr(&peer).cast_mut(), 704));
        let event = wait_for_publication(&receiver, || Ok(()), || panic!("waiting after failure"))?;
        let Action::Fail { reason } = setup.next(event) else {
            panic!("connect failure must end setup");
        };
        let error = reason.error(25);
        assert_eq!(error.kind(), io::ErrorKind::NotConnected);
        assert!(error.to_string().contains("704"));
        Ok(())
    }

    #[test]
    fn callbacks_filter_other_peers_and_acl_success_still_needs_publication() -> io::Result<()> {
        let peer = NSObject::new();
        let other = NSObject::new();
        let (sender, receiver) = mpsc::sync_channel(1);
        let connect = connect_callback(&peer, sender.clone());
        let disconnect = disconnect_callback(&peer, move || {
            let _ = sender.try_send(Failure::PeerDisconnected);
        });
        connect.call((Retained::as_ptr(&other).cast_mut(), 704));
        disconnect.call((Retained::as_ptr(&other).cast_mut(), 719));
        connect.call((Retained::as_ptr(&peer).cast_mut(), 0));
        assert_eq!(receiver.try_recv(), Err(TryRecvError::Empty));
        let event = wait_for_publication(&receiver, || Ok(()), || Ok(true))?;
        assert!(matches!(event, Event::Published));
        disconnect.call((Retained::as_ptr(&peer).cast_mut(), 719));
        let event = wait_for_publication(&receiver, || Ok(()), || panic!("disconnected"))?;
        assert!(matches!(event, Event::Failed(Failure::PeerDisconnected)));
        Ok(())
    }

    #[test]
    fn open_without_a_channel_reaches_setup() -> io::Result<()> {
        let (sender, receiver) = mpsc::sync_channel(1);
        let callback = open_callback(25, sender);
        callback.call((std::ptr::null_mut(), 0));
        let OpenOutcome::Failed(reason) = wait_for_open(&receiver, || Ok(()))? else {
            panic!("nil is not a channel");
        };
        assert_eq!(reason, Failure::NoChannel);
        Ok(())
    }

    #[test]
    fn rejected_open_preserves_the_status_without_requiring_a_channel() -> io::Result<()> {
        let (sender, receiver) = mpsc::sync_channel(1);
        let callback = open_callback(25, sender);
        callback.call((std::ptr::null_mut(), 454));
        drop(callback);
        let outcome = wait_for_open(&receiver, || Ok(()))?;
        assert!(matches!(
            outcome,
            OpenOutcome::Failed(Failure::Rejected(454))
        ));
        Ok(())
    }

    #[test]
    fn parent_stop_interrupts_pending_publication_and_open() {
        let stopped = || Err(io::ErrorKind::BrokenPipe.into());
        let (_sender, pending) = mpsc::sync_channel(1);
        let result =
            wait_for_publication(&pending, stopped, || panic!("polled Core Audio after stop"));
        assert!(result.is_err_and(|error| error.kind() == io::ErrorKind::BrokenPipe));

        let (_sender, pending) = mpsc::sync_channel(1);
        let result = wait_for_open(&pending, stopped);
        assert!(result.is_err_and(|error| error.kind() == io::ErrorKind::BrokenPipe));
    }

    #[test]
    fn classic_connection_selectors_match_runtime() -> io::Result<()> {
        verify::<(&Completion,), ()>(class(c"CBClassicManager")?, sel!(setConnectCallback:))?;
        verify::<(&Completion,), ()>(class(c"CBClassicManager")?, sel!(setDisconnectCallback:))?;
        verify::<(), isize>(class(c"CBClassicPeer")?, sel!(internalState))?;
        Ok(())
    }
}
