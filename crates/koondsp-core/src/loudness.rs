// SPDX-License-Identifier: GPL-3.0-or-later
//! Estimates how much louder the processed sound is than the original, so that the two can be
//! compared without one of them winning just because it is louder.
//!
//! Both are weighted like in ITU-R BS.1770, the basis of loudness units, before their energy is
//! compared. Without that, a bass boost would count for far more than it is heard. Both see the
//! same music, so their ratio hardly depends on it and settles within a few seconds.

use crate::{
    biquad::{Biquad, Filter, FilterKind},
    limiter::db_to_gain,
};

/// How far back the estimate looks.
const AVERAGE_SECONDS: f64 = 1.0;
/// Time the gain takes to follow a new estimate, so that it never steps.
const GLIDE_SECONDS: f64 = 0.05;
/// Mean square below which there is nothing to measure, about -60 dBFS.
const SILENCE: f64 = 1e-6;
/// The original is never amplified or reduced by more than this.
const MAX_GAIN_DB: f64 = 24.0;

#[derive(Debug, Clone, Copy)]
struct Weighting([[Biquad; 2]; 2]);

impl Weighting {
    fn new(sample_rate: f64) -> Self {
        // The head of the listener, then what the ear hardly hears at the bottom.
        let stages = [
            Filter::new(FilterKind::HighShelf, 1681.97, 3.9998, 0.707_175),
            Filter::new(FilterKind::HighPass, 38.135, 0.0, 0.500_327),
        ];
        Self(stages.map(|f| [Biquad::new(f.coefficients(sample_rate)); 2]))
    }

    /// Energy of one weighted frame.
    #[inline]
    fn energy(&mut self, mut frame: [f64; 2]) -> f64 {
        for stage in &mut self.0 {
            for (x, filter) in frame.iter_mut().zip(stage) {
                *x = filter.process(*x);
            }
        }
        frame[0] * frame[0] + frame[1] * frame[1]
    }

    fn flush_denormals(&mut self) {
        for filter in self.0.iter_mut().flatten() {
            filter.flush_denormals();
        }
    }
}

/// Allocation-free, for the audio thread.
#[derive(Debug)]
pub(crate) struct Matcher {
    input: Weighting,
    output: Weighting,
    sample_rate: f64,
    /// Energy and length of the block being measured.
    block: [f64; 2],
    frames: usize,
    /// Mean energy of the original and of the processed sound.
    mean: [f64; 2],
    /// Number of frames the means are based on.
    measured: f64,
    target: f64,
    gain: f64,
    glide: f64,
}

impl Matcher {
    pub(crate) fn new(sample_rate: f64) -> Self {
        Self {
            input: Weighting::new(sample_rate),
            output: Weighting::new(sample_rate),
            sample_rate,
            block: [0.0; 2],
            frames: 0,
            mean: [0.0; 2],
            measured: 0.0,
            target: 1.0,
            gain: 1.0,
            glide: 1.0 - (-1.0 / (sample_rate * GLIDE_SECONDS)).exp(),
        }
    }

    /// Starts the filters over at another rate. What has been measured stays valid.
    pub(crate) fn restart(&mut self, sample_rate: f64) {
        let fresh = Self::new(sample_rate);
        self.input = fresh.input;
        self.output = fresh.output;
        self.sample_rate = sample_rate;
        self.glide = fresh.glide;
        self.block = [0.0; 2];
        self.frames = 0;
    }

    /// Takes note of one frame before and after processing.
    #[inline]
    pub(crate) fn measure(&mut self, input: [f64; 2], output: [f64; 2]) {
        self.block[0] += self.input.energy(input);
        self.block[1] += self.output.energy(output);
        self.frames += 1;
    }

    /// Takes the frames of the last block into the estimate. Silence says nothing about it.
    pub(crate) fn finish_block(&mut self) {
        let frames = self.frames as f64;
        if self.frames > 0 && self.block[0] / frames > SILENCE {
            self.measured += frames;
            // A plain average until there is enough to forget the oldest.
            let forget = 1.0 - (-frames / (self.sample_rate * AVERAGE_SECONDS)).exp();
            let share = forget.max(frames / self.measured);
            for (mean, energy) in self.mean.iter_mut().zip(self.block) {
                *mean += (energy / frames - *mean) * share;
            }
            let limit = db_to_gain(MAX_GAIN_DB);
            self.target = (self.mean[1] / self.mean[0])
                .sqrt()
                .clamp(1.0 / limit, limit);
        }
        self.block = [0.0; 2];
        self.frames = 0;
        self.input.flush_denormals();
        self.output.flush_denormals();
    }

    /// Gain for the next frame of the original.
    #[inline]
    pub(crate) fn next_gain(&mut self) -> f64 {
        self.gain += (self.target - self.gain) * self.glide;
        self.gain
    }

    /// The gain the original is heading for, in dB.
    pub(crate) fn gain_db(&self) -> f64 {
        20.0 * self.target.log10()
    }
}
