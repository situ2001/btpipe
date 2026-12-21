//! Entry point for the isolated CoreBluetooth channel owner.
use super::{
    session,
    setup::{Action, Event, Setup},
    spi::{Channel, OpenOutcome, Peer},
};
use crate::{audio::has_device_uid_prefix, run_loop, workarounds::NativeWarmup};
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
    let (_peer, channel) = open_channel(control, address, psm, takeover)?;
    session::send_channel(control, channel.socket.as_fd(), channel.mtu)?;
    // Only the duplicate used for SCM_RIGHTS can close now. The framework
    // reference lives until the control connection closes.
    drop(channel.socket);
    // CoreBluetooth runs on its own serial queue. Once the socket has been
    // transferred the only event for this thread is EOF from the parent.
    let _ = control.read_exact(&mut [0]);
    Ok(())
}

fn open_channel(
    mut control: &UnixStream,
    address: &str,
    psm: u16,
    takeover: bool,
) -> io::Result<(Peer, Channel)> {
    let check_owner = move || check_parent(control);
    let prefix = crate::bluetooth::device_address(address);
    let published = || has_device_uid_prefix(&prefix);
    let mut setup = Setup::new();
    loop {
        let mut peer = Peer::lookup(address, check_owner)?;
        let mut event = if takeover {
            let disconnected = peer.disconnected()?;
            let published = published()?;
            tracing::debug!(psm, disconnected, published, "Classic takeover peer");
            Event::Observed {
                disconnected,
                published,
            }
        } else {
            Event::Direct
        };
        loop {
            check_owner()?;
            let action = setup.next(event);
            tracing::debug!(psm, ?event, ?action, "Classic channel setup");
            event = match action {
                Action::Lookup {} => {
                    // A disconnected CBClassicPeer drops subsequent L2CAP_OPENED
                    // replies. Drop it and its manager before the next lookup.
                    tracing::debug!(psm, "Resetting Classic takeover with a fresh peer");
                    break;
                }
                Action::Disconnect {} => {
                    control.write_all(&[session::DISCONNECT])?;
                    peer.cancel()?;
                    wait_for_release(
                        check_owner,
                        || Ok(!peer.disconnected()? || published()?),
                        || {},
                    )?;
                    Event::Disconnected
                }
                Action::Connect {} => {
                    control.write_all(&[session::PUBLISH])?;
                    peer.connect_and_wait_for_publication(check_owner, published)?
                }
                Action::Release {} => {
                    control.write_all(&[session::RELEASE])?;
                    let mut warmup = NativeWarmup::start(&prefix, check_owner)?;
                    peer.cancel()?;
                    let release_started = Instant::now();
                    wait_for_release(check_owner, published, || {
                        warmup.stop_if_release_elapsed(release_started.elapsed());
                    })?;
                    warmup.stop();
                    Event::Released
                }
                Action::Open { .. } => {
                    control.write_all(&[session::OPEN])?;
                    match peer.open(psm, check_owner)? {
                        OpenOutcome::Channel(channel) => return Ok((peer, channel)),
                        OpenOutcome::Failed(reason) => Event::Failed(reason),
                    }
                }
                Action::Fail { reason } => return Err(reason.error(psm)),
            };
        }
    }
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

fn wait_for_release(
    check_owner: impl Fn() -> io::Result<()>,
    mut pending: impl FnMut() -> io::Result<bool>,
    mut on_wait: impl FnMut(),
) -> io::Result<()> {
    // The parent owns one deadline across all setup actions and peer resets.
    loop {
        check_owner()?;
        if !pending()? {
            return Ok(());
        }
        on_wait();
        run_loop::wait_until(Instant::now() + Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parent_stop_interrupts_lookup_and_release() -> io::Result<()> {
        let (control, parent) = UnixStream::pair()?;
        check_parent(&control)?;
        parent.shutdown(std::net::Shutdown::Write)?;
        let stopped = || check_parent(&control);
        assert!(stopped().is_err_and(|error| error.kind() == io::ErrorKind::BrokenPipe));
        let lookup = open_channel(&control, "", 25, true);
        assert!(lookup.is_err_and(|error| error.kind() == io::ErrorKind::BrokenPipe));
        let release = wait_for_release(stopped, || panic!("polled Core Audio after stop"), || {});
        assert!(release.is_err_and(|error| error.kind() == io::ErrorKind::BrokenPipe));
        Ok(())
    }
}
