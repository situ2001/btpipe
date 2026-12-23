use crate::playback::telemetry::{FLOOR_DB, LevelReading, SPECTRUM_BANDS};
use std::time::{Duration, Instant};

const PEAK_HOLD_DURATION: Duration = Duration::from_millis(1200);
const HOLD_DECAY_DB_PER_SEC: f32 = 24.0;
const METER_STALE_AFTER: Duration = Duration::from_millis(200);
const LEVEL_DECAY_DB_PER_SEC: f32 = 45.0;
const SPECTRUM_DECAY_DB_PER_SEC: f32 = 48.0;

pub(in crate::tui) struct MeterState {
    pub(in crate::tui) has_reading: bool,
    pub(in crate::tui) left_peak_db: f32,
    pub(in crate::tui) right_peak_db: f32,
    pub(in crate::tui) left_rms_db: f32,
    pub(in crate::tui) right_rms_db: f32,
    pub(in crate::tui) left_hold_db: f32,
    pub(in crate::tui) right_hold_db: f32,
    pub(in crate::tui) clip_count: u64,
    pub(in crate::tui) spectrum_db: [f32; SPECTRUM_BANDS],
    pub(in crate::tui) ultrasonic_db: Option<i8>,
    left_hold_at: Instant,
    right_hold_at: Instant,
    updated_at: Instant,
    last_tick: Instant,
}

impl MeterState {
    pub(in crate::tui) fn new(now: Instant) -> Self {
        Self {
            has_reading: false,
            left_peak_db: FLOOR_DB,
            right_peak_db: FLOOR_DB,
            left_rms_db: FLOOR_DB,
            right_rms_db: FLOOR_DB,
            left_hold_db: FLOOR_DB,
            right_hold_db: FLOOR_DB,
            clip_count: 0,
            spectrum_db: [FLOOR_DB; SPECTRUM_BANDS],
            ultrasonic_db: None,
            left_hold_at: now,
            right_hold_at: now,
            updated_at: now,
            last_tick: now,
        }
    }

    pub(in crate::tui) fn record(&mut self, reading: LevelReading, now: Instant) {
        let elapsed = now.saturating_duration_since(self.updated_at).as_secs_f32();
        let level_falloff = LEVEL_DECAY_DB_PER_SEC * elapsed;
        let spectrum_falloff = SPECTRUM_DECAY_DB_PER_SEC * elapsed;
        self.has_reading = true;
        self.left_peak_db = smooth_falloff(self.left_peak_db, reading.left_peak_db, level_falloff);
        self.right_peak_db =
            smooth_falloff(self.right_peak_db, reading.right_peak_db, level_falloff);
        self.left_rms_db = smooth_falloff(self.left_rms_db, reading.left_rms_db, level_falloff);
        self.right_rms_db = smooth_falloff(self.right_rms_db, reading.right_rms_db, level_falloff);
        self.clip_count += u64::from(reading.clipped);
        self.ultrasonic_db = reading.ultrasonic_db;
        for (current, &next) in self.spectrum_db.iter_mut().zip(reading.spectrum_db.iter()) {
            *current = smooth_falloff(*current, f32::from(next), spectrum_falloff);
        }
        if reading.left_peak_db >= self.left_hold_db {
            self.left_hold_db = reading.left_peak_db;
            self.left_hold_at = now;
        }
        if reading.right_peak_db >= self.right_hold_db {
            self.right_hold_db = reading.right_peak_db;
            self.right_hold_at = now;
        }
        self.updated_at = now;
        self.last_tick = now;
    }

    pub(in crate::tui) fn silence(&mut self, now: Instant) {
        self.left_peak_db = FLOOR_DB;
        self.right_peak_db = FLOOR_DB;
        self.left_rms_db = FLOOR_DB;
        self.right_rms_db = FLOOR_DB;
        self.spectrum_db.fill(FLOOR_DB);
        if self.ultrasonic_db.is_some() {
            self.ultrasonic_db = Some(FLOOR_DB as i8);
        }
        self.updated_at = now;
        self.last_tick = now;
    }

    pub(super) fn decay(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.last_tick).as_secs_f32();
        self.last_tick = now;
        if elapsed <= 0.0 || !self.has_reading {
            return;
        }
        if now.saturating_duration_since(self.updated_at) >= METER_STALE_AFTER {
            let drop = LEVEL_DECAY_DB_PER_SEC * elapsed;
            self.left_peak_db = (self.left_peak_db - drop).max(FLOOR_DB);
            self.right_peak_db = (self.right_peak_db - drop).max(FLOOR_DB);
            self.left_rms_db = (self.left_rms_db - drop).max(FLOOR_DB);
            self.right_rms_db = (self.right_rms_db - drop).max(FLOOR_DB);
            let spec_drop = SPECTRUM_DECAY_DB_PER_SEC * elapsed;
            for band in &mut self.spectrum_db {
                *band = (*band - spec_drop).max(FLOOR_DB);
            }
        }
        if now.saturating_duration_since(self.left_hold_at) >= PEAK_HOLD_DURATION {
            self.left_hold_db = (self.left_hold_db - HOLD_DECAY_DB_PER_SEC * elapsed)
                .max(self.left_peak_db)
                .max(FLOOR_DB);
        }
        if now.saturating_duration_since(self.right_hold_at) >= PEAK_HOLD_DURATION {
            self.right_hold_db = (self.right_hold_db - HOLD_DECAY_DB_PER_SEC * elapsed)
                .max(self.right_peak_db)
                .max(FLOOR_DB);
        }
    }
}

fn smooth_falloff(current_db: f32, next_db: f32, falloff_db: f32) -> f32 {
    next_db.max((current_db - falloff_db).max(FLOOR_DB))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meter_state_attacks_immediately_and_decays_smoothly_on_active_readings() {
        let start = Instant::now();
        let mut meter = MeterState::new(start);
        meter.record(
            LevelReading {
                left_peak_db: -4.0,
                right_peak_db: -6.0,
                left_rms_db: -10.0,
                right_rms_db: -12.0,
                ..LevelReading::default()
            },
            start,
        );
        assert_eq!(meter.left_peak_db, -4.0);
        assert_eq!(meter.left_rms_db, -10.0);

        let after_100ms = start + Duration::from_millis(100);
        meter.record(LevelReading::default(), after_100ms);
        assert!((meter.left_peak_db - (-8.5)).abs() < 0.01);
        assert!((meter.right_peak_db - (-10.5)).abs() < 0.01);
        assert!((meter.left_rms_db - (-14.5)).abs() < 0.01);
        assert!((meter.right_rms_db - (-16.5)).abs() < 0.01);
        assert_eq!(meter.left_hold_db, -4.0);
    }
}
