mod transactions;

use crate::bluetooth::avrcp::{MAX_VOLUME, VolumeCommand, VolumeReply};
use std::{io, time::Instant};
use tracing::info;
use transactions::Transactions;

pub(super) trait VolumeIo {
    fn scalar(&self) -> io::Result<f32>;

    /// Returns false when the local scalar no longer matches the expected value.
    fn commit(&mut self, expected: f32, level: u8) -> io::Result<bool>;

    /// Returns the time at which the complete command was sent.
    fn send(&mut self, label: u8, command: VolumeCommand) -> io::Result<Instant>;
}

pub(super) struct VolumeSession {
    transactions: Transactions,
    peer_level: Option<u8>,
    last_hal_scalar: f32,
    hardware_active: bool,
}

impl VolumeSession {
    pub(super) fn start(io: &mut impl VolumeIo) -> io::Result<Self> {
        let last_hal_scalar = io.scalar()?;
        Ok(Self {
            transactions: Transactions::start(io)?,
            peer_level: None,
            last_hal_scalar,
            hardware_active: false,
        })
    }

    fn publish(&mut self, io: &mut impl VolumeIo, expected: f32, level: u8) -> io::Result<()> {
        if io.commit(expected, level)? {
            self.last_hal_scalar = f32::from(level) / f32::from(MAX_VOLUME);
            if !self.hardware_active {
                info!(level, "Bluetooth hardware volume active");
            }
            self.hardware_active = true;
        }
        Ok(())
    }

    pub(super) fn local_changed(&mut self, io: &mut impl VolumeIo) -> io::Result<()> {
        let Some(peer_level) = self.peer_level else {
            return Ok(());
        };
        if self.transactions.writing() {
            return Ok(());
        }

        let scalar = io.scalar()?;
        self.last_hal_scalar = scalar;
        let level = (scalar.clamp(0.0, 1.0) * f32::from(MAX_VOLUME)).round() as u8;
        if level != peer_level {
            self.transactions.set(io, level, scalar)?;
        } else if !self.hardware_active {
            self.publish(io, scalar, peer_level)?;
        }
        Ok(())
    }

    fn observe_headset_volume(&mut self, level: u8) {
        if let Some(previous_level) = self.peer_level.replace(level)
            && previous_level != level
        {
            info!(previous_level, level, "Bluetooth volume changed");
        }
    }

    pub(super) fn handle_reply(
        &mut self,
        io: &mut impl VolumeIo,
        label: u8,
        reply: VolumeReply,
    ) -> io::Result<()> {
        match reply {
            VolumeReply::Interim(level) | VolumeReply::Changed(level) => {
                if !self.transactions.notification(
                    io,
                    label,
                    matches!(reply, VolumeReply::Changed(_)),
                )? {
                    return Ok(());
                }
                self.observe_headset_volume(level);
                if !self.transactions.writing() {
                    self.publish(io, self.last_hal_scalar, level)?;
                    self.local_changed(io)?;
                }
            }
            VolumeReply::Set(level) => {
                let Some(expected) = self.transactions.acknowledge(label) else {
                    return Ok(());
                };
                self.observe_headset_volume(level);
                self.publish(io, expected, level)?;
                // A conditional commit leaves a newer slider change in HAL.
                self.local_changed(io)?;
            }
            VolumeReply::Rejected if self.transactions.reserves(label) => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "headset rejected AVRCP absolute volume",
                ));
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.transactions.deadline()
    }

    pub(super) fn check_deadline(&self, now: Instant) -> io::Result<()> {
        if self.deadline().is_some_and(|deadline| now >= deadline) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "waiting for headset volume response",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
#[expect(
    clippy::unwrap_used,
    reason = "timeout and rejection are expected errors in this fixture"
)]
mod tests {
    use super::*;
    use crate::bluetooth::REQUEST_TIMEOUT;

    struct Script {
        scalar: f32,
        now: Instant,
        commands: Vec<(u8, VolumeCommand)>,
    }

