//! Entry point for the isolated CoreBluetooth channel owner.
use super::{session, spi::Peer};
use crate::{audio::has_device_uid_prefix, run_loop};
use rustix::net::{RecvFlags, recv};
use std::{
    io::{self, Read, Write},
    os::{fd::AsFd, unix::net::UnixStream},
    time::{Duration, Instant},
};

pub(crate) fn run_channel_owner(address: &str, psm: u16, takeover: bool) -> io::Result<()> {
    let control = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    control.peer_addr()?;
    let result = objc2::rc::autoreleasepool(|_| serve(&control, address, psm, takeover));
    let Err(error) = result else { return Ok(()) };
    if check_parent(&control).is_err() {
        return Ok(());
    }
    // The parent can cancel between the last check and the error reply.
    match session::send_failure(&control, &error) {
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::NotConnected
            ) =>
        {
            Ok(())
        }
        result => result,
    }
}

fn serve(mut control: &UnixStream, address: &str, psm: u16, takeover: bool) -> io::Result<()> {
    if !matches!((psm, takeover), (0x19, _) | (0x17, false)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid Classic channel role",
        ));
    }
    let check_owner = move || check_parent(control);
    let prefix = crate::bluetooth::device_address(address);
    let mut peer = Peer::lookup(address, check_owner)?;
    if takeover {
        let mut published = has_device_uid_prefix(&prefix)?;
        if !published && !peer.connected()? {
            check_owner()?;
            control.write_all(&[session::PUBLISH])?;
            peer.connect()?;
            wait_for_audio_device(&prefix, true, check_owner)?;
            published = true;
        }
        if published {
            check_owner()?;
            control.write_all(&[session::RELEASE])?;
            peer.cancel()?;
            wait_for_audio_device(&prefix, false, check_owner)?;
        }
    }
    check_owner()?;
    control.write_all(&[session::OPEN])?;
    let channel = peer.open(psm, check_owner)?;
    session::send_channel(control, channel.socket.as_fd(), channel.mtu)?;
    // Only the duplicate used for SCM_RIGHTS can close now. The framework
    // reference lives until the control connection closes.
    drop(channel.socket);
    // CoreBluetooth runs on its own serial queue. Once the socket has been
    // transferred the only event for this thread is EOF from the parent.
    let _ = control.read_exact(&mut [0]);
    Ok(())
}

// The control socket carries data only towards the parent. EOF means that
// the parent stopped or exited while the framework still owned the channel.
fn check_parent(control: &UnixStream) -> io::Result<()> {
    loop {
        match recv(
            control,
            &mut [0u8; 1],
            RecvFlags::DONTWAIT | RecvFlags::PEEK,
        ) {
            Err(rustix::io::Errno::AGAIN) => return Ok(()),
            Err(rustix::io::Errno::INTR) => continue,
            Err(error) => return Err(error.into()),
            Ok(_) => return Err(io::ErrorKind::BrokenPipe.into()),
        }
    }
}

fn wait_for_audio_device(
    prefix: &str,
    published: bool,
    check_owner: impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    // The parent owns the channel-open deadline, including takeover.
    while has_device_uid_prefix(prefix)? != published {
        check_owner()?;
        run_loop::wait_until(Instant::now() + Duration::from_millis(20));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_detects_playback_shutdown_without_waiting_for_data() -> io::Result<()> {
        let (control, parent) = UnixStream::pair()?;
        check_parent(&control)?;
        parent.shutdown(std::net::Shutdown::Write)?;
        assert!(
            check_parent(&control).is_err_and(|error| error.kind() == io::ErrorKind::BrokenPipe)
        );
        Ok(())
    }
}
