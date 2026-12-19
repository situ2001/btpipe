use std::io::{self, ErrorKind};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Failure {
    Other,
    Transport,
    Closed,
}

// The channel owner sends the table index. A transport timeout allows
// reconnect, but only a closed signaling channel rules out sending CLOSE.
const ERRORS: &[(ErrorKind, Failure)] = &[
    (ErrorKind::Other, Failure::Other),
    (ErrorKind::PermissionDenied, Failure::Other),
    (ErrorKind::Unsupported, Failure::Other),
    (ErrorKind::InvalidData, Failure::Other),
    (ErrorKind::InvalidInput, Failure::Other),
    (ErrorKind::NotFound, Failure::Other),
    (ErrorKind::Interrupted, Failure::Other),
    (ErrorKind::TimedOut, Failure::Transport),
    (ErrorKind::NotConnected, Failure::Closed),
    (ErrorKind::BrokenPipe, Failure::Closed),
    (ErrorKind::ConnectionAborted, Failure::Closed),
    (ErrorKind::ConnectionReset, Failure::Closed),
    (ErrorKind::ConnectionRefused, Failure::Transport),
    (ErrorKind::HostUnreachable, Failure::Transport),
    (ErrorKind::NetworkUnreachable, Failure::Transport),
    (ErrorKind::NetworkDown, Failure::Transport),
    (ErrorKind::UnexpectedEof, Failure::Closed),
    (ErrorKind::WriteZero, Failure::Closed),
    (ErrorKind::WouldBlock, Failure::Transport),
];

pub(super) fn encode(kind: ErrorKind) -> u8 {
    ERRORS
        .iter()
        .position(|&(entry, _)| entry == kind)
        .unwrap_or(0) as u8
}

pub(super) fn decode(code: u8) -> Option<ErrorKind> {
    ERRORS.get(usize::from(code)).map(|&(kind, _)| kind)
}

fn failure(error: &io::Error) -> Failure {
    ERRORS[usize::from(encode(error.kind()))].1
}

pub(crate) fn transport_failed(error: &io::Error) -> bool {
    failure(error) != Failure::Other
}

pub(super) fn signaling_closed(error: &io::Error) -> bool {
    failure(error) == Failure::Closed
}
