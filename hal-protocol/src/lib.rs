use std::ffi::CStr;

pub const DRIVER_BUNDLE_ID: &CStr = c"dev.ldac-mac.output.driver";
pub const DEVICE_UID: &CStr = c"dev.ldac-mac.output.device";

// A reader renews or releases its lease with a nonzero or zero CFNumber.
pub const READER_LEASE: u32 = u32::from_be_bytes(*b"aptc");
pub const READER_HEARTBEAT_NS: u64 = 2_000_000_000;

// The qualifier is a signed CFNumber sample cursor. The returned CFData
// contains a ChunkHeader followed by interleaved native f32 samples.
pub const PCM_CHUNK: u32 = u32::from_be_bytes(*b"aptd");
pub const MAX_CHUNK_FRAMES: u64 = 16_384;
pub const SAMPLE_RATE: f64 = 48_000.0;
pub const SUPPORTED_SAMPLE_RATES: [f64; 4] = [44_100.0, 48_000.0, 88_200.0, 96_000.0];
pub const CHANNELS: u32 = 2;
pub const FRAME_BYTES: usize = size_of::<[f32; CHANNELS as usize]>();

#[repr(C)]
pub struct ChunkHeader {
    pub generation: u64,
    pub start_sample: u64,
    pub frames: u32,
    pub channels: u32,
    pub sample_rate: f64,
}

pub const HARDWARE_VOLUME_PROPERTY: u32 = u32::from_be_bytes(*b"ldhv");
pub const VOLUME_CHANGED: i32 = u32::from_be_bytes(*b"ldvc") as i32;
pub const MAX_HARDWARE_VOLUME: i32 = 127;
pub const RELEASE_HARDWARE_VOLUME: i32 = -1;

// Custom property on the plugin object: CFNumber (i32) output latency in tenths of a ms.
// Zero restores the driver's default latency (250 ms).
pub const OUTPUT_LATENCY_TENTHS_MS: u32 = u32::from_be_bytes(*b"ldlt");
pub const DEFAULT_LATENCY_TENTHS_MS: i32 = 2_500;

// The commit returns VOLUME_CHANGED if the standard scalar has changed.
// RELEASE_HARDWARE_VOLUME ignores expected_scalar and restores software volume.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct HardwareVolumeUpdate {
    pub expected_scalar: f32,
    pub confirmed_level: i32,
}