    impl Script {
        fn new() -> Self {
            Self {
                scalar: 1.0,
                now: Instant::now(),
                commands: Vec::new(),
            }
        }
    }

    impl VolumeIo for Script {
        fn scalar(&self) -> io::Result<f32> {
            Ok(self.scalar)
        }

        fn commit(&mut self, expected: f32, level: u8) -> io::Result<bool> {
            if self.scalar.to_bits() != expected.to_bits() {
                return Ok(false);
            }
            self.scalar = scalar(level);
            Ok(true)
        }

        fn send(&mut self, label: u8, command: VolumeCommand) -> io::Result<Instant> {
            self.commands.push((label, command));
            Ok(self.now)
        }
    }

    fn scalar(level: u8) -> f32 {
        f32::from(level) / f32::from(MAX_VOLUME)
    }

    #[test]
    fn local_volume_stays_in_the_seven_bit_range() -> io::Result<()> {
        for (scalar, level) in [(-0.25, 0), (1.25, MAX_VOLUME)] {
            let mut io = Script::new();
            let mut session = VolumeSession::start(&mut io)?;
            session.handle_reply(&mut io, 0, VolumeReply::Interim(80))?;
            io.scalar = scalar;
            session.local_changed(&mut io)?;
            assert_eq!(io.commands.last(), Some(&(1, VolumeCommand::Set(level))));
        }
        Ok(())
    }

    #[test]
    fn newer_slider_value_survives_a_pending_headset_reply() -> io::Result<()> {
        let mut io = Script::new();
        let mut session = VolumeSession::start(&mut io)?;
        session.handle_reply(&mut io, 0, VolumeReply::Interim(80))?;
        assert_eq!(io.scalar, scalar(80));

        io.scalar = scalar(40);
        session.local_changed(&mut io)?;
        io.scalar = scalar(60);
        session.local_changed(&mut io)?;
        session.handle_reply(&mut io, 2, VolumeReply::Set(12))?;
        assert_eq!(
            io.commands,
            [(0, VolumeCommand::Subscribe), (1, VolumeCommand::Set(40))]
        );

        session.handle_reply(&mut io, 1, VolumeReply::Set(41))?;
        assert_eq!(io.scalar, scalar(60));
        assert_eq!(io.commands.last(), Some(&(2, VolumeCommand::Set(60))));

        session.handle_reply(&mut io, 2, VolumeReply::Set(61))?;
        session.local_changed(&mut io)?;
        assert_eq!(io.scalar, scalar(61));
        assert_eq!(io.commands.len(), 3);
        assert_eq!(session.deadline(), None);
        Ok(())
    }

    #[test]
    fn renewal_keeps_the_pending_label_and_original_deadline_reserved() -> io::Result<()> {
        let mut io = Script::new();
        let mut session = VolumeSession::start(&mut io)?;
        session.handle_reply(&mut io, 0, VolumeReply::Interim(80))?;
        io.scalar = scalar(40);
        session.local_changed(&mut io)?;
        let set_deadline = io.now + REQUEST_TIMEOUT;
        io.now += REQUEST_TIMEOUT / 2;

        let mut subscription = 0;
        for next in (2..=15).chain([0, 2]) {
            session.handle_reply(&mut io, subscription, VolumeReply::Changed(81))?;
            assert_eq!(io.commands.last(), Some(&(next, VolumeCommand::Subscribe)));
            assert_eq!(io.scalar, scalar(40));
            subscription = next;
        }

        session.handle_reply(&mut io, subscription, VolumeReply::Interim(81))?;
        assert_eq!(io.scalar, scalar(40));
        session.check_deadline(io.now)?;
        assert_eq!(session.deadline(), Some(set_deadline));
        assert_eq!(
            session.check_deadline(set_deadline).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        session.handle_reply(&mut io, 15, VolumeReply::Rejected)?;
        assert_eq!(
            session
                .handle_reply(&mut io, 1, VolumeReply::Rejected)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Unsupported
        );
        Ok(())
    }
}
