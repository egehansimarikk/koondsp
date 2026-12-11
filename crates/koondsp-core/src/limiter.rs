// SPDX-License-Identifier: GPL-3.0-or-later
//! Stereo-linked look-ahead limiter.
//!
//! Instead of distorting peaks, the gain starts to fall shortly before a peak arrives and
//! recovers slowly after it. A soft knee eases into the ceiling, and signals below the knee pass
//! unchanged. The output can never exceed the ceiling, by construction:
//!
//! 1. Each input frame determines the gain it needs.
//! 2. A sliding minimum over the look-ahead window holds the lowest of these gains.
//! 3. A moving average of the same length turns steps into ramps. Every value it averages while
//!    a frame leaves the delay line is at most the gain that frame needs, and so is the result.

/// Highest sample value the limiter lets through, in dBFS.
pub const CEILING_DB: f64 = -0.1;

const KNEE_DB: f64 = 1.0;
const LOOKAHEAD_SECONDS: f64 = 0.0015;
const RELEASE_SECONDS: f64 = 0.08;
/// Enough for the look-ahead at 384 kHz. Fixed, so that rate changes never allocate.
const MAX_WINDOW: usize = 640;
/// Gains are averaged as fixed-point numbers, because a running sum of floats would drift.
const UNITY: u64 = 1 << 30;

#[derive(Debug, Clone)]
pub struct Limiter {
    window: usize,
    release: f64,
    ceiling: f64,
    knee_start: f64,

    delay: [[f64; 2]; MAX_WINDOW],
    /// Smoothed-minimum gains inside the averaging window.
    ramp: [u64; MAX_WINDOW],
    ramp_sum: u64,
    position: usize,

    /// Candidates for the sliding minimum as `(frame, gain)`, with increasing gains.
    minima: [(u64, f64); MAX_WINDOW],
    minima_start: usize,
    minima_len: usize,
    frame: u64,
    held: f64,
}

impl Limiter {
    #[must_use]
    pub fn new(sample_rate: f64) -> Self {
        let window = ((sample_rate * LOOKAHEAD_SECONDS).round() as usize).clamp(1, MAX_WINDOW);
        Self {
            window,
            release: 1.0 - (-1.0 / (sample_rate * RELEASE_SECONDS)).exp(),
            ceiling: db_to_gain(CEILING_DB),
            knee_start: db_to_gain(CEILING_DB - KNEE_DB / 2.0),
            delay: [[0.0; 2]; MAX_WINDOW],
            ramp: [UNITY; MAX_WINDOW],
            ramp_sum: UNITY * window as u64,
            position: 0,
            minima: [(0, 1.0); MAX_WINDOW],
            minima_start: 0,
            minima_len: 0,
            frame: 0,
            held: 1.0,
        }
    }

    /// Delay between input and output, in frames.
    #[must_use]
    pub const fn latency(&self) -> usize {
        self.window - 1
    }

    /// Passes one frame through. While `active` is false the limiter only delays, once its gain
    /// has recovered, so that switching it does not change the latency.
    #[inline]
    pub fn process(&mut self, frame: [f64; 2], active: bool) -> [f32; 2] {
        let needed = if active {
            self.needed_gain(frame[0].abs().max(frame[1].abs()))
        } else {
            1.0
        };
        let minimum = self.sliding_minimum(needed);
        let recovered = self.held + (1.0 - self.held) * self.release;
        // Without snapping, the gain would approach 1 forever without reaching it.
        let recovered = if recovered > 0.999_999 {
            1.0
        } else {
            recovered
        };
        self.held = minimum.min(recovered);

        let i = self.position;
        // Truncation rounds down, which preserves the guarantee.
        let gain = (self.held * UNITY as f64) as u64;
        self.ramp_sum = self.ramp_sum - self.ramp[i] + gain;
        self.ramp[i] = gain;
        self.delay[i] = frame;
        self.position = if i + 1 == self.window { 0 } else { i + 1 };

        let gain = self.ramp_sum as f64 / (UNITY * self.window as u64) as f64;
        // The slot written next holds the oldest frame.
        let oldest = self.delay[self.position];
        let limit = if active { self.ceiling } else { f64::INFINITY };
        oldest.map(|x| {
            // The clamp only catches the rounding of the multiplication.
            let y = (x * gain).clamp(-limit, limit);
            let rounded = y as f32;
            if f64::from(rounded.abs()) > limit {
                f32::from_bits(rounded.to_bits() - 1)
            } else {
                rounded
            }
        })
    }

    /// Gain that brings a peak of this height below the ceiling.
    fn needed_gain(&self, peak: f64) -> f64 {
        if peak <= self.knee_start {
            return 1.0;
        }
        let over = 20.0 * (peak / self.ceiling).log10() + KNEE_DB / 2.0;
        let reduction = if over < KNEE_DB {
            over * over / (2.0 * KNEE_DB)
        } else {
            over - KNEE_DB / 2.0
        };
        db_to_gain(-reduction)
    }

