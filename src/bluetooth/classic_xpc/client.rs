use super::session::{self, Dictionary, DictionaryRef, Session};
use crate::{bluetooth::public::connect_paired_device, stream_wake};
use coreaudio_sys::{
    AudioObjectGetPropertyData, AudioObjectGetPropertyDataSize, AudioObjectID,
    AudioObjectPropertyAddress, CFRelease, CFStringGetCString, CFStringGetLength,
    CFStringGetMaximumSizeForEncoding, CFStringRef, OSStatus, kAudioDevicePropertyDeviceUID,
    kAudioHardwarePropertyDevices, kAudioObjectPropertyElementMain,
    kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject, kCFStringEncodingUTF8,
};
use std::{
    ffi::CStr,
    io,
    os::fd::OwnedFd,
    ptr,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const SERVICE: &CStr = c"com.apple.server.bluetooth.classic.xpc";
const MESSAGE_ID: &CStr = c"kCBMsgId";
const ARGUMENTS: &CStr = c"kCBMsgArgs";
const OPTIONS: &CStr = c"kCBMsgArgOptions";
const RESULT: &CStr = c"kCBMsgArgResult";
const PEER_ID: &CStr = c"kCBMsgArgDeviceUUID";
const PSM: &CStr = c"kCBMsgArgPSM";

// Message IDs are from the CBClassicMsgId/CBMsgId table in macOS bluetoothd (26A428).
#[repr(i64)]
enum Request {
    CheckIn = 1,
    ControllerStates = 7,
    OpenL2cap = 29,
    PeerByAddress = 44,
    CancelPeerConnection = 46,
}

const L2CAP_OPENED: i64 = 27;
const CLASSIC_PROTOCOL_VERSION: i64 = 20_161_219;
const CLASSIC_CLIENT_TYPE: i64 = 3;

enum Event {
    ChannelOpened(io::Result<OpenedChannel>),
    Cancelled(io::Error),
}

struct OpenedChannel {
    socket: OwnedFd,
    mtu: u16,
}

struct Peer {
    id: [u8; 16],
    link_active: bool,
}

pub(super) fn open(
    address: &CStr,
    psm: u16,
    takeover: bool,
    timeout: Duration,
) -> io::Result<(Session, OwnedFd, u16)> {
    let (events, receiver) = mpsc::channel();
    let cancellations = events.clone();
    let session = Session::connect(
        SERVICE,
        move |message| {
            if let Some(event) = decode_event(message, psm) {
                let _ = events.send(event);
            }
        },
        move |error| {
            let _ = cancellations.send(Event::Cancelled(error));
        },
    )?;
    let deadline = Instant::now() + timeout;

    let mut check_in = Dictionary::new()?;
    check_in.set_string(c"kCBMsgArgName", c"dev.btpipe.cli");
    check_in.set_integer(c"kCBMsgArgVersion", CLASSIC_PROTOCOL_VERSION);
    check_in.set_integer(c"kCBMsgArgType", CLASSIC_CLIENT_TYPE);
    check_in.set_dictionary(OPTIONS, &Dictionary::new()?);
    session.send(&message(Request::CheckIn, Some(&check_in))?)?;
    session.request(
        &message(Request::ControllerStates, None)?,
        deadline,
        "query Classic Bluetooth controller",
        controller_is_powered,
    )?;

    let mut lookup = Dictionary::new()?;
    lookup.set_string(c"kCBMsgArgAddressString", address);
    let peer = session.request(
        &message(Request::PeerByAddress, Some(&lookup))?,
        deadline,
        "look up paired Classic Bluetooth device",
        decode_peer,
    )?;
    if takeover {
        release_system_audio(&session, address, &peer, deadline)?;
    }

    stream_wake::check_stop()?;
    let mut channel = Dictionary::new()?;
    channel.set_uuid(PEER_ID, &peer.id);
    channel.set_integer(PSM, i64::from(psm));
    channel.set_dictionary(OPTIONS, &Dictionary::new()?);
    session.send(&message(Request::OpenL2cap, Some(&channel))?)?;
    match session::receive(&receiver, deadline, "wait for Classic L2CAP channel")? {
        Event::ChannelOpened(channel) => {
            let channel = channel?;
            Ok((session, channel.socket, channel.mtu))
        }
        Event::Cancelled(error) => Err(error),
    }
}

fn message(request: Request, args: Option<&Dictionary>) -> io::Result<Dictionary> {
    let mut message = Dictionary::new()?;
    message.set_integer(MESSAGE_ID, request as i64);
    if let Some(args) = args {
        message.set_dictionary(ARGUMENTS, args);
    }
    Ok(message)
}

fn decode_event(message: DictionaryRef<'_>, psm: u16) -> Option<Event> {
    if message.integer(MESSAGE_ID) != L2CAP_OPENED {
        return None;
    }
    let args = message.dictionary(ARGUMENTS)?;
    (args.integer(PSM) == i64::from(psm)).then(|| Event::ChannelOpened(decode_channel(args)))
}

fn controller_is_powered(reply: DictionaryRef<'_>) -> io::Result<()> {
    match reply.integer(c"kCBMsgArgBTPowerState") {
        1 => Ok(()),
        0 => Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "Bluetooth is powered off",
        )),
        state => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected Classic Bluetooth controller power state {state}"),
        )),
    }
}

