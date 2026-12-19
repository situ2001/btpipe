use super::{
    REQUEST_TIMEOUT,
    classic_xpc::{Channel, Role},
};
use std::{
    ffi::CStr,
    io,
    os::fd::BorrowedFd,
    sync::{Arc, atomic::AtomicBool},
};

const AVCTP_PSM: u16 = 0x0017;
const AVRCP_PROFILE: [u8; 2] = 0x110e_u16.to_be_bytes();
const BLUETOOTH_SIG: [u8; 3] = [0x00, 0x19, 0x58];
const PANEL: u8 = 0x48;
const VENDOR_DEPENDENT: u8 = 0x00;
const UNIT_INFO: u8 = 0x30;
const SUBUNIT_INFO: u8 = 0x31;
const PASS_THROUGH: u8 = 0x7c;
const OP_PLAY: u8 = 0x44;
const OP_STOP: u8 = 0x45;
const OP_PAUSE: u8 = 0x46;
const OP_FORWARD: u8 = 0x4b;
const OP_BACKWARD: u8 = 0x4c;
const REGISTER_NOTIFICATION: u8 = 0x31;
const SET_ABSOLUTE_VOLUME: u8 = 0x50;
const VOLUME_CHANGED: u8 = 0x0d;
pub(crate) const MAX_VOLUME: u8 = 127;

const RESPONSE: u8 = 0x02;
const NOT_IMPLEMENTED: u8 = 0x08;
const ACCEPTED: u8 = 0x09;
const IMPLEMENTED: u8 = 0x0c;
const CHANGED: u8 = 0x0d;
const INTERIM: u8 = 0x0f;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MediaKey {
    Play,
    Pause,
    Stop,
    Next,
    Previous,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AvrcpEvent {
    Volume(u8, VolumeReply),
    MediaKey(MediaKey),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VolumeReply {
    Interim(u8),
    Changed(u8),
    Set(u8),
    Rejected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VolumeCommand {
    Subscribe,
    Set(u8),
}

pub(crate) struct ControlChannel {
    channel: Channel,
    received: Vec<u8>,
}

impl ControlChannel {
    pub(crate) fn open(address: &CStr, stopping: Arc<AtomicBool>) -> io::Result<Self> {
        let (channel, _) =
            Channel::open(address, AVCTP_PSM, Role::Avrcp(stopping), REQUEST_TIMEOUT).map_err(
                |error| {
                    io::Error::new(error.kind(), format!("open AVRCP control channel: {error}"))
                },
            )?;
        Ok(Self {
            channel,
            received: Vec::new(),
        })
    }

    pub(crate) fn fd(&self) -> BorrowedFd<'_> {
        self.channel.fd()
    }

    pub(crate) fn send(&self, label: u8, request: VolumeCommand) -> io::Result<()> {
        self.channel.send(&encode_volume_command(label, request))
    }

    pub(crate) fn read(&mut self) -> io::Result<()> {
        let mut bytes = [0; 4096];
        let size = match self.channel.read(&mut bytes, None) {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            result => result?,
        };
        if size == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "AVRCP control channel closed",
            ));
        }
        self.received.extend_from_slice(&bytes[..size]);
        Ok(())
    }

    pub(crate) fn next_event(&mut self) -> io::Result<Option<AvrcpEvent>> {
        next_event(&mut self.received, |reply| self.channel.send(reply))
    }
}

