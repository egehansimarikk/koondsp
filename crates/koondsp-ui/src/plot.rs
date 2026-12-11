// SPDX-License-Identifier: GPL-3.0-or-later
//! Geometry of the frequency response plot, in logical pixels.

use std::fmt::Write as _;

use koondsp_core::response::{MAX_FREQ, MIN_FREQ};

/// Maps frequencies and levels to positions and back.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Axes {
    pub width: f64,
    pub height: f64,
    /// Frequency at the left edge, in Hz.
    pub min_freq: f64,
    /// Frequency at the right edge, in Hz.
    pub max_freq: f64,
    /// Level at the bottom edge, in dB.
    pub min_db: f64,
    /// Level at the top edge, in dB.
    pub max_db: f64,
}

impl Default for Axes {
    fn default() -> Self {
        Self {
            width: 0.0,
            height: 0.0,
            min_freq: MIN_FREQ,
            max_freq: MAX_FREQ,
            min_db: -15.0,
            max_db: 15.0,
        }
    }
}

impl Axes {
    pub fn x(&self, freq: f64) -> f64 {
        self.width * (freq / self.min_freq).ln() / (self.max_freq / self.min_freq).ln()
    }

    pub fn y(&self, db: f64) -> f64 {
        self.height * (self.max_db - db) / (self.max_db - self.min_db)
    }

    pub fn freq_at(&self, x: f64) -> f64 {
        let fraction = (x / self.width.max(1.0)).clamp(0.0, 1.0);
        self.min_freq * (self.max_freq / self.min_freq).powf(fraction)
    }

    pub fn db_at(&self, y: f64) -> f64 {
        let fraction = (y / self.height.max(1.0)).clamp(0.0, 1.0);
        self.max_db - fraction * (self.max_db - self.min_db)
    }

    /// Chooses the vertical range: at least ±15 dB, extended in 6 dB steps to fit `levels`.
    ///
    /// Only the audible extremes of `levels` count down to -45 dB, so that a notch or a
    /// low-pass filter does not squash everything else.
    pub fn fit(&mut self, levels: impl Iterator<Item = f64>) {
        let (lo, hi) = levels.fold((0.0f64, 0.0f64), |(lo, hi), v| (lo.min(v), hi.max(v)));
        let extend = |v: f64| 15.0 + 6.0 * ((v - 14.0) / 6.0).ceil().max(0.0);
        self.max_db = extend(hi.min(45.0));
        self.min_db = -extend((-lo).min(45.0));
    }

    /// SVG path through the given levels.
    pub fn line(&self, freqs: &[f64], levels: &[f64]) -> String {
        let mut path = String::with_capacity(freqs.len() * 14);
        for (i, (&f, &db)) in freqs.iter().zip(levels).enumerate() {
            let command = if i == 0 { 'M' } else { 'L' };
            // Far outside the visible area the exact position is irrelevant.
            let y = self.y(db).clamp(-self.height, 2.0 * self.height);
            let _ = write!(path, "{command}{:.1} {y:.1}", self.x(f));
        }
        path
    }

    /// Closed SVG path between the given levels and the 0 dB line.
    pub fn area(&self, freqs: &[f64], levels: &[f64]) -> String {
        let (Some(&first), Some(&last)) = (freqs.first(), freqs.last()) else {
            return String::new();
        };
        let mut path = self.line(freqs, levels);
        let zero = self.y(0.0);
        let _ = write!(
            path,
            "L{:.1} {zero:.1}L{:.1} {zero:.1}Z",
            self.x(last),
            self.x(first)
        );
        path
    }

