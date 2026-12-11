// SPDX-License-Identifier: GPL-3.0-or-later
//! Warmth of a vacuum tube.
//!
//! A tube amplifies one half of the wave a little differently than the other and gives way
//! gradually when it is driven hard. Here a hyperbolic tangent with a shifted working point does
//! the same. Without the shift, it adds odd harmonics only. The shift adds even ones, above all
//! the octave, which the ear perceives as warmth.
//!
//! Harmonics above half the sample rate would come back as tones that have nothing to do with the
//! music. The curve is therefore applied at a multiple of the rate, between filters that remove
//! everything that does not fit into the original one. These are pairs of all-pass chains, which
//! delay the sound by only a few samples.

use std::f64::consts::{FRAC_PI_4, PI};

use serde::{Deserialize, Serialize};

use crate::limiter::db_to_gain;

pub const TRIM_RANGE: (f64, f64) = (-12.0, 12.0);

/// Level in front of the curve, without drive and at full drive.
const DRIVE_RANGE: (f64, f64) = (0.15, 3.0);
/// Working point at full warmth.
const MAX_BIAS: f64 = 0.5;
/// What lies below this frequency comes from the asymmetry and is not part of the music, in Hz.
const DC_FREQ: f64 = 4.0;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub enabled: bool,
    /// How hard the tube is driven, from 0 to 1.
    pub drive: f64,
    /// Share of even harmonics, from 0 to 1.
    pub warmth: f64,
    /// Gain after the tube, in dB.
    pub trim_db: f64,
}

impl Settings {
    pub(crate) fn is_valid(&self) -> bool {
        self.drive.is_finite() && self.warmth.is_finite() && self.trim_db.is_finite()
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            drive: 0.3,
            warmth: 0.5,
            trim_db: 0.0,
        }
    }
}

/// The curve. Quiet sound passes it unchanged.
#[derive(Debug, Clone, Copy)]
struct Curve {
    drive: f64,
    bias: f64,
    offset: f64,
    gain: f64,
}

impl Curve {
    fn new(settings: &Settings) -> Self {
        let (low, high) = DRIVE_RANGE;
        let drive = low * (high / low).powf(settings.drive.clamp(0.0, 1.0));
        let bias = settings.warmth.clamp(0.0, 1.0) * MAX_BIAS;
        let offset = bias.tanh();
        Self {
            drive,
            bias,
            offset,
            // Makes up for the slope at the working point.
            gain: 1.0 / (drive * (1.0 - offset * offset)),
        }
    }

    #[inline]
    fn apply(&self, x: f64) -> f64 {
        ((x * self.drive + self.bias).tanh() - self.offset) * self.gain
    }
}

/// Doubles or halves the sample rate. Two chains of all-pass filters agree below half of the lower
/// rate and cancel each other above.
#[derive(Debug, Clone, Copy)]
struct HalfBand<const N: usize> {
    coefficients: [f64; N],
    x: [f64; N],
    y: [f64; N],
}

impl<const N: usize> HalfBand<N> {
    fn new(coefficients: [f64; N]) -> Self {
        Self {
            coefficients,
            x: [0.0; N],
            y: [0.0; N],
        }
    }

    #[inline]
    fn run(&mut self, mut pair: [f64; 2]) -> [f64; 2] {
        for i in 0..N {
            let x = pair[i % 2];
            let y = (x - self.y[i]) * self.coefficients[i] + self.x[i];
            self.x[i] = x;
            self.y[i] = y;
            pair[i % 2] = y;
        }
        pair
    }

    #[inline]
    fn up(&mut self, x: f64) -> [f64; 2] {
        self.run([x; 2])
    }

    #[inline]
    fn down(&mut self, [first, second]: [f64; 2]) -> f64 {
        let [a, b] = self.run([second, first]);
        0.5 * (a + b)
    }

    fn continue_from(&mut self, other: &Self) {
        self.x = other.x;
        self.y = other.y;
    }

    fn flush_denormals(&mut self) {
        for z in self.x.iter_mut().chain(&mut self.y) {
            if z.abs() < 1e-30 {
                *z = 0.0;
            }
        }
    }
}