fn next_event(
    received: &mut Vec<u8>,
    mut send: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<Option<AvrcpEvent>> {
    while let Some(size) = packet_len(received)? {
        let packet: Vec<_> = received.drain(..size).collect();
        // Framing is independent of the company and AVRCP PDU fragment type.
        if packet.get(5) == Some(&VENDOR_DEPENDENT)
            && (packet[6..9] != BLUETOOTH_SIG || packet[10] & 3 != 0)
        {
            continue;
        }
        if packet[0] & RESPONSE == 0 {
            let (reply, media_key) = answer_peer_command(packet);
            send(&reply)?;
            if let Some(key) = media_key {
                return Ok(Some(AvrcpEvent::MediaKey(key)));
            }
        } else if let Some(reply) = parse_reply(&packet) {
            return Ok(Some(AvrcpEvent::Volume(packet[0] >> 4, reply)));
        }
    }
    Ok(None)
}

fn encode_volume_command(label: u8, request: VolumeCommand) -> Vec<u8> {
    match request {
        VolumeCommand::Subscribe => command(
            label,
            0x03,
            REGISTER_NOTIFICATION,
            &[VOLUME_CHANGED, 0, 0, 0, 0],
        ),
        VolumeCommand::Set(level) => command(label, 0x00, SET_ABSOLUTE_VOLUME, &[level]),
    }
}

fn command(label: u8, ctype: u8, pdu: u8, params: &[u8]) -> Vec<u8> {
    let length = (params.len() as u16).to_be_bytes();
    let mut packet = vec![
        label << 4,
        AVRCP_PROFILE[0],
        AVRCP_PROFILE[1],
        ctype,
        PANEL,
        VENDOR_DEPENDENT,
    ];
    packet.extend_from_slice(&BLUETOOTH_SIG);
    packet.extend_from_slice(&[pdu, 0, length[0], length[1]]);
    packet.extend_from_slice(params);
    packet
}

fn invalid_packet(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

// The Classic XPC descriptor is a byte stream. The supported AV/C opcodes
// carry a fixed operand size or a length field after the single AVCTP header.
fn packet_len(bytes: &[u8]) -> io::Result<Option<usize>> {
    if bytes.len() < 3 {
        return Ok(None);
    }
    if bytes[0] & 0x0c != 0 {
        return Err(invalid_packet(
            "fragmented AVCTP packets are unsupported by Classic XPC framing",
        ));
    }
    if bytes[0] & 1 != 0 {
        if bytes[0] & RESPONSE != 0 {
            return Ok(Some(3));
        }
        return Err(invalid_packet("unexpected AVCTP invalid-profile command"));
    }
    if bytes[1..3] != AVRCP_PROFILE {
        return Err(invalid_packet("unexpected AVCTP profile ID"));
    }
    let Some(&opcode) = bytes.get(5) else {
        return Ok(None);
    };
    let size = match opcode {
        VENDOR_DEPENDENT => {
            let Some(length) = bytes.get(11..13) else {
                return Ok(None);
            };
            13 + usize::from(u16::from_be_bytes([length[0], length[1]]))
        }
        UNIT_INFO | SUBUNIT_INFO => 11,
        PASS_THROUGH => {
            let Some(&length) = bytes.get(7) else {
                return Ok(None);
            };
            8 + usize::from(length)
        }
        _ => {
            return Err(invalid_packet(
                "unsupported AV/C opcode on AVRCP control channel",
            ));
        }
    };
    Ok((bytes.len() >= size).then_some(size))
}

fn parse_pass_through(packet: &[u8]) -> Option<(MediaKey, bool)> {
    if packet.len() < 8 || packet[5] != PASS_THROUGH {
        return None;
    }
    let pressed = packet[6] & 0x80 == 0;
    let key = match packet[6] & 0x7f {
        OP_PLAY => MediaKey::Play,
        OP_PAUSE => MediaKey::Pause,
        OP_STOP => MediaKey::Stop,
        OP_FORWARD => MediaKey::Next,
        OP_BACKWARD => MediaKey::Previous,
        _ => return None,
    };
    Some((key, pressed))
}

fn answer_peer_command(mut packet: Vec<u8>) -> (Vec<u8>, Option<MediaKey>) {
    packet[0] |= RESPONSE;
    if let Some((key, pressed)) = parse_pass_through(&packet) {
        packet[3] = ACCEPTED;
        return (packet, pressed.then_some(key));
    }
    match packet[5] {
        UNIT_INFO => {
            packet[3] = IMPLEMENTED;
            packet[6..].copy_from_slice(&[0x07, PANEL, 0xff, 0xff, 0xff]);
        }
        SUBUNIT_INFO if packet[6] >> 4 == 0 => {
            packet[3] = IMPLEMENTED;
            packet[7..].copy_from_slice(&[PANEL, 0xff, 0xff, 0xff]);
        }
        _ => packet[3] = NOT_IMPLEMENTED,
    }
    (packet, None)
}

fn parse_reply(packet: &[u8]) -> Option<VolumeReply> {
    if packet[0] & 1 != 0 {
        return (packet[1..3] == AVRCP_PROFILE).then_some(VolumeReply::Rejected);
    }
    if packet[5] != VENDOR_DEPENDENT
        || !matches!(packet[9], REGISTER_NOTIFICATION | SET_ABSOLUTE_VOLUME)
    {
        return None;
    }
    let response = packet[3] & 0x0f;
    let params = &packet[13..];
    match (packet[9], response, params) {
        (REGISTER_NOTIFICATION, INTERIM, [VOLUME_CHANGED, volume]) => {
            Some(VolumeReply::Interim(volume & MAX_VOLUME))
        }
        (REGISTER_NOTIFICATION, CHANGED, [VOLUME_CHANGED, volume]) => {
            Some(VolumeReply::Changed(volume & MAX_VOLUME))
        }
        (REGISTER_NOTIFICATION, INTERIM | CHANGED, [event, ..]) if *event != VOLUME_CHANGED => None,
        (SET_ABSOLUTE_VOLUME, ACCEPTED, [volume]) => Some(VolumeReply::Set(volume & MAX_VOLUME)),
        // Framing is intact. Fail only the matching volume transaction so
        // the next packet can still deliver a media key.
        _ => Some(VolumeReply::Rejected),
    }
}

#[cfg(test)]
#[expect(
    clippy::unwrap_used,
    reason = "each remaining reply in the fixture must contain a complete packet"
)]
mod tests {
    use super::*;

