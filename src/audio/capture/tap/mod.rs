mod buffer;
mod device;

use self::{
    buffer::{ConverterInput, backlog_frames, drain_all, read_direct, read_input, trim_backlog},
    device::{AggregateDevice, IoProc, RateListener, TapObject},
};
use crate::audio::{convert::Converter, core_audio::status_error, pcm::BlockBuffer};
use coreaudio_sys::OSStatus;
use objc2::rc::autoreleasepool;
use rtrb::RingBuffer;
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tracing::debug;

type StereoFrame = [f32; 2];

const RING_SECONDS: f64 = 0.4;
const MAX_BACKLOG_SECONDS: f64 = 0.2;
const TARGET_BACKLOG_SECONDS: f64 = 0.04;
const MIN_RING_RATE_HZ: f64 = 96_000.0;

pub(super) struct ProcessTap {
    // Stop callbacks before destroying the aggregate device and tap.
    _io: IoProc,
    _rate_listener: RateListener,
    aggregate: AggregateDevice,
    _tap: TapObject,
    converter: Option<Converter>,
    input_rate: f64,
    output_rate: f64,
    rate_changed: Arc<AtomicBool>,
    reported_rate_change: bool,
    overflowed: Arc<AtomicBool>,
    input: ConverterInput,
}

impl ProcessTap {
    pub(super) fn open(output_rate: f64) -> io::Result<Self> {
        let (tap, aggregate) = autoreleasepool(|_| {
            let (tap, description) = TapObject::create()?;
            tap.check_format()?;
            Ok::<_, io::Error>((tap, AggregateDevice::create(&description)?))
        })?;
        let input_rate = aggregate.sample_rate()?;
        let converter = converter_for_rates(input_rate, output_rate)
            .map_err(|status| status_error("create PCM converter", status))?;
        let rate_changed = Arc::new(AtomicBool::new(false));
        let rate_listener = RateListener::start(aggregate.0, Arc::clone(&rate_changed))?;
        // Size the ring for up to 400 ms even if the tap switches up to 96 kHz.
        let capacity = (input_rate.max(MIN_RING_RATE_HZ) * RING_SECONDS).ceil() as usize;
        let (producer, consumer) = RingBuffer::new(capacity);
        let overflowed = Arc::new(AtomicBool::new(false));
        let input = ConverterInput::new(consumer);
        let io = IoProc::start(aggregate.0, producer, Arc::clone(&overflowed))?;
        Ok(Self {
            _io: io,
            _rate_listener: rate_listener,
            aggregate,
            _tap: tap,
            converter,
            input_rate,
            output_rate,
            rate_changed,
            reported_rate_change: false,
            overflowed,
            input,
        })
    }

    pub(super) fn input_rate_hz(&self) -> u32 {
        self.input_rate.round() as u32
    }

    pub(super) fn take_rate_changed(&mut self) -> Option<u32> {
        std::mem::take(&mut self.reported_rate_change).then(|| self.input_rate_hz())
    }

    pub(super) fn set_rate(&mut self, output_rate: f64) -> io::Result<()> {
        self.output_rate = output_rate;
        self.converter = converter_for_rates(self.input_rate, output_rate)
            .map_err(|status| status_error("create PCM converter", status))?;
        Ok(())
    }

    pub(super) fn discard_buffered(&mut self) -> Result<(), OSStatus> {
        self.overflowed.store(false, Ordering::Release);
        drain_all(&mut self.input.consumer);
        if let Some(converter) = &mut self.converter {
            converter.reset()?;
        }
        Ok(())
    }

    fn prepare(&mut self) -> Result<bool, OSStatus> {
        let mut discontinuity = false;
        if self.rate_changed.swap(false, Ordering::AcqRel) {
            let new_rate = self.aggregate.sample_rate_status()?;
            if (new_rate - self.input_rate).abs() >= 0.5 {
                self.input_rate = new_rate;
                self.converter = converter_for_rates(self.input_rate, self.output_rate)?;
                let _ = drain_all(&mut self.input.consumer);
                self.overflowed.store(false, Ordering::Release);
                self.reported_rate_change = true;
                debug!(
                    input_rate = new_rate,
                    output_rate = self.output_rate,
                    "Process Tap sample rate changed"
                );
                discontinuity = true;
            }
        }
        let overflowed = self.overflowed.swap(false, Ordering::AcqRel);
        let max_backlog = backlog_frames(self.input_rate, MAX_BACKLOG_SECONDS);
        let target_backlog = backlog_frames(self.input_rate, TARGET_BACKLOG_SECONDS);
        let threshold = if overflowed {
            target_backlog
        } else {
            max_backlog
        };
        if trim_backlog(&mut self.input.consumer, threshold, target_backlog) > 0 {
            if let Some(converter) = &mut self.converter {
                converter.reset()?;
            }
            discontinuity = true;
        }
        Ok(discontinuity)
    }

    pub(super) fn read(&mut self, buffer: &mut BlockBuffer) -> Result<u32, OSStatus> {
        if self.prepare()? {
            buffer.mark_discontinuity();
        }
        let stereo = buffer.remaining();
        match &mut self.converter {
            Some(converter) => {
                // SAFETY: read_input expects ConverterInput and retains its staging
                // data through the next callback.
                unsafe { converter.read(stereo, &mut self.input, Some(read_input)) }
            }
            None => Ok(read_direct(&mut self.input.consumer, stereo)),
        }
    }
}

fn converter_for_rates(input_rate: f64, output_rate: f64) -> Result<Option<Converter>, OSStatus> {
    if (input_rate - output_rate).abs() < 0.5 {
        return Ok(None);
    }
    Converter::new(input_rate, output_rate).map(Some)
}