/// Coefficients of an elliptic half-band filter after Valenzuela and Constantinides. `transition`
/// is the width of the band between pass and stop, relative to the higher sample rate.
fn half_band<const N: usize>(transition: f64) -> [f64; N] {
    let k = ((1.0 - 2.0 * transition) * FRAC_PI_4).tan().powi(2);
    let root = (1.0 - k * k).sqrt().sqrt();
    let e = 0.5 * (1.0 - root) / (1.0 + root);
    let q = e * (1.0 + e.powi(4) * (2.0 + e.powi(4) * (15.0 + 150.0 * e.powi(4))));
    let order = (2 * N + 1) as f64;
    std::array::from_fn(|i| {
        let angle = (i + 1) as f64 * PI / order;
        // Both series converge within very few terms.
        let sign = |n: i32| if n % 2 == 0 { 1.0 } else { -1.0 };
        let numerator: f64 = (0..6)
            .map(|n| sign(n) * q.powi(n * (n + 1)) * (f64::from(2 * n + 1) * angle).sin())
            .sum();
        let denominator: f64 = (1..6)
            .map(|n| sign(n) * q.powi(n * n) * (f64::from(2 * n) * angle).cos())
            .sum();
        let w = (numerator * q.powf(0.25) / (denominator + 0.5)).powi(2);
        let x = ((1.0 - w * k) * (1.0 - w / k)).sqrt() / (1.0 + w);
        (1.0 - x) / (1.0 + x)
    })
}

/// Filters of one channel. The inner ones work at twice the rate of the outer ones and can be
/// simpler, because more lies between what they keep and what they remove.
#[derive(Debug, Clone, Copy)]
struct Channel {
    outer: [HalfBand<8>; 2],
    inner: [HalfBand<4>; 2],
    dc: f64,
}

/// Running tube stage for one stereo stream.
#[derive(Debug, Clone, Copy)]
pub struct Tube {
    curve: Curve,
    trim: f64,
    /// How often the rate is doubled.
    doublings: u8,
    dc_input: f64,
    channels: [Channel; 2],
}

impl Tube {
    #[must_use]
    pub fn new(settings: &Settings, sample_rate: f64) -> Self {
        let outer = HalfBand::new(half_band(0.08));
        let inner = HalfBand::new(half_band(0.28));
        let channel = Channel {
            outer: [outer; 2],
            inner: [inner; 2],
            dc: 0.0,
        };
        Self {
            curve: Curve::new(settings),
            trim: db_to_gain(settings.trim_db.clamp(TRIM_RANGE.0, TRIM_RANGE.1)),
            // High rates have enough room for harmonics themselves.
            doublings: if sample_rate < 50_000.0 {
                2
            } else {
                u8::from(sample_rate < 100_000.0)
            },
            dc_input: 1.0 - (-2.0 * PI * DC_FREQ / sample_rate).exp(),
            channels: [channel; 2],
        }
    }

    /// Takes over the filter memory, so that the output continues where the other one was.
    pub fn continue_from(&mut self, other: &Self) {
        for (new, old) in self.channels.iter_mut().zip(&other.channels) {
            for i in 0..2 {
                new.outer[i].continue_from(&old.outer[i]);
                new.inner[i].continue_from(&old.inner[i]);
            }
            new.dc = old.dc;
        }
    }

    #[inline]
    pub fn process(&mut self, frame: [f64; 2]) -> [f64; 2] {
        [0, 1].map(|i| {
            let curve = &self.curve;
            let Channel { outer, inner, dc } = &mut self.channels[i];
            let y = match self.doublings {
                0 => curve.apply(frame[i]),
                1 => {
                    let pair = outer[0].up(frame[i]);
                    outer[1].down(pair.map(|x| curve.apply(x)))
                }
                _ => {
                    let pair = outer[0].up(frame[i]).map(|x| {
                        let pair = inner[0].up(x);
                        inner[1].down(pair.map(|x| curve.apply(x)))
                    });
                    outer[1].down(pair)
                }
            };
            *dc += (y - *dc) * self.dc_input;
            (y - *dc) * self.trim
        })
    }

