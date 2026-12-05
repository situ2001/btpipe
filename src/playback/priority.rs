use std::io;

pub(super) fn raise_stream_thread_priority() -> io::Result<()> {
    // SAFETY: SCHED_OTHER is a valid POSIX scheduler policy on macOS.
    let priority = unsafe { libc::sched_get_priority_max(libc::SCHED_OTHER) };
    if priority == -1 {
        return Err(io::Error::other(format!(
            "could not get the maximum time-sharing priority: {}",
            io::Error::last_os_error()
        )));
    }
    // SAFETY: sched_param contains an integer and reserved bytes, which may be zero.
    let mut params = unsafe { std::mem::zeroed::<libc::sched_param>() };
    params.sched_priority = priority;
    // SAFETY: The calling pthread is live, and params holds a valid SCHED_OTHER priority.
    let status =
        unsafe { libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_OTHER, &params) };
    if status != 0 {
        return Err(io::Error::other(format!(
            "could not set the stream thread's time-sharing priority: {}",
            io::Error::from_raw_os_error(status)
        )));
    }
    Ok(())
}
