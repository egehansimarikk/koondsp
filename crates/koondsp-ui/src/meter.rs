// SPDX-License-Identifier: GPL-3.0-or-later
//! Ballistics of the level meters.

use std::time::{Duration, Instant};

use crate::Level;

/// Shown for silence.
const FLOOR_DB: f32 = -100.0;
/// How fast the bars fall, in dB per second. They rise at once.
const FALL_RATE: f32 = 30.0;
/// How long the number keeps the highest value.
const HOLD: Duration = Duration::from_millis(1500);

#[derive(Debug)]
pub struct Meter {
    bars: [f32; 2],
    peak: f32,
    peak_at: Option<Instant>,
    updated_at: Option<Instant>,
}

impl Default for Meter {
    fn default() -> Self {
        Self {
            bars: [FLOOR_DB; 2],
            peak: FLOOR_DB,
            peak_at: None,
            updated_at: None,
        }
    }
}

impl Meter {
    /// Takes the highest amplitudes since the last call.
    pub fn update(&mut self, amplitudes: [f32; 2]) -> Level {
        self.update_at(amplitudes, Instant::now())
    }

    fn update_at(&mut self, amplitudes: [f32; 2], now: Instant) -> Level {
        let elapsed = self.updated_at.map_or(Duration::ZERO, |t| now - t);
        self.updated_at = Some(now);
        let levels = amplitudes.map(|a| (20.0 * a.log10()).max(FLOOR_DB));
        for (bar, level) in self.bars.iter_mut().zip(levels) {
            *bar = level.max(*bar - FALL_RATE * elapsed.as_secs_f32());
        }
        let loudest = levels[0].max(levels[1]);
        if loudest >= self.peak || self.peak_at.is_none_or(|t| now - t > HOLD) {
            self.peak = loudest;
            self.peak_at = Some(now);
        }
        Level {
            left: self.bars[0],
            right: self.bars[1],
            peak: self.peak,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rises_at_once_falls_slowly_and_holds_the_peak() {
        let mut meter = Meter::default();
        let start = Instant::now();
        let mut at =
            |ms, amplitudes| meter.update_at(amplitudes, start + Duration::from_millis(ms));

        let level = at(0, [0.0, 0.0]);
        assert_eq!((level.left, level.peak), (FLOOR_DB, FLOOR_DB));
        let level = at(50, [1.0, 0.1]);
        assert_eq!((level.left, level.right, level.peak), (0.0, -20.0, 0.0));
        let level = at(1050, [0.0, 0.0]);
        assert!((level.left + 30.0).abs() < 0.01 && (level.right + 50.0).abs() < 0.01);
        assert_eq!(level.peak, 0.0);
        let level = at(1600, [0.5, 0.5]);
        assert!((level.left + 6.02).abs() < 0.01 && (level.peak + 6.02).abs() < 0.01);
    }
}
