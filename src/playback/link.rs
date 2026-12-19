use super::{Event, StreamConfig, pipeline::DelayReport};
use crate::{
    audio::{
        encoder::ldac::{ChannelMode, StreamEncoder},
        pcm::SampleRate,
    },
    bluetooth::{
        self, Backend, Device,
        avdtp::{Media, Session, Sink},
    },
    stream_wake,
};
use std::io;
use tracing::debug;

pub(super) struct PlaybackLink {
    device: Device,
    session: Session,
    sinks: Vec<Sink>,
}

impl PlaybackLink {
    pub(super) fn connect(
        query: &str,
        backend: Backend,
        report: &mut dyn FnMut(Event),
    ) -> io::Result<Self> {
        report(Event::Connecting);
        let device = bluetooth::paired_device(query)?;
        stream_wake::check_stop()?;
        let mut session = Session::connect(&device, backend)?;
        stream_wake::check_stop()?;
        report(Event::Negotiating);
        let sinks = session.sinks()?;
        stream_wake::check_stop()?;
        Ok(Self {
            device,
            session,
            sinks,
        })
    }

    pub(super) fn available_rates(&self) -> Vec<SampleRate> {
        SampleRate::OPTIONS
            .into_iter()
            .filter(|&rate| {
                self.sinks
                    .iter()
                    .any(|sink| !sink.busy && sink.supports_stereo(rate))
            })
            .collect()
    }

    pub(super) fn available_channel_modes(&self) -> Vec<ChannelMode> {
        ChannelMode::OPTIONS
            .into_iter()
            .filter(|&mode| {
                self.sinks
                    .iter()
                    .any(|sink| !sink.busy && sink.supports_mode(mode))
            })
            .collect()
    }

    pub(super) fn with_stream<T>(
        &mut self,
        config: StreamConfig,
        report: &mut dyn FnMut(Event),
        play: impl FnOnce(
            &mut Media<'_>,
            StreamEncoder,
            &Device,
            DelayReport,
            &mut dyn FnMut(Event),
        ) -> io::Result<T>,
    ) -> io::Result<T> {
        let rate = config.sample_rate;
        let channel_mode = config.channel_mode;
        let mut supported = self
            .sinks
            .iter()
            .filter(|sink| sink.supports(rate, channel_mode))
            .peekable();
        if supported.peek().is_none() {
            return Err(io::Error::other(format!(
                "headset did not advertise {} LDAC at {} Hz",
                channel_mode.label(),
                rate.hz()
            )));
        }
        let sink = supported.find(|sink| !sink.busy).ok_or_else(|| {
            io::Error::other("the LDAC endpoint is in use; stop other playback and try again")
        })?;
        let device = &self.device;
        self.session
            .with_media(sink, device, rate, channel_mode, |media| {
                let encoder = StreamEncoder::new(
                    media.mtu(),
                    rate,
                    channel_mode,
                    config.bit_depth,
                    config.bitrate,
                )?;
                let target_kbps = encoder.target_kbps();
                media.resume()?;
                debug!(
                    seid = sink.number(),
                    media_mtu = media.mtu(),
                    sample_rate = rate.hz(),
                    channel_mode = channel_mode.label(),
                    initial_kbps = target_kbps,
                    adaptive = config.bitrate.is_auto(),
                    "LDAC stream started"
                );
                report(Event::Configured {
                    device: device.name.clone(),
                    target_kbps,
                    config,
                    endpoint: sink.number(),
                    media_mtu: media.mtu(),
                });
                let mut delay = DelayReport::default();
                delay.flush(media.take_delay_report(), None, report);
                play(media, encoder, device, delay, report)
            })
    }
}
