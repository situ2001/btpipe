mod contract;
mod lifecycle;
mod link;
mod pipeline;
mod priority;
mod remote;
mod system;
pub(crate) mod telemetry;
mod tone;

pub(crate) use contract::{
    Control, Event, OutputOptions, StreamConfig, StreamOptions, VolumeState,
};
pub(crate) use system::stream_system_audio;
pub(crate) use tone::play_test_tone;

fn finish_on_stop(error: std::io::Error) -> std::io::Result<()> {
    if error.kind() == std::io::ErrorKind::Interrupted && crate::stream_wake::stopping() {
        Ok(())
    } else {
        Err(error)
    }
}
