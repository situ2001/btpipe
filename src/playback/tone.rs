use super::{
    Event, OutputOptions, StreamConfig,
    lifecycle::Lifecycle,
    link::PlaybackLink,
    pipeline::{Output, time_for_samples},
};
use crate::{
    audio::{
        encoder::ldac::{Bitrate, BitrateMode},
        pcm::{FRAMES_PER_BLOCK, SAMPLE_RATE, SAMPLES_PER_BLOCK},
    },
    stream_wake::{self, StreamWake},
};
use std::{
    f64::consts::TAU,
    io,
    time::{Duration, Instant},
};

pub(crate) fn play_test_tone(
    query: &str,
    takeover: bool,
    options: OutputOptions,
    report: &mut dyn FnMut(Event),
) -> io::Result<()> {
    let wake = stream_wake::watch_stop()?;
    play(query, takeover, options, report, &wake).or_else(super::finish_on_stop)
}

fn play(
    query: &str,
    takeover: bool,
    options: OutputOptions,
    report: &mut dyn FnMut(Event),
    wake: &StreamWake,
) -> io::Result<()> {
    const TONE_FRAMES: usize = 2 * SAMPLE_RATE as usize;
    const TONE_HZ: f64 = 440.0;
    const AMPLITUDE: f32 = 0.2;

    report(Event::Connecting);
    let mut lifecycle = Lifecycle::new();
    let mut link = PlaybackLink::connect(query, takeover, || {
        lifecycle.connected();
        report(Event::Negotiating);
    })?;
    let config = StreamConfig {
        bitrate: BitrateMode::Fixed(Bitrate::DEFAULT),
        ..StreamConfig::default()
    };
    let sent = link.with_stream(config, report, |media, encoder, _, _, report| {
        let mut driver = media.drive(wake)?;
        let mut output = Output::new(
            config,
            encoder,
            report,
            Duration::ZERO,
            options,
            None,
            &mut lifecycle,
        );
        let phase_per_frame = TAU * TONE_HZ / f64::from(SAMPLE_RATE);
        let start = Instant::now();
        let mut block = [0.0; SAMPLES_PER_BLOCK];
        for first_frame in (0..TONE_FRAMES).step_by(FRAMES_PER_BLOCK) {
            for (offset, frame) in block.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let phase = (first_frame + offset) as f64 * phase_per_frame;
                *frame = [phase.sin() as f32 * AMPLITUDE; 2];
            }
            driver.wait_until(start + time_for_samples(first_frame as u64, config.sample_rate))?;
            stream_wake::check_stop()?;
            output.send_tone_block(&mut driver, &mut block)?;
        }
        driver.wait_until(start + time_for_samples(TONE_FRAMES as u64, config.sample_rate))?;
        Ok(output.sent_duration())
    })?;
    report(Event::Closed { sent });
    Ok(())
}
