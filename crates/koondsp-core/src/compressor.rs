// SPDX-License-Identifier: GPL-3.0-or-later
//! Dynamic range compressor.
//!
//! The level of the input decides on the gain (feed-forward), and the louder channel decides for
//! both (stereo-linked), so that the image does not move. All of it happens in dB: the reduction
//! that the level calls for approaches the actual one with the attack time when it grows, and with
//! the release time when it shrinks.

use serde::{Deserialize, Serialize};

use crate::limiter::db_to_gain;

pub const THRESHOLD_RANGE: (f64, f64) = (-60.0, 0.0);
pub const RATIO_RANGE: (f64, f64) = (1.0, 20.0);
pub const ATTACK_RANGE: (f64, f64) = (0.1, 200.0);
pub const RELEASE_RANGE: (f64, f64) = (5.0, 2000.0);
pub const KNEE_RANGE: (f64, f64) = (0.0, 24.0);
pub const MAKEUP_RANGE: (f64, f64) = (0.0, 24.0);

/// Time over which the mean of the power is formed.
const RMS_SECONDS: f64 = 0.01;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Detector {
    /// Mean power, which is close to the perceived loudness.
    #[default]
    Rms,
    /// Every single sample.
    Peak,
}

impl Detector {
    pub const ALL: [Self; 2] = [Self::Rms, Self::Peak];
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub enabled: bool,
    pub detector: Detector,
    /// Level above which the sound is compressed, in dBFS.
    pub threshold_db: f64,
    /// By how many dB the input must rise for the output to rise by one.
    pub ratio: f64,
    pub attack_ms: f64,
    pub release_ms: f64,
    /// Width of the transition around the threshold, in dB.
    pub knee_db: f64,
    /// Gain for everything, in dB.
    pub makeup_db: f64,
}

impl Settings {
    pub(crate) fn is_valid(&self) -> bool {
        [
            self.threshold_db,
            self.ratio,
            self.attack_ms,
            self.release_ms,
            self.knee_db,
            self.makeup_db,
        ]
        .iter()
        .all(|x| x.is_finite())
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            detector: Detector::Rms,
            threshold_db: -24.0,
            ratio: 3.0,
            attack_ms: 10.0,
            release_ms: 150.0,
            knee_db: 6.0,
            makeup_db: 3.0,
        }
    }
}

/// Running compressor for one stereo stream.
#[derive(Debug, Clone, Copy)]
pub struct Compressor {
    detector: Detector,
    threshold: f64,
    /// Reduction for every dB above the threshold.
    slope: f64,
    knee: f64,
    makeup: f64,
    attack: f64,
    release: f64,
    rms: f64,

    power: f64,
    /// In dB, positive.
    reduction: f64,
}

impl Compressor {
    #[must_use]
    pub fn new(settings: &Settings, sample_rate: f64) -> Self {
        let within = |x: f64, (low, high): (f64, f64)| x.clamp(low, high);
        let speed = |seconds: f64| 1.0 - (-1.0 / (sample_rate * seconds)).exp();
        Self {
            detector: settings.detector,
            threshold: within(settings.threshold_db, THRESHOLD_RANGE),
            slope: 1.0 - 1.0 / within(settings.ratio, RATIO_RANGE),
            knee: within(settings.knee_db, KNEE_RANGE),
            makeup: within(settings.makeup_db, MAKEUP_RANGE),
            attack: speed(within(settings.attack_ms, ATTACK_RANGE) / 1000.0),
            release: speed(within(settings.release_ms, RELEASE_RANGE) / 1000.0),
            rms: speed(RMS_SECONDS),
            power: 0.0,
            reduction: 0.0,
        }
    }

    /// Takes over the level and the reduction, so that the output continues where the other one
    /// was.
    pub const fn continue_from(&mut self, other: &Self) {
        self.power = other.power;
        self.reduction = other.reduction;
    }

    #[inline]
    pub fn process(&mut self, frame: [f64; 2]) -> [f64; 2] {
        let power = (frame[0] * frame[0]).max(frame[1] * frame[1]);
        self.power = match self.detector {
            Detector::Rms => self.power + (power - self.power) * self.rms,
            Detector::Peak => power,
        };
        let wanted = self.wanted_reduction(10.0 * (self.power + 1e-20).log10());
        let speed = if wanted > self.reduction {
            self.attack
        } else {
            self.release
        };
        self.reduction += (wanted - self.reduction) * speed;
        let gain = db_to_gain(self.makeup - self.reduction);
        frame.map(|x| x * gain)
    }

    /// Reduction in dB that a steady level leads to.
    fn wanted_reduction(&self, level: f64) -> f64 {
        let over = level - self.threshold;
        if 2.0 * over <= -self.knee {
            0.0
        } else if 2.0 * over < self.knee {
            let into = over + self.knee / 2.0;
            self.slope * into * into / (2.0 * self.knee)
        } else {
            self.slope * over
        }
    }

