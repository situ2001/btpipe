use objc2::rc::autoreleasepool;
use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSRunLoop};
use std::{thread, time::Instant};

pub(crate) fn wait_until(deadline: Instant) {
    autoreleasepool(|_| {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let date = NSDate::dateWithTimeIntervalSinceNow(remaining.as_secs_f64());
        // SAFETY: Foundation provides the default mode for the lifetime of the process.
        let mode = unsafe { NSDefaultRunLoopMode };
        if !NSRunLoop::currentRunLoop().runMode_beforeDate(mode, &date) {
            thread::sleep(deadline.saturating_duration_since(Instant::now()));
        }
    });
}