    /// Minimum of the last `window` values, in amortised constant time.
    fn sliding_minimum(&mut self, value: f64) -> f64 {
        let slot = |i: usize| i % MAX_WINDOW;
        while self.minima_len > 0
            && self.minima[slot(self.minima_start + self.minima_len - 1)].1 >= value
        {
            self.minima_len -= 1;
        }
        if self.minima_len > 0
            && self.minima[self.minima_start].0 + self.window as u64 <= self.frame
        {
            self.minima_start = slot(self.minima_start + 1);
            self.minima_len -= 1;
        }
        self.minima[slot(self.minima_start + self.minima_len)] = (self.frame, value);
        self.minima_len += 1;
        self.frame += 1;
        self.minima[self.minima_start].1
    }
}

pub(crate) fn db_to_gain(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FS: f64 = 48_000.0;

    /// Deterministic noise in -1..1.
    fn noise(n: usize) -> impl Iterator<Item = f64> {
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        (0..n).map(move |_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 11) as f64 / (1u64 << 52) as f64 - 1.0
        })
    }

    #[test]
    fn output_never_exceeds_the_ceiling() {
        let ceiling = db_to_gain(CEILING_DB);
        for rate in [8000.0, 44_100.0, 48_000.0, 192_000.0, 384_000.0, 768_000.0] {
            let mut limiter = Limiter::new(rate);
            // Noise at wildly changing levels, isolated clicks and a full-scale square wave.
            for (i, x) in noise(200_000).enumerate() {
                let level = [0.1, 1.0, 30.0, 1.2, 1000.0][i / 777 % 5];
                let click = if i % 4999 == 0 { 50.0 } else { 0.0 };
                let square = if i / 50 % 2 == 0 { 1.0 } else { -1.0 };
                for y in limiter.process([x * level + click, square * level], true) {
                    assert!(f64::from(y.abs()) <= ceiling, "{y} at frame {i}, {rate} Hz");
                }
            }
        }
    }

    /// The final clamp must have nothing to do, or peaks would be clipped instead of limited.
    #[test]
    fn gain_is_already_low_enough_when_a_peak_arrives() {
        let mut limiter = Limiter::new(FS);
        let delay = limiter.latency();
        let loud: Vec<f64> = noise(100_000)
            .enumerate()
            .map(|(i, x)| if i % 311 < 3 { x * 8.0 } else { x * 0.5 })
            .collect();
        // A thousandth of the signal on the other channel reveals the gain, unaffected by the clamp.
        let quiet: Vec<f64> = loud
            .iter()
            .map(|&x| f64::from(limiter.process([x, x * 1e-3], true)[1]))
            .collect();
        let peak = quiet[delay..].iter().fold(0.0, |p, x| x.abs().max(p)) * 1e3;
        assert!(peak <= db_to_gain(CEILING_DB) * 1.000_001, "{peak}");
    }

    #[test]
    fn signals_below_the_knee_are_only_delayed() {
        let mut limiter = Limiter::new(FS);
        let delay = limiter.latency();
        assert_eq!(delay, 71);
        let input: Vec<f64> = noise(10_000)
            .map(|x| f64::from((x * 0.93) as f32))
            .collect();
        let output: Vec<f32> = input
            .iter()
            .map(|&x| limiter.process([x, -x], true)[0])
            .collect();
        for i in delay..input.len() {
            assert_eq!(f64::from(output[i]), input[i - delay]);
        }
    }

    #[test]
    fn inactive_limiter_is_bit_transparent_even_after_limiting() {
        let mut limiter = Limiter::new(FS);
        for _ in 0..1000 {
            limiter.process([4.0, 4.0], true);
        }
        for _ in 0..(FS as usize * 2) {
            limiter.process([0.0, 0.0], false);
        }
        let delay = limiter.latency();
        let input: Vec<f32> = noise(5000).map(|x| (x * 3.0) as f32).collect();
        let output: Vec<f32> = input
            .iter()
            .map(|&x| limiter.process([x.into(), x.into()], false)[1])
            .collect();
        assert_eq!(output[delay..], input[..input.len() - delay]);
    }

    #[test]
    fn gain_moves_smoothly_and_equally_on_both_channels() {
        let mut limiter = Limiter::new(FS);
        let mut last = 0.5f64;
        // A constant signal makes the gain directly visible in the other, loud channel's effect.
        for i in 0..20_000 {
            let loud = if (5000..6000).contains(&i) { 4.0 } else { 0.0 };
            let quiet = f64::from(limiter.process([loud, 0.5], true)[0..2][1]);
            if i > 100 {
                assert!((quiet - last).abs() < 0.5 / 60.0, "step at {i}");
            }
            last = quiet;
        }
        assert!(last > 0.45, "gain must recover");
    }

    #[test]
    fn limiting_holds_a_steady_tone_close_to_the_ceiling() {
        let mut limiter = Limiter::new(FS);
        let peak = (0..48_000)
            .map(|i| {
                let x = 2.0 * (i as f64 * 0.13).sin();
                limiter.process([x, x], true)[0].abs()
            })
            .skip(24_000)
            .fold(0.0, f32::max);
        assert!((0.94..0.9886).contains(&peak), "{peak}");
    }
}