    #[test]
    fn encodes_avrcp_absolute_volume_and_notification_commands() {
        assert_eq!(
            encode_volume_command(4, VolumeCommand::Set(79)),
            [
                0x40, 0x11, 0x0e, 0x00, 0x48, 0x00, 0x00, 0x19, 0x58, 0x50, 0, 0, 1, 79
            ],
        );
        assert_eq!(
            encode_volume_command(3, VolumeCommand::Subscribe),
            [
                0x30, 0x11, 0x0e, 0x03, 0x48, 0x00, 0x00, 0x19, 0x58, 0x31, 0, 0, 5, 0x0d, 0, 0, 0,
                0
            ],
        );
    }

    #[test]
    fn frames_split_and_coalesced_avrcp_volume_replies() -> io::Result<()> {
        let interim = [
            0x32, 0x11, 0x0e, 0x0f, 0x48, 0, 0, 0x19, 0x58, 0x31, 0, 0, 2, 0x0d, 79,
        ];
        let changed = [
            0x32, 0x11, 0x0e, 0x0d, 0x48, 0, 0, 0x19, 0x58, 0x31, 0, 0, 2, 0x0d, 83,
        ];
        let accepted = [
            0x42, 0x11, 0x0e, 0x09, 0x48, 0, 0, 0x19, 0x58, 0x50, 0, 0, 1, 80,
        ];

        for end in 0..interim.len() {
            assert_eq!(packet_len(&interim[..end])?, None);
        }
        let mut received = [interim.as_slice(), &changed, &accepted].concat();
        for reply in [
            VolumeReply::Interim(79),
            VolumeReply::Changed(83),
            VolumeReply::Set(80),
        ] {
            let length = packet_len(&received)?.unwrap();
            assert_eq!(parse_reply(&received[..length]), Some(reply));
            received.drain(..length);
        }
        assert!(received.is_empty());
        Ok(())
    }

    #[test]
    fn skips_unrelated_and_fragmented_vendor_packets_before_a_media_key() -> io::Result<()> {
        let mut vendor = command(1, ACCEPTED, SET_ABSOLUTE_VOLUME, &[78]);
        vendor[0] |= RESPONSE;
        vendor[8] = 0xff;
        let mut received = vendor[..12].to_vec();
        assert_eq!(
            next_event(&mut received, |_| panic!("unexpected reply"))?,
            None
        );
        received.extend_from_slice(&vendor[12..]);
        vendor[8] = BLUETOOTH_SIG[2];
        for fragment in [1, 2, 3] {
            vendor[10] = fragment;
            received.extend_from_slice(&vendor);
        }
        let mut unrelated = command(2, CHANGED, REGISTER_NOTIFICATION, &[0x01, 1]);
        unrelated[0] |= RESPONSE;
        received.extend(unrelated);
        received.extend([0x03, 0x12, 0x34]);
        let mut rejected = command(3, NOT_IMPLEMENTED, REGISTER_NOTIFICATION, &[]);
        rejected[0] |= RESPONSE;
        received.extend(rejected);
        let mut malformed = command(4, ACCEPTED, SET_ABSOLUTE_VOLUME, &[]);
        malformed[0] |= RESPONSE;
        received.extend(malformed);
        received.extend([0x50, 0x11, 0x0e, 0, PANEL, PASS_THROUGH, OP_PLAY, 0]);
        assert_eq!(
            next_event(&mut received, |_| panic!("unexpected reply"))?,
            Some(AvrcpEvent::Volume(3, VolumeReply::Rejected))
        );
        assert_eq!(
            next_event(&mut received, |_| panic!("unexpected reply"))?,
            Some(AvrcpEvent::Volume(4, VolumeReply::Rejected))
        );
        let event = next_event(&mut received, |reply| {
            assert_eq!(reply[5], PASS_THROUGH);
            Ok(())
        })?;
        assert_eq!(event, Some(AvrcpEvent::MediaKey(MediaKey::Play)));
        assert!(received.is_empty());
        Ok(())
    }

    #[test]
    fn accepts_avrcp_pass_through_media_keys_and_emits_on_press_only() -> io::Result<()> {
        let press_play = vec![0x50, 0x11, 0x0e, 0x00, 0x48, PASS_THROUGH, OP_PLAY, 0x00];
        let release_play = vec![
            0x60,
            0x11,
            0x0e,
            0x00,
            0x48,
            PASS_THROUGH,
            OP_PLAY | 0x80,
            0x00,
        ];
        let press_next = vec![0x70, 0x11, 0x0e, 0x00, 0x48, PASS_THROUGH, OP_FORWARD, 0x00];

        assert_eq!(packet_len(&press_play)?, Some(8));
        let (reply, key) = answer_peer_command(press_play);
        assert_eq!(reply[0], 0x52);
        assert_eq!(reply[3], ACCEPTED);
        assert_eq!(key, Some(MediaKey::Play));

        let (reply, key) = answer_peer_command(release_play);
        assert_eq!(reply[3], ACCEPTED);
        assert_eq!(key, None);

        let (reply, key) = answer_peer_command(press_next);
        assert_eq!(reply[3], ACCEPTED);
        assert_eq!(key, Some(MediaKey::Next));
        Ok(())
    }
}
