mod client;
mod daemon;
mod install;
mod interfaces;

pub(crate) use client::Suppressor;
pub(crate) use daemon::run_daemon;
pub(crate) use install::{Action, Status, apply, status};

use std::{io, time::Duration};

const SOCKET: &str = "/var/run/dev.btpipe.awdl.sock";
const VERSION: &[u8] = b"v1\n";

fn poll(descriptors: &mut [libc::pollfd], timeout: Option<Duration>) -> io::Result<usize> {
    let millis = timeout.map_or(-1, |delay| delay.as_nanos().div_ceil(1_000_000) as i32);
    // SAFETY: poll only accesses the live, writable slice for the supplied length.
    let count = unsafe {
        libc::poll(
            descriptors.as_mut_ptr(),
            descriptors.len() as libc::nfds_t,
            millis,
        )
    };
    if count < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(count as usize)
}
