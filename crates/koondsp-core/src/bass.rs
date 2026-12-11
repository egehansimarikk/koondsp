// SPDX-License-Identifier: GPL-3.0-or-later
//! Bass boost that yields to loud bass.
//!
//! A low shelf adds bass. As long as the boosted bass stays below a threshold, the boost is
//! exactly that of the shelf. Above it, the added part is turned down smoothly, until bass that is
//! at full scale by itself receives none. The limiter therefore does not have to push down the
//! whole music with every beat.

use serde::{Deserialize, Serialize};

use crate::{
    biquad::{BUTTERWORTH_Q, Biquad, Filter, FilterKind},
    limiter::db_to_gain,
};

pub const FREQ_RANGE: (f64, f64) = (20.0, 250.0);
pub const GAIN_RANGE: (f64, f64) = (0.0, 18.0);
pub const Q_RANGE: (f64, f64) = (0.3, 1.5);

/// Highest level of boosted bass, in dBFS. Leaves some room for the rest of the music.
const THRESHOLD_DB: f64 = -3.0;
const ATTACK_SECONDS: f64 = 0.005;
/// Long compared with the period of a bass tone, which would otherwise be distorted.
const RELEASE_SECONDS: f64 = 0.3;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub enabled: bool,
    /// Middle of the slope, in Hz.
    pub freq: f64,
    /// Boost of quiet and medium bass, in dB.
    pub gain_db: f64,
    /// Steepness of the slope.
    pub q: f64,
}

impl Settings {
    /// The shelf at its full effect.
    #[must_use]
    pub fn filter(&self) -> Filter {
        Filter::new(
            FilterKind::LowShelf,
            self.freq.clamp(FREQ_RANGE.0, FREQ_RANGE.1),
            self.gain_db.clamp(GAIN_RANGE.0, GAIN_RANGE.1),
            self.q.clamp(Q_RANGE.0, Q_RANGE.1),
        )
    }

    pub(crate) fn is_valid(&self) -> bool {
        self.freq.is_finite() && self.gain_db.is_finite() && self.q.is_finite()
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            freq: 80.0,
            gain_db: 6.0,
            q: BUTTERWORTH_Q,
        }
    }
}

/// Running bass boost for one stereo stream.
#[derive(Debug, Clone, Copy)]
pub struct BassBoost {
    shelves: [Biquad; 2],
    /// What the shelf adds to deep bass, relative to the bass itself.
    added: f64,
    threshold: f64,
    attack: f64,
    release: f64,
    /// Recent peak level of the bass before the boost.
    level: f64,
}

impl BassBoost {
    #[must_use]
    pub fn new(settings: &Settings, sample_rate: f64) -> Self {
        let filter = settings.filter();
        Self {
            shelves: [Biquad::new(filter.coefficients(sample_rate)); 2],
            added: db_to_gain(filter.gain_db) - 1.0,
            threshold: db_to_gain(THRESHOLD_DB),
            attack: 1.0 - (-1.0 / (sample_rate * ATTACK_SECONDS)).exp(),
            release: (-1.0 / (sample_rate * RELEASE_SECONDS)).exp(),
            level: 0.0,
        }
    }

    /// Takes over the filter memory, so that the output continues close to where the other one
    /// was.
    pub fn continue_from(&mut self, other: &Self, sample_rate: f64, settings: &Settings) {
        self.shelves = other.shelves;
        for shelf in &mut self.shelves {
            shelf.set_coefficients(settings.filter().coefficients(sample_rate));
        }
        self.level = other.level;
    }

    #[inline]
    pub fn process(&mut self, frame: [f64; 2]) -> [f64; 2] {
        if self.added <= 0.0 {
            return frame;
        }
        let extra = [0, 1].map(|i| self.shelves[i].process(frame[i]) - frame[i]);
        let level = extra[0].abs().max(extra[1].abs()) / self.added;
        if level > self.level {
            self.level += (level - self.level) * self.attack;
        } else {
            self.level *= self.release;
        }
        let amount = if self.level * (1.0 + self.added) <= self.threshold {
            1.0
        } else {
            ((self.threshold / self.level - 1.0) / self.added).max(0.0)
        };
        [frame[0] + extra[0] * amount, frame[1] + extra[1] * amount]
    }

    pub fn flush_denormals(&mut self) {
        for shelf in &mut self.shelves {
            shelf.flush_denormals();
        }
        if self.level < 1e-30 {
            self.level = 0.0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;

    const FS: f64 = 48_000.0;

    /// Gain in dB for a steady sine.
    fn gain(settings: &Settings, freq: f64, level: f64) -> f64 {
        let mut bass = BassBoost::new(settings, FS);
        let mut peak = 0.0f64;
        for i in 0..96_000 {
            let x = level * (2.0 * PI * freq * f64::from(i) / FS).sin();
            let [y, _] = bass.process([x; 2]);
            if i > 48_000 {
                peak = peak.max(y.abs());
            }
        }
        20.0 * (peak / level).log10()
    }

    #[test]
    fn quiet_sound_gets_exactly_the_shelf() {
        let settings = Settings {
            enabled: true,
            freq: 90.0,
            gain_db: 9.0,
            q: 0.7,
        };
        for freq in [25.0, 90.0, 300.0, 5000.0] {
            let expected = settings.filter().coefficients(FS).magnitude_db(freq, FS);
            let measured = gain(&settings, freq, 0.05);
            assert!(
                (measured - expected).abs() < 0.05,
                "{freq}: {measured} {expected}"
            );
        }
    }

    #[test]
    fn the_boost_yields_as_bass_gets_louder() {
        let settings = Settings {
            gain_db: 12.0,
            ..Settings::default()
        };
        let gains: Vec<f64> = [0.1, 0.3, 0.5, 0.7, 1.0]
            .iter()
            .map(|level| gain(&settings, 25.0, *level))
            .collect();
        assert!(gains[0] > 11.5, "{gains:?}");
        assert!(gains.windows(2).all(|w| w[1] < w[0]), "{gains:?}");
        assert!(gains[4].abs() < 0.1, "{gains:?}");
        // In between, the boosted bass stays around the threshold.
        for (gain, level) in gains.iter().zip([0.1f64, 0.3, 0.5, 0.7]).skip(1) {
            let output = 20.0 * level.log10() + gain;
            assert!((-3.5..-2.0).contains(&output), "{output}");
        }
    }

    #[test]
    fn loud_treble_does_not_reduce_the_boost() {
        let mut bass = BassBoost::new(&Settings::default(), FS);
        for i in 0..48_000 {
            let treble = 0.9 * (2.0 * PI * 5000.0 * f64::from(i) / FS).sin();
            bass.process([treble; 2]);
        }
        assert!(bass.level < 0.05, "{}", bass.level);
    }
}