    /// Grid lines at 1-2-…-9 steps per decade as `(position, label, is_major)`.
    pub fn x_ticks(&self) -> Vec<(f64, String, bool)> {
        [10.0, 100.0, 1000.0, 10_000.0]
            .iter()
            .flat_map(|decade| (1..10).map(move |i| (f64::from(i) * decade, i)))
            .filter(|(f, _)| (self.min_freq..=self.max_freq).contains(f))
            .map(|(f, digit)| {
                let label = match digit {
                    1 | 2 | 5 if f >= 1000.0 => format!("{}k", f / 1000.0),
                    1 | 2 | 5 => format!("{f}"),
                    _ => String::new(),
                };
                (self.x(f), label, digit == 1)
            })
            .collect()
    }

    /// Level grid lines as `(position, label, is_zero)`.
    pub fn y_ticks(&self) -> Vec<(f64, String, bool)> {
        let step = if self.max_db - self.min_db > 50.0 {
            12
        } else {
            6
        };
        (-60..=60)
            .step_by(step)
            .map(f64::from)
            .filter(|db| (self.min_db + 1.0..=self.max_db - 1.0).contains(db))
            .map(|db| {
                let sign = if db > 0.0 { "+" } else { "" };
                (self.y(db), format!("{sign}{db}"), db == 0.0)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AXES: Axes = Axes {
        width: 900.0,
        height: 300.0,
        min_freq: MIN_FREQ,
        max_freq: MAX_FREQ,
        min_db: -15.0,
        max_db: 15.0,
    };

    #[test]
    fn positions_map_both_ways() {
        assert_eq!(AXES.x(20.0), 0.0);
        assert!((AXES.x(20_000.0) - 900.0).abs() < 1e-9);
        assert!((AXES.x(200.0) - 300.0).abs() < 1e-9);
        assert_eq!(AXES.y(0.0), 150.0);
        for f in [20.0, 440.0, 12_345.0] {
            assert!((AXES.freq_at(AXES.x(f)) - f).abs() < 1e-6);
        }
        for db in [-14.0, 0.0, 7.5] {
            assert!((AXES.db_at(AXES.y(db)) - db).abs() < 1e-9);
        }
        assert_eq!(AXES.freq_at(-50.0), 20.0);
        assert_eq!(AXES.db_at(1e6), -15.0);
    }

    #[test]
    fn range_grows_in_steps_and_stays_bounded() {
        let range = |levels: &[f64]| {
            let mut a = AXES;
            a.fit(levels.iter().copied());
            (a.min_db, a.max_db)
        };
        assert_eq!(range(&[]), (-15.0, 15.0));
        assert_eq!(range(&[-3.0, 14.0]), (-15.0, 15.0));
        assert_eq!(range(&[-16.0, 14.5]), (-21.0, 21.0));
        assert_eq!(range(&[-300.0]), (-51.0, 15.0));
    }

    #[test]
    fn paths_are_well_formed_even_without_a_size() {
        let freqs = [20.0, 200.0, 20_000.0];
        assert_eq!(
            AXES.line(&freqs, &[0.0, 15.0, -15.0]),
            "M0.0 150.0L300.0 0.0L900.0 300.0"
        );
        assert!(
            AXES.area(&freqs, &[0.0; 3])
                .ends_with("L900.0 150.0L0.0 150.0Z")
        );
        assert_eq!(AXES.area(&[], &[]), "");
        let path = Axes::default().line(&freqs, &[0.0; 3]);
        assert!(!path.contains("NaN") && !path.contains("inf"));
    }

    #[test]
    fn ticks_are_labelled() {
        let x = AXES.x_ticks();
        let labels: Vec<_> = x
            .iter()
            .map(|t| t.1.as_str())
            .filter(|l| !l.is_empty())
            .collect();
        assert_eq!(
            labels,
            [
                "20", "50", "100", "200", "500", "1k", "2k", "5k", "10k", "20k"
            ]
        );
        let y = AXES.y_ticks();
        let labels: Vec<_> = y.iter().map(|t| t.1.as_str()).collect();
        assert_eq!(labels, ["-12", "-6", "0", "+6", "+12"]);
        assert!(y[2].2);
    }
}