    pub fn flush_denormals(&mut self) {
        for x in [&mut self.power, &mut self.reduction] {
            if *x < 1e-30 {
                *x = 0.0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FS: f64 = 48_000.0;

    fn settings(detector: Detector) -> Settings {
        Settings {
            enabled: true,
            detector,
            threshold_db: -30.0,
            ratio: 4.0,
            attack_ms: 5.0,
            release_ms: 100.0,
            knee_db: 0.0,
            makeup_db: 0.0,
        }
    }

    /// Output level in dB for a constant input level.
    fn steady(settings: &Settings, level: f64) -> f64 {
        let mut compressor = Compressor::new(settings, FS);
        let x = db_to_gain(level);
        let mut y = 0.0;
        for _ in 0..96_000 {
            [y, _] = compressor.process([x, -x]);
        }
        20.0 * y.log10()
    }

    #[test]
    fn gain_is_reduced_by_the_ratio_above_the_threshold() {
        for detector in Detector::ALL {
            let settings = settings(detector);
            for (input, expected) in [(-50.0, -50.0), (-30.0, -30.0), (-10.0, -25.0), (0.0, -22.5)]
            {
                let output = steady(&settings, input);
                assert!((output - expected).abs() < 0.01, "{input}: {output}");
            }
            let limiting = Settings {
                ratio: 20.0,
                makeup_db: 6.0,
                ..settings
            };
            assert!((steady(&limiting, -10.0) - (-30.0 + 1.0 + 6.0)).abs() < 0.01);
            let off = Settings {
                ratio: 1.0,
                ..settings
            };
            assert!(steady(&off, 0.0).abs() < 0.01);
        }
    }

    #[test]
    fn rms_of_a_sine_is_3_db_below_its_peak() {
        let reduction = |detector| {
            let mut compressor = Compressor::new(&settings(detector), FS);
            for i in 0..96_000 {
                let x = 0.316_228 * (f64::from(i) * 0.5).sin();
                compressor.process([x; 2]);
            }
            compressor.reduction
        };
        // -10 dBFS is 20 dB above the threshold.
        assert!((reduction(Detector::Rms) - (20.0 - 3.01) * 0.75).abs() < 0.1);
        let peak = reduction(Detector::Peak);
        assert!((12.0..15.0).contains(&peak), "{peak}");
    }

    #[test]
    fn the_knee_is_smooth_and_meets_the_straight_lines() {
        let soft = Settings {
            knee_db: 12.0,
            ..settings(Detector::Peak)
        };
        let compressor = Compressor::new(&soft, FS);
        assert_eq!(compressor.wanted_reduction(-36.0), 0.0);
        assert!((compressor.wanted_reduction(-30.0) - 0.75 * 12.0 / 8.0).abs() < 1e-12);
        assert!((compressor.wanted_reduction(-24.0) - 0.75 * 6.0).abs() < 1e-12);
        let mut last_step = 0.0;
        for i in 0..400 {
            let level = -40.0 + f64::from(i) * 0.05;
            let step =
                compressor.wanted_reduction(level + 0.05) - compressor.wanted_reduction(level);
            assert!(step >= last_step - 1e-9 && step <= 0.75 * 0.05 + 1e-9);
            last_step = step;
        }
    }

    #[test]
    fn attack_and_release_take_the_chosen_time() {
        let mut compressor = Compressor::new(&settings(Detector::Peak), FS);
        // After one time constant, 63 % of the way are done.
        for _ in 0..240 {
            compressor.process([db_to_gain(-10.0); 2]);
        }
        assert!((compressor.reduction / 15.0 - 0.632).abs() < 0.01);
        for _ in 0..4800 {
            compressor.process([db_to_gain(-10.0); 2]);
        }
        assert!((compressor.reduction - 15.0).abs() < 0.01);
        for _ in 0..4800 {
            compressor.process([0.0; 2]);
        }
        assert!((compressor.reduction / 15.0 - 0.368).abs() < 0.01);
    }

    #[test]
    fn both_channels_get_the_same_gain() {
        let mut compressor = Compressor::new(&settings(Detector::Rms), FS);
        for _ in 0..48_000 {
            let [loud, quiet] = compressor.process([0.8, 0.008]);
            assert!((loud / quiet - 100.0).abs() < 1e-9);
        }
        assert!(compressor.reduction > 15.0);
    }

    #[test]
    fn silence_and_extreme_settings_are_harmless() {
        let extreme = |x: f64| Settings {
            threshold_db: x,
            ratio: x,
            attack_ms: x,
            release_ms: x,
            knee_db: x,
            makeup_db: x,
            ..settings(Detector::Peak)
        };
        for settings in [extreme(-1e9), extreme(1e9), extreme(0.0)] {
            let mut compressor = Compressor::new(&settings, 384_000.0);
            for x in [0.0, 1e-300, 1.0, 1e9, 0.0] {
                for y in compressor.process([x, 0.0]) {
                    assert!(y.is_finite());
                }
                compressor.flush_denormals();
            }
        }
    }
}
