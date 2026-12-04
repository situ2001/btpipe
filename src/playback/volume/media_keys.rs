use crate::bluetooth::avrcp::MediaKey;
use std::{ffi::c_void, ptr, sync::OnceLock};
use tracing::debug;

const MEDIA_REMOTE_PATH: &[u8] =
    b"/System/Library/PrivateFrameworks/MediaRemote.framework/MediaRemote\0";
const SEND_COMMAND_SYMBOL: &[u8] = b"MRMediaRemoteSendCommand\0";

// MRCommand values from macOS MediaRemote.framework.
const MR_TOGGLE_PLAY_PAUSE: u32 = 2;
const MR_STOP: u32 = 3;
const MR_NEXT_TRACK: u32 = 4;
const MR_PREVIOUS_TRACK: u32 = 5;

type SendCommandFn = unsafe extern "C" fn(u32, *const c_void) -> u8;

static SEND_COMMAND: OnceLock<Option<SendCommandFn>> = OnceLock::new();

fn send_command_fn() -> Option<SendCommandFn> {
    *SEND_COMMAND.get_or_init(|| {
        // SAFETY: MEDIA_REMOTE_PATH and SEND_COMMAND_SYMBOL are NUL-terminated C strings.
        // We never unload the system framework, so the returned function pointer remains valid.
        unsafe {
            let handle = libc::dlopen(
                MEDIA_REMOTE_PATH.as_ptr().cast(),
                libc::RTLD_LAZY | libc::RTLD_LOCAL,
            );
            if handle.is_null() {
                return None;
            }
            let symbol = libc::dlsym(handle, SEND_COMMAND_SYMBOL.as_ptr().cast());
            if symbol.is_null() {
                return None;
            }
            Some(std::mem::transmute::<*mut c_void, SendCommandFn>(symbol))
        }
    })
}

pub(super) fn dispatch(key: MediaKey) {
    let command = match key {
        // Map both Play and Pause to TogglePlayPause because headsets without
        // host playback-status notifications often send PLAY on every double-tap.
        MediaKey::Play | MediaKey::Pause => MR_TOGGLE_PLAY_PAUSE,
        MediaKey::Stop => MR_STOP,
        MediaKey::Next => MR_NEXT_TRACK,
        MediaKey::Previous => MR_PREVIOUS_TRACK,
    };
    let Some(send_command) = send_command_fn() else {
        return;
    };
    // SAFETY: MRMediaRemoteSendCommand accepts a MRCommand enum and nullable CFDictionaryRef.
    let sent = unsafe { send_command(command, ptr::null()) };
    debug!(?key, command, sent = sent != 0, "Forwarded AVRCP media key");
}