fn decode_channel(args: DictionaryRef<'_>) -> io::Result<OpenedChannel> {
    let status = args.integer(RESULT);
    if status != 0 {
        return Err(io::Error::other(format!(
            "Classic L2CAP open rejected ({status})"
        )));
    }
    let mtu = u16::try_from(args.integer(c"kCBMsgArgOutMTU"))
        .ok()
        .filter(|&mtu| mtu != 0)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid Classic L2CAP MTU"))?;
    let socket = args.duplicate_fd(c"kCBMsgArgSocket")?;
    Ok(OpenedChannel { socket, mtu })
}

fn decode_peer(reply: DictionaryRef<'_>) -> io::Result<Peer> {
    let peer = reply.dictionary(c"kCBMsgArgDevices");
    let Some((record, id)) = peer.and_then(|record| record.uuid(PEER_ID).map(|id| (record, id)))
    else {
        let status = reply.integer(RESULT);
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Classic XPC did not return a paired-device record ({status})"),
        ));
    };
    Ok(Peer {
        id,
        link_active: record.integer(c"kCBMsgArgInternalState") != 0,
    })
}

fn release_system_audio(
    session: &Session,
    address: &CStr,
    peer: &Peer,
    deadline: Instant,
) -> io::Result<()> {
    let prefix = address.to_string_lossy().replace(':', "-");
    let mut published = audio_device_exists(&prefix)?;
    if !peer.link_active && !published {
        stream_wake::check_stop()?;
        connect_paired_device(&prefix)?;
        wait_for_audio_device(&prefix, true, deadline)?;
        published = true;
    }
    if published {
        let mut args = Dictionary::new()?;
        args.set_uuid(PEER_ID, &peer.id);
        let mut options = Dictionary::new()?;
        options.set_integer(c"kCBCancelConnectOptionForce", 1);
        args.set_dictionary(OPTIONS, &options);
        stream_wake::check_stop()?;
        session.send(&message(Request::CancelPeerConnection, Some(&args))?)?;
        wait_for_audio_device(&prefix, false, deadline)?;
    }
    Ok(())
}

fn wait_for_audio_device(prefix: &str, published: bool, deadline: Instant) -> io::Result<()> {
    while audio_device_exists(prefix)? != published {
        stream_wake::check_stop()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                if published {
                    "macOS did not publish the headset audio device"
                } else {
                    "macOS did not release the headset audio device"
                },
            ));
        }
        thread::sleep(remaining.min(Duration::from_millis(20)));
    }
    Ok(())
}

