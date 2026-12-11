// SPDX-License-Identifier: GPL-3.0-or-later
//! Headphone crossfeed after Boris Mikhaylov's Bauer stereophonic-to-binaural DSP (bs2b).
//!
//! With loudspeakers, each ear also hears the opposite one, a little later and without treble.
//! Here each channel receives a low-pass filtered share of the other one. A matching shelf takes
//! the same amount of bass from the direct sound, so sounds in the centre keep their timbre.

use std::f64::consts::PI;

use serde::{Deserialize, Serialize};

pub const FREQ_RANGE: (f64, f64) = (300.0, 2000.0);
pub const FEED_RANGE: (f64, f64) = (1.0, 15.0);

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub enabled: bool,
    /// Cutoff frequency of the sound fed across, in Hz.
    pub freq: f64,
    /// How much louder bass is on its own side than on the other, in dB. Lower values feed more
    /// sound across.
    pub feed_db: f64,
}

impl Settings {
    /// Default, Chu Moy and Jan Meier, as defined by bs2b.
    pub const PRESETS: [Self; 3] = [
        Self::new(700.0, 4.5),
        Self::new(700.0, 6.0),
        Self::new(650.0, 9.5),
    ];

    const fn new(freq: f64, feed_db: f64) -> Self {
        Self {
            enabled: false,
            freq,
            feed_db,
        }
    }

    pub(crate) fn is_valid(&self) -> bool {
        self.freq.is_finite() && self.freq > 0.0 && self.feed_db.is_finite()
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self::PRESETS[0]
    }
}

/// Running crossfeed for one stereo stream.
#[derive(Debug, Clone, Copy)]
pub struct Crossfeed {
    low_input: f64,
    low_feedback: f64,
    high_input: f64,
    high_previous: f64,
    high_feedback: f64,
    gain: f64,

    previous: [f64; 2],
    low: [f64; 2],
    high: [f64; 2],
}

impl Crossfeed {
    #[must_use]
    pub fn new(settings: &Settings, sample_rate: f64) -> Self {
        let freq = settings.freq.clamp(FREQ_RANGE.0, FREQ_RANGE.1);
        let feed = settings.feed_db.clamp(FEED_RANGE.0, FEED_RANGE.1);

        // Levels at 0 Hz of the sound fed across and of the direct sound.
        let cross_db = -5.0 / 6.0 * feed - 3.0;
        let direct_db = feed / 6.0 - 3.0;
        let cross = 10f64.powf(cross_db / 20.0);
        let cut = 1.0 - 10f64.powf(direct_db / 20.0);
        // Shifts the shelf so that both filters add up to a flat response.
        let high_freq = freq * ((cross_db - 20.0 * cut.log10()) / 12.0).exp2();

        let pole = |freq: f64| (-2.0 * PI * freq / sample_rate).exp();
        let (low, high) = (pole(freq), pole(high_freq));
        Self {
            low_input: cross * (1.0 - low),
            low_feedback: low,
            high_input: 1.0 - cut * (1.0 - high),
            high_previous: -high,
            high_feedback: high,
            gain: 1.0 / (1.0 - cut + cross),
            previous: [0.0; 2],
            low: [0.0; 2],
            high: [0.0; 2],
        }
    }

    /// Takes over the filter memory, so that the output continues where the other one was.
    pub fn continue_from(&mut self, other: &Self) {
        self.previous = other.previous;
        self.low = other.low;
        self.high = other.high;
    }

    #[inline]
    pub fn process(&mut self, frame: [f64; 2]) -> [f64; 2] {
        for (channel, &x) in frame.iter().enumerate() {
            self.low[channel] = self.low_input * x + self.low_feedback * self.low[channel];
            self.high[channel] = self.high_input * x
                + self.high_previous * self.previous[channel]
                + self.high_feedback * self.high[channel];
        }
        self.previous = frame;
        [
            (self.high[0] + self.low[1]) * self.gain,
            (self.high[1] + self.low[0]) * self.gain,
        ]
    }

    pub fn flush_denormals(&mut self) {
        for z in self.low.iter_mut().chain(&mut self.high) {
            if z.abs() < 1e-30 {
                *z = 0.0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FS: f64 = 48_000.0;

    /// Levels of both outputs in dB for a sine, as `(left, right)`.
    fn levels(settings: &Settings, freq: f64, input: [f64; 2]) -> (f64, f64) {
        let mut crossfeed = Crossfeed::new(settings, FS);
        // Correlation with a sine and a cosine over whole periods.
        let mut sums = [[0.0; 2]; 2];
        let frames = FS as usize;
        for i in 0..2 * frames {
            let phase = 2.0 * PI * freq * i as f64 / FS;
            let out = crossfeed.process(input.map(|x| x * phase.sin()));
            if i >= frames {
                for (sum, y) in sums.iter_mut().zip(out) {
                    sum[0] += y * phase.sin();
                    sum[1] += y * phase.cos();
                }
            }
        }
        let db = |s: [f64; 2]| 20.0 * (2.0 * s[0].hypot(s[1]) / frames as f64).log10();
        (db(sums[0]), db(sums[1]))
    }

    #[test]
    fn bass_is_fed_across_at_the_chosen_level_and_treble_is_not() {
        for settings in Settings::PRESETS {
            let (direct, cross) = levels(&settings, 10.0, [1.0, 0.0]);
            assert!(
                (direct - cross - settings.feed_db).abs() < 0.02,
                "{direct} {cross}"
            );
            let (direct, cross) = levels(&settings, 15_000.0, [1.0, 0.0]);
            assert!(direct - cross > 22.0, "{direct} {cross}");
        }
    }

    #[test]
    fn the_cutoff_is_where_the_crossed_sound_has_lost_3_db() {
        for freq in [500.0, 700.0, 1500.0] {
            let settings = Settings::new(freq, 4.5);
            let (_, bass) = levels(&settings, 5.0, [1.0, 0.0]);
            let (_, cutoff) = levels(&settings, freq, [1.0, 0.0]);
            assert!(
                (bass - cutoff - 3.01).abs() < 0.05,
                "{freq}: {bass} {cutoff}"
            );
        }
    }

    #[test]
    fn centred_sound_stays_nearly_flat_and_never_gets_louder() {
        for settings in Settings::PRESETS {
            let (bass, _) = levels(&settings, 5.0, [1.0; 2]);
            assert!(bass.abs() < 0.01, "{bass}");
            for freq in [100.0, 300.0, 700.0, 1500.0, 4000.0, 15_000.0] {
                let (left, right) = levels(&settings, freq, [1.0; 2]);
                assert_eq!(left, right);
                assert!((-2.5..0.1).contains(&left), "{freq}: {left}");
            }
        }
    }
}