    pub fn flush_denormals(&mut self) {
        for channel in &mut self.channels {
            for i in 0..2 {
                channel.outer[i].flush_denormals();
                channel.inner[i].flush_denormals();
            }
            if channel.dc.abs() < 1e-30 {
                channel.dc = 0.0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FS: f64 = 48_000.0;

    fn settings(drive: f64, warmth: f64) -> Settings {
        Settings {
            enabled: true,
            drive,
            warmth,
            trim_db: 0.0,
        }
    }

    fn run(settings: &Settings, rate: f64, freq: f64, level: f64) -> Vec<f64> {
        let mut tube = Tube::new(settings, rate);
        let sine = |i: u32| level * (2.0 * PI * freq * f64::from(i) / rate).sin();
        // The first second is for the removal of the offset.
        let output = (0..96_000).map(|i| tube.process([sine(i); 2])[0]);
        output.skip(48_000).collect()
    }

    /// Level of a frequency in dB, relative to full scale.
    fn level(samples: &[f64], rate: f64, freq: f64) -> f64 {
        let (mut re, mut im) = (0.0, 0.0);
        for (i, x) in samples.iter().enumerate() {
            // A window keeps strong neighbours out.
            let position = i as f64 / samples.len() as f64;
            let window = 1.0 - (2.0 * PI * position).cos();
            let (sin, cos) = (2.0 * PI * freq * i as f64 / rate).sin_cos();
            re += x * window * cos;
            im += x * window * sin;
        }
        20.0 * (2.0 * f64::hypot(re, im) / samples.len() as f64)
            .max(1e-12)
            .log10()
    }

    #[test]
    fn warmth_adds_even_harmonics_and_drive_adds_more() {
        let harmonic = |drive, warmth, n: f64| {
            let output = run(&settings(drive, warmth), FS, 1000.0, 0.5);
            level(&output, FS, 1000.0 * n) - level(&output, FS, 1000.0)
        };
        // Symmetric: odd harmonics only.
        assert!(harmonic(0.5, 0.0, 2.0) < -120.0);
        assert!(harmonic(0.5, 0.0, 3.0) > -60.0);
        let octave = [0.25, 0.5, 1.0].map(|warmth| harmonic(0.5, warmth, 2.0));
        assert!(octave.windows(2).all(|w| w[1] > w[0] + 3.0), "{octave:?}");
        assert!((-35.0..-12.0).contains(&octave[2]), "{octave:?}");
        let driven = [0.0, 0.5, 1.0].map(|drive| harmonic(drive, 0.5, 2.0));
        assert!(driven.windows(2).all(|w| w[1] > w[0] + 6.0), "{driven:?}");
        // The octave is stronger than the harmonics above, which would sound harsh.
        assert!(harmonic(0.5, 1.0, 2.0) > harmonic(0.5, 1.0, 3.0) + 6.0);
        assert!(harmonic(0.5, 1.0, 5.0) < -60.0);
    }

    #[test]
    fn harmonics_beyond_the_range_do_not_come_back() {
        for rate in [44_100.0, 48_000.0, 96_000.0] {
            // Full drive with a loud tone, whose harmonics lie above half the rate or close to it.
            let freq = 13_000.0;
            let output = run(&settings(1.0, 1.0), rate, freq, 0.9);
            for n in 2..8 {
                let harmonic = freq * f64::from(n);
                let folded = (harmonic - (harmonic / rate).round() * rate).abs();
                // What is above 20 kHz cannot be heard.
                if harmonic > rate / 2.0 && folded < 20_000.0 {
                    let alias = level(&output, rate, folded);
                    assert!(alias < -75.0, "{n} at {rate}: {alias}");
                }
            }
        }
    }

    #[test]
    fn filters_pass_everything_audible_and_stop_the_rest() {
        fn check<const N: usize>(transition: f64, pass: f64) {
            // Down-sampling of a tone at the higher rate.
            let gain = |freq: f64| {
                let mut filter = HalfBand::new(half_band::<N>(transition));
                let sine = |i: f64| (2.0 * PI * freq * i).sin();
                let output: Vec<f64> = (0..20_000)
                    .map(|i| filter.down([sine(f64::from(2 * i)), sine(f64::from(2 * i + 1))]))
                    .skip(10_000)
                    .collect();
                let power: f64 = output.iter().map(|x| x * x).sum();
                10.0 * (2.0 * power / output.len() as f64).max(1e-20).log10()
            };
            for step in 1..20 {
                let freq = pass * f64::from(step) / 20.0 + 0.000_137;
                assert!(gain(freq).abs() < 0.01, "{N} {freq}: {}", gain(freq));
                let stopped = gain(0.5 - freq);
                assert!(stopped < -85.0, "{N} {freq}: {stopped}");
            }
        }
        check::<8>(0.08, 20.0 / 96.0);
        check::<4>(0.28, 20.0 / 192.0);
    }

    #[test]
    fn quiet_sound_keeps_its_level_and_trim_changes_it() {
        for rate in [44_100.0, 96_000.0, 192_000.0] {
            for freq in [50.0, 1000.0, 15_000.0] {
                let output = run(&settings(1.0, 1.0), rate, freq, 0.001);
                let change = level(&output, rate, freq) + 60.0;
                assert!(change.abs() < 0.05, "{freq} at {rate}: {change}");
            }
        }
        let quieter = Settings {
            trim_db: -6.0,
            ..settings(0.0, 0.0)
        };
        let change = level(&run(&quieter, FS, 1000.0, 0.01), FS, 1000.0) + 40.0;
        assert!((change + 6.0).abs() < 0.05, "{change}");
    }

    #[test]
    fn there_is_no_offset_and_no_overshoot() {
        let output = run(&settings(1.0, 1.0), FS, 100.0, 1.0);
        let mean = output.iter().sum::<f64>() / output.len() as f64;
        assert!(mean.abs() < 1e-3, "{mean}");
        assert!(output.iter().all(|x| x.abs() < 1.0));
    }
}