fn audio_device_exists(prefix: &str) -> io::Result<bool> {
    let list_property = property(kAudioHardwarePropertyDevices);
    let mut size = 0;
    // SAFETY: The system object and property selector are SDK constants; size is writable.
    let status = unsafe {
        AudioObjectGetPropertyDataSize(
            kAudioObjectSystemObject,
            &list_property,
            0,
            ptr::null(),
            &mut size,
        )
    };
    check_audio_status("read Core Audio device list size", status)?;
    let id_size = size_of::<AudioObjectID>() as u32;
    let mut devices = vec![0; (size / id_size) as usize];
    size = devices.len() as u32 * id_size;
    // SAFETY: The array is writable for exactly size bytes, with no property qualifier.
    let status = unsafe {
        AudioObjectGetPropertyData(
            kAudioObjectSystemObject,
            &list_property,
            0,
            ptr::null(),
            &mut size,
            devices.as_mut_ptr().cast(),
        )
    };
    check_audio_status("read Core Audio device list", status)?;
    devices.truncate((size / id_size) as usize);
    let uid_property = property(kAudioDevicePropertyDeviceUID);
    Ok(devices.into_iter().any(|device| {
        let mut uid: CFStringRef = ptr::null();
        let mut size = size_of::<CFStringRef>() as u32;
        // SAFETY: The device UID property's output type is CFStringRef, and uid is writable.
        let status = unsafe {
            AudioObjectGetPropertyData(
                device,
                &uid_property,
                0,
                ptr::null(),
                &mut size,
                (&raw mut uid).cast(),
            )
        };
        if status != 0 || uid.is_null() {
            return false;
        }
        // SAFETY: On success Core Audio gives us a retained CFStringRef.
        unsafe {
            let capacity =
                CFStringGetMaximumSizeForEncoding(CFStringGetLength(uid), kCFStringEncodingUTF8);
            let mut bytes = vec![0; capacity as usize + 1];
            let converted = CFStringGetCString(
                uid,
                bytes.as_mut_ptr(),
                bytes.len() as _,
                kCFStringEncodingUTF8,
            );
            CFRelease(uid.cast());
            converted != 0
                && CStr::from_ptr(bytes.as_ptr().cast())
                    .to_string_lossy()
                    .get(..prefix.len())
                    .is_some_and(|candidate| candidate.eq_ignore_ascii_case(prefix))
        }
    }))
}

fn property(selector: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    }
}

fn check_audio_status(operation: &str, status: OSStatus) -> io::Result<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "{operation}: OSStatus {:#010x}",
            status as u32
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        os::{fd::AsFd, unix::net::UnixStream},
    };

    #[test]
    fn accepted_channel_transfers_its_mtu_and_socket_out_of_the_xpc_message() -> io::Result<()> {
        let (socket, mut peer) = UnixStream::pair()?;
        let mut args = Dictionary::new()?;
        args.set_integer(PSM, 0x19);
        args.set_integer(c"kCBMsgArgOutMTU", 895);
        args.set_fd(c"kCBMsgArgSocket", socket.as_fd());
        let mut event = Dictionary::new()?;
        event.set_integer(MESSAGE_ID, L2CAP_OPENED);
        event.set_dictionary(ARGUMENTS, &args);
        assert!(decode_event(event.as_ref(), 0x17).is_none());

        let Some(Event::ChannelOpened(channel)) = decode_event(event.as_ref(), 0x19) else {
            panic!("expected a channel for the requested PSM");
        };
        let OpenedChannel { socket: owned, mtu } = channel?;
        assert_eq!(mtu, 895);
        drop(event);
        drop(args);
        drop(socket);

        let mut stream = UnixStream::from(owned);
        stream.write_all(b"ok")?;
        let mut received = [0; 2];
        peer.read_exact(&mut received)?;
        assert_eq!(&received, b"ok");
        Ok(())
    }
}
