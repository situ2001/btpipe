use crate::bluetooth::avrcp::MediaKey;
use block2::Block;
use objc2::{
    msg_send,
    rc::{Retained, autoreleasepool},
    runtime::{AnyClass, NSObject},
    sel,
};
use std::sync::LazyLock;
use tracing::debug;

// MRCommand values from macOS MediaRemote.framework.
const MR_TOGGLE_PLAY_PAUSE: u32 = 2;
const MR_STOP: u32 = 3;
const MR_NEXT_TRACK: u32 = 4;
const MR_PREVIOUS_TRACK: u32 = 5;

type Completion = Block<dyn Fn(*mut NSObject)>;

static CONTROLLER_CLASS: LazyLock<Option<&AnyClass>> = LazyLock::new(|| {
    let path = c"/System/Library/PrivateFrameworks/MediaRemote.framework/MediaRemote";
    // SAFETY: Keep the framework loaded for the lifetime of its Objective-C classes.
    let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
    if handle.is_null() {
        return None;
    }
    let class = AnyClass::get(c"MRNowPlayingController")?;
    class
        .metaclass()
        .verify_sel::<(), *mut NSObject>(sel!(localRouteController))
        .ok()?;
    Some(class)
});

thread_local! {
    // Keep the controller on the AVRCP worker that created it.
    static CONTROLLER: Option<Retained<NSObject>> = local_route_controller();
}

fn local_route_controller() -> Option<Retained<NSObject>> {
    let class = (*CONTROLLER_CLASS)?;
    // SAFETY: The checked factory returns a nullable Objective-C object.
    let controller: Option<Retained<NSObject>> = unsafe { msg_send![class, localRouteController] };
    let controller = controller?;
    controller
        .class()
        .verify_sel::<(u32, *mut NSObject, &Completion), ()>(sel!(sendCommand:options:completion:))
        .ok()?;
    Some(controller)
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
    autoreleasepool(|_| {
        CONTROLLER.with(|controller| {
            let Some(controller) = controller.as_deref() else {
                return;
            };
            // SAFETY: The verified selector accepts nil options and completion on macOS 27.3.
            unsafe {
                let _: () = msg_send![
                    controller,
                    sendCommand: command,
                    options: None::<&NSObject>,
                    completion: None::<&Completion>,
                ];
            }
            debug!(?key, command, "Forwarded AVRCP media key");
        });
    });
}
