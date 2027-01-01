// SPDX-License-Identifier: GPL-3.0-or-later
//! Algorithmic stereo reverb.
//!
//! The sound passes a pre-delay and a few all-pass filters that smear every transient into a
//! dense group of echoes. It then circulates in sixteen delay lines of different length. After
//! each round, a Hadamard matrix spreads every line over all others. The matrix changes no
//! energy, so the gain of the lines alone decides how long the sound takes to decay, exactly and
//! at any sample rate. A low-pass filter in each line lets treble decay faster, like the air and
//! the walls of a room.
//!
//! The delay lines are too large to run twice during a change of the settings. Instead there is
//! one set of them, which moves from the old settings to the new ones. Where the length of a line
//! changes, it is read at both positions meanwhile.

use std::f64::consts::PI;

use serde::{Deserialize, Serialize};

use crate::{
    biquad::{BUTTERWORTH_Q, Biquad, Coefficients, Filter, FilterKind},
    memory,
};

pub const PRE_DELAY_RANGE: (f64, f64) = (0.0, 200.0);
pub const LOW_CUT_RANGE: (f64, f64) = (20.0, 1000.0);
pub const HIGH_CUT_RANGE: (f64, f64) = (1000.0, 20_000.0);

/// Seconds until the sound has decayed by 60 dB, in the smallest and in the largest room.
const DECAY_RANGE: (f64, f64) = (0.25, 8.0);
/// Length of the delay lines in the largest room, in seconds.
const LINE_RANGE: (f64, f64) = (0.029, 0.097);
/// The same in the smallest room, as a share of it.
const SMALLEST: f64 = 0.2;
/// Where the damping is measured, in Hz.
const DAMPING_FREQ: f64 = 5000.0;
/// Share of the decay time that is left there at full damping.
const DAMPED_DECAY: f64 = 0.1;

const LINES: usize = 16;
/// Enough for every rate up to 384 kHz. Beyond that, rooms are smaller than they should be.
const LINE_SPACE: usize = 1 << 16;
const PRE_DELAY_SPACE: usize = 1 << 17;
const DIFFUSER_SPACE: usize = 1 << 13;
/// All-pass filters in front of the lines, for the left and the right side, in seconds.
const DIFFUSERS: [[f64; 4]; 2] = [
    [0.00477, 0.0036, 0.01273, 0.00931],
    [0.00509, 0.00338, 0.01191, 0.00997],
];
const DIFFUSION: [f64; 4] = [0.75, 0.75, 0.625, 0.625];

/// All shares are between 0 and 1.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub enabled: bool,
    /// Size of the room, which also determines how long the sound decays.
    pub size: f64,
    /// Time before the first echo, in milliseconds.
    pub pre_delay_ms: f64,
    /// How much faster treble decays.
    pub damping: f64,
    /// Difference between the channels. 0 is a mono reverb.
    pub spread: f64,
    /// Range of the reverb, in Hz. The direct sound is not affected.
    pub low_cut: f64,
    pub high_cut: f64,
    /// Share of the reverb in the output.
    pub mix: f64,
}

impl Settings {
    /// Small room, studio booth, warm plate, concert hall and ambient space.
    pub const PRESETS: [Self; 5] = [
        Self::new(0.18, 4.0, 0.45, 0.7, 120.0, 9000.0, 0.16),
        Self::new(0.05, 1.0, 0.7, 0.5, 180.0, 7000.0, 0.12),
        Self::new(0.45, 0.0, 0.55, 1.0, 150.0, 7500.0, 0.22),
        Self::new(0.68, 24.0, 0.5, 1.0, 80.0, 10_000.0, 0.28),
        Self::new(0.9, 45.0, 0.35, 1.0, 200.0, 12_000.0, 0.4),
    ];

    const fn new(
        size: f64,
        pre_delay_ms: f64,
        damping: f64,
        spread: f64,
        low_cut: f64,
        high_cut: f64,
        mix: f64,
    ) -> Self {
        Self {
            enabled: false,
            size,
            pre_delay_ms,
            damping,
            spread,
            low_cut,
            high_cut,
            mix,
        }
    }

    /// Time until the reverb has decayed by 60 dB, in seconds.
    #[must_use]
    pub fn decay_seconds(&self) -> f64 {
        let (shortest, longest) = DECAY_RANGE;
        shortest * (longest / shortest).powf(self.size.clamp(0.0, 1.0))
    }

    pub(crate) fn is_valid(&self) -> bool {
        [
            self.size,
            self.pre_delay_ms,
            self.damping,
            self.spread,
            self.low_cut,
            self.high_cut,
            self.mix,
        ]
        .iter()
        .all(|x| x.is_finite())
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self::PRESETS[0]
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Line {
    length: usize,
    /// Level after one round.
    gain: f64,
    /// Pole of the low-pass filter.
    pole: f64,
}

/// Everything that follows from the settings.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Tuning {
    is_on: bool,
    dry: f64,
    wet: f64,
    spread: f64,
    pre_delay: usize,
    lines: [Line; LINES],
    low_cut: Coefficients,
    high_cut: Coefficients,
}

impl Tuning {
    fn new(settings: &Settings, sample_rate: f64) -> Self {
        let size = settings.size.clamp(0.0, 1.0);
        let damping = settings.damping.clamp(0.0, 1.0);
        let mix = settings.mix.clamp(0.0, 1.0);
        let decay = settings.decay_seconds();
        let (shortest, longest) = LINE_RANGE;
        let damping_cos = (2.0 * PI * DAMPING_FREQ.min(sample_rate * 0.45) / sample_rate).cos();

        let mut energy = 0.0;
        let lines = std::array::from_fn(|i| {
            let position = i as f64 / (LINES - 1) as f64;
            let full = shortest * (longest / shortest).powf(position);
            let seconds = full * (SMALLEST + (1.0 - SMALLEST) * size);
            let length = ((seconds * sample_rate).round() as usize).clamp(1, LINE_SPACE - 1);
            let gain = 10f64.powf(-3.0 * length as f64 / (decay * sample_rate));
            energy += gain * gain / LINES as f64;
            let damped_decay = 1.0 - (1.0 - DAMPED_DECAY) * damping;
            let treble = gain.powf(1.0 / damped_decay - 1.0);
            Line {
                length,
                gain,
                pole: low_pass_pole(treble, damping_cos),
            }
        });
        // The reverb of a steady sound is then about as loud as the sound itself, however long
        // it lasts.
        let loudness = ((1.0 - energy) / (energy * LINES as f64)).sqrt();
        let (low, high) = PRE_DELAY_RANGE;
        let pre_delay = settings.pre_delay_ms.clamp(low, high) / 1000.0 * sample_rate;
        let cut = |kind, freq: f64, (low, high): (f64, f64)| {
            let freq = freq.clamp(low, high);
            Filter::new(kind, freq, 0.0, BUTTERWORTH_Q).coefficients(sample_rate)
        };
        Self {
            is_on: true,
            dry: 1.0 - mix,
            wet: mix * loudness,
            spread: settings.spread.clamp(0.0, 1.0),
            pre_delay: (pre_delay.round() as usize).min(PRE_DELAY_SPACE - 1),
            lines,
            low_cut: cut(FilterKind::HighPass, settings.low_cut, LOW_CUT_RANGE),
            high_cut: cut(FilterKind::LowPass, settings.high_cut, HIGH_CUT_RANGE),
        }
    }

    /// The same room, of which nothing is heard.
    const fn silent(self) -> Self {
        Self {
            is_on: false,
            dry: 1.0,
            wet: 0.0,
            ..self
        }
    }
}

/// Pole of a one-pole low-pass filter with the given gain at the frequency with this cosine.
fn low_pass_pole(gain: f64, cos: f64) -> f64 {
    let power = gain * gain;
    let rest = 1.0 - power;
    if rest < 1e-9 {
        return 0.0;
    }
    let half = 1.0 - power * cos;
    (half - (half * half - rest * rest).max(0.0).sqrt()) / rest
}

fn mix(a: f64, b: f64, weight: f64) -> f64 {
    a + (b - a) * weight
}

fn mix_coefficients(a: &Coefficients, b: &Coefficients, weight: f64) -> Coefficients {
    // All stable filters form a triangle in the plane of a1 and a2, so everything between two
    // stable ones is stable as well.
    Coefficients {
        b0: mix(a.b0, b.b0, weight),
        b1: mix(a.b1, b.b1, weight),
        b2: mix(a.b2, b.b2, weight),
        a1: mix(a.a1, b.a1, weight),
        a2: mix(a.a2, b.a2, weight),
    }
}

/// Ring buffers in one piece of memory that share a clock.
#[derive(Debug)]
struct Delays {
    memory: Vec<f64>,
    /// Frames since the start. What lies before counts as silence, so that starting over does
    /// not require clearing the memory.
    time: usize,
}

impl Delays {
    #[inline]
    fn index(&self, ring: &Ring, delay: usize) -> usize {
        // Rings start at different places, which makes better use of the processor's cache.
        ring.start + (self.time.wrapping_sub(delay).wrapping_add(ring.skew) & ring.mask)
    }

    #[inline]
    fn read(&self, ring: &Ring, delay: usize) -> f64 {
        if delay > self.time {
            return 0.0;
        }
        self.memory[self.index(ring, delay)]
    }

    #[inline]
    fn write(&mut self, ring: &Ring, x: f64) {
        let index = self.index(ring, 0);
        // A tail that never ends would slow the processor down.
        self.memory[index] = if x.abs() < 1e-30 { 0.0 } else { x };
    }
}

#[derive(Debug, Clone, Copy)]
struct Ring {
    start: usize,
    mask: usize,
    skew: usize,
}

/// Running reverb for one stereo stream.
#[derive(Debug)]
pub struct Reverb {
    delays: Delays,
    pre_delays: [Ring; 2],
    diffusers: [[(Ring, usize); 4]; 2],
    lines: [Ring; LINES],
    /// Memory of the low-pass filters in the lines.
    low: [f64; LINES],
    cuts: [[Biquad; 2]; 2],
    sample_rate: f64,
    current: Tuning,
    /// What `current` is changing to. Equal to it when there is no change.
    next: Tuning,
}

impl Reverb {
    /// Allocates everything that will ever be necessary.
    #[must_use]
    pub fn new(sample_rate: f64) -> Self {
        let size = LINES * LINE_SPACE + 2 * PRE_DELAY_SPACE + 8 * DIFFUSER_SPACE;
        let silent = Tuning::new(&Settings::default(), sample_rate).silent();
        let unused = Ring {
            start: 0,
            mask: 0,
            skew: 0,
        };
        let mut reverb = Self {
            delays: Delays {
                memory: memory::touched(0.0, size),
                time: 0,
            },
            pre_delays: [unused; 2],
            diffusers: [[(unused, 1); 4]; 2],
            lines: [unused; LINES],
            low: [0.0; LINES],
            cuts: [[Biquad::new(Coefficients::IDENTITY); 2]; 2],
            sample_rate,
            current: silent,
            next: silent,
        };
        reverb.restart(None, sample_rate);
        reverb
    }

    /// Starts over, without a transition.
    pub fn restart(&mut self, settings: Option<&Settings>, sample_rate: f64) {
        self.sample_rate = sample_rate;
        let mut start = 0;
        let mut count = 0;
        let mut ring = |space: usize, seconds: f64| {
            // Only as much as this rate needs, so that the memory in use stays in the cache.
            let needed = (seconds * sample_rate) as usize + 2;
            let ring = Ring {
                start,
                mask: needed.next_power_of_two().min(space) - 1,
                skew: count * 517,
            };
            start += space;
            count += 1;
            ring
        };
        self.lines = [(); LINES].map(|()| ring(LINE_SPACE, LINE_RANGE.1));
        self.pre_delays = [(); 2].map(|()| ring(PRE_DELAY_SPACE, PRE_DELAY_RANGE.1 / 1000.0));
        self.diffusers = DIFFUSERS.map(|side| {
            side.map(|seconds| {
                let ring = ring(DIFFUSER_SPACE, seconds);
                let length = (seconds * sample_rate).round() as usize;
                (ring, length.clamp(1, ring.mask))
            })
        });
        self.clear();
        self.current = match settings {
            Some(settings) => Tuning::new(settings, sample_rate),
            None => Tuning::new(&Settings::default(), sample_rate).silent(),
        };
        self.next = self.current;
    }

    fn clear(&mut self) {
        self.delays.time = 0;
        self.low = [0.0; LINES];
        self.cuts.iter_mut().flatten().for_each(Biquad::reset);
    }

    /// Begins a transition to other settings, or to none.
    pub fn change(&mut self, settings: Option<&Settings>) {
        self.next = match settings {
            Some(settings) => Tuning::new(settings, self.sample_rate),
            None => self.current.silent(),
        };
        if self.next.is_on && !self.current.is_on {
            self.clear();
            self.current = self.next.silent();
        }
    }

    /// Ends a transition.
    pub const fn finish_change(&mut self) {
        self.current = self.next;
    }

    /// Processes a frame. `weight` goes from 0 to 1 during a transition and is 1 otherwise.
    #[inline]
    pub fn process(&mut self, frame: [f64; 2], weight: f64) -> [f64; 2] {
        if !self.current.is_on && !self.next.is_on {
            return frame;
        }
        let (from, to) = (&self.current, &self.next);
        let is_changing = from != to && weight < 1.0;
        let delays = &mut self.delays;
        let read = |delays: &Delays, ring: &Ring, from: usize, to: usize| {
            let new = delays.read(ring, to);
            if is_changing && from != to {
                mix(delays.read(ring, from), new, weight)
            } else {
                new
            }
        };

        let mut input = [0.0; 2];
        for (side, ring) in self.pre_delays.iter().enumerate() {
            delays.write(ring, frame[side]);
            let mut x = read(delays, ring, from.pre_delay, to.pre_delay);
            for ((ring, length), gain) in self.diffusers[side].iter().zip(DIFFUSION) {
                let delayed = delays.read(ring, *length);
                let stored = x - gain * delayed;
                delays.write(ring, stored);
                x = delayed + gain * stored;
            }
            input[side] = x;
        }

        let mut rounds = [0.0; LINES];
        for (i, ring) in self.lines.iter().enumerate() {
            let (from, to) = (&from.lines[i], &to.lines[i]);
            let x = read(delays, ring, from.length, to.length);
            let (mut gain, mut pole) = (to.gain, to.pole);
            if is_changing {
                gain = mix(from.gain, gain, weight);
                pole = mix(from.pole, pole, weight);
            }
            self.low[i] = x + (self.low[i] - x) * pole;
            rounds[i] = self.low[i] * gain;
        }

        hadamard(&mut rounds);
        // Any two results of the matrix have nothing in common, just like the channels should.
        let mut output = [rounds[5] * 4.0, rounds[10] * 4.0];
        for (i, ring) in self.lines.iter().enumerate() {
            delays.write(ring, rounds[i] + input[i % 2]);
        }
        delays.time += 1;

        let (mut dry, mut wet, mut spread) = (to.dry, to.wet, to.spread);
        let (mut low_cut, mut high_cut) = (to.low_cut, to.high_cut);
        if is_changing {
            dry = mix(from.dry, dry, weight);
            wet = mix(from.wet, wet, weight);
            spread = mix(from.spread, spread, weight);
            low_cut = mix_coefficients(&from.low_cut, &low_cut, weight);
            high_cut = mix_coefficients(&from.high_cut, &high_cut, weight);
        }
        for (x, [low, high]) in output.iter_mut().zip(&mut self.cuts) {
            low.set_coefficients(low_cut);
            high.set_coefficients(high_cut);
            *x = high.process(low.process(*x)) * wet;
        }
        let [left, right] = crate::stereo::widen(output, spread);
        [frame[0] * dry + left, frame[1] * dry + right]
    }

    pub fn flush_denormals(&mut self) {
        for x in &mut self.low {
            if x.abs() < 1e-30 {
                *x = 0.0;
            }
        }
        for cut in self.cuts.iter_mut().flatten() {
            cut.flush_denormals();
        }
    }
}

/// Multiplies with a normalised Hadamard matrix.
#[inline]
fn hadamard(x: &mut [f64; LINES]) {
    let mut half = 1;
    while half < LINES {
        for block in x.chunks_exact_mut(2 * half) {
            let (first, second) = block.split_at_mut(half);
            for (a, b) in first.iter_mut().zip(second) {
                (*a, *b) = (*a + *b, *a - *b);
            }
        }
        half *= 2;
    }
    for x in x {
        // 1 / √16
        *x *= 0.25;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FS: f64 = 48_000.0;

    /// Reverb alone, without the direct sound and in full range.
    fn room(size: f64, damping: f64) -> Settings {
        Settings {
            enabled: true,
            ..Settings::new(size, 0.0, damping, 1.0, 20.0, 20_000.0, 1.0)
        }
    }

    fn impulse_response(settings: &Settings, rate: f64, seconds: f64) -> Vec<[f64; 2]> {
        let mut reverb = Reverb::new(rate);
        reverb.restart(Some(settings), rate);
        (0..(rate * seconds) as usize)
            .map(|i| reverb.process([if i == 0 { 1.0 } else { 0.0 }; 2], 1.0))
            .collect()
    }

    fn energy(frames: &[[f64; 2]]) -> f64 {
        frames.iter().flatten().map(|x| x * x).sum()
    }

    /// Time for a decay of 60 dB, from the energy that is left after each moment.
    fn decay(response: &[[f64; 2]], rate: f64) -> f64 {
        let mut left = 0.0;
        let mut levels: Vec<f64> = Vec::new();
        for frame in response.iter().rev() {
            left += frame[0] * frame[0] + frame[1] * frame[1];
            levels.push(left);
        }
        levels.reverse();
        let time = |db: f64| {
            let limit = levels[0] * 10f64.powf(db / 10.0);
            levels.iter().position(|l| *l < limit).unwrap() as f64 / rate
        };
        2.0 * (time(-35.0) - time(-5.0))
    }

    #[test]
    fn an_impulse_decays_in_the_time_of_the_room() {
        for rate in [44_100.0, 48_000.0, 192_000.0] {
            for size in [0.0, 0.4, 0.8] {
                let settings = room(size, 0.0);
                let expected = settings.decay_seconds();
                let response = impulse_response(&settings, rate, expected * 1.2);
                let measured = decay(&response, rate);
                // The all-pass filters in front have a short tail of their own.
                assert!(
                    (-0.01..0.04).contains(&(measured - expected)),
                    "{size} at {rate}: {measured} instead of {expected}"
                );
            }
        }
    }

    #[test]
    fn treble_decays_faster_with_damping() {
        let band = |damping: f64, freq: f64| {
            let response = impulse_response(&room(0.6, damping), FS, 3.0);
            let filter = Filter::new(FilterKind::BandPass, freq, 0.0, 2.0).coefficients(FS);
            // Twice, so that bass, which lasts longest, does not shine through.
            let mut filters = [[Biquad::new(filter); 2]; 2];
            let filtered = response.iter().map(|frame| {
                let mut frame = *frame;
                for [left, right] in &mut filters {
                    frame = [left.process(frame[0]), right.process(frame[1])];
                }
                frame
            });
            decay(&filtered.collect::<Vec<_>>(), FS)
        };
        let full = room(0.6, 0.0).decay_seconds();
        assert!((band(0.0, 5000.0) / full - 1.0).abs() < 0.15);
        assert!(band(0.5, 5000.0) / full < 0.7);
        assert!(band(0.9, 5000.0) / full < 0.35);
        assert!(band(0.9, 100.0) / full > 0.8, "bass is left alone");
    }

    #[test]
    fn the_reverb_is_dense_and_different_on_both_sides() {
        let response = impulse_response(&room(0.6, 0.2), FS, 1.0);
        // After a tenth of a second, hardly any sample is silent.
        let part = &response[9600..14_400];
        let mean = (energy(part) / 9600.0).sqrt();
        let silent = part.iter().filter(|f| f[0].abs() < mean * 1e-3).count();
        assert!(silent < 100, "{silent}");
        let product: f64 = part.iter().map(|[l, r]| l * r).sum();
        assert!((2.0 * product / energy(part)).abs() < 0.1);

        let mono = Settings {
            spread: 0.0,
            ..room(0.6, 0.2)
        };
        let response = impulse_response(&mono, FS, 0.5);
        assert!(response.iter().all(|[l, r]| (l - r).abs() < 1e-12));
    }

    #[test]
    fn the_first_echo_comes_after_the_pre_delay() {
        let first = |ms: f64| {
            let settings = Settings {
                pre_delay_ms: ms,
                ..room(0.5, 0.0)
            };
            let response = impulse_response(&settings, FS, 0.4);
            response.iter().position(|f| f[0].abs() > 1e-9).unwrap()
        };
        assert_eq!(first(100.0) - first(0.0), 4800);
        assert_eq!(first(200.0) - first(0.0), 9600);
    }

    #[test]
    fn loudness_does_not_depend_on_the_room() {
        for size in [0.0, 0.3, 0.6, 1.0] {
            let mut reverb = Reverb::new(FS);
            reverb.restart(Some(&room(size, 0.0)), FS);
            let mut state = 1u64;
            let mut noise = || {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                (state >> 33) as f64 / f64::from(1u32 << 30) - 1.0
            };
            let (mut sound, mut result) = (0.0, 0.0);
            for i in 0..480_000 {
                let input = [noise(), noise()];
                let output = reverb.process(input, 1.0);
                if i > 240_000 {
                    sound += energy(&[input]);
                    result += energy(&[output]);
                }
            }
            let difference = 10.0 * f64::log10(result / sound);
            assert!(difference.abs() < 2.0, "{size}: {difference}");
        }
    }

    #[test]
    fn cuts_limit_the_range_of_the_reverb_only() {
        let level = |settings: &Settings, freq: f64| {
            let mut reverb = Reverb::new(FS);
            reverb.restart(Some(settings), FS);
            let sine = |i: u32| (2.0 * PI * freq * f64::from(i) / FS).sin();
            let output = (0..96_000).map(|i| reverb.process([sine(i); 2], 1.0));
            let output: Vec<_> = output.collect();
            (energy(&output[48_000..]) / 48_000.0).sqrt()
        };
        let narrow = Settings {
            low_cut: 500.0,
            high_cut: 2000.0,
            ..room(0.5, 0.0)
        };
        assert!(level(&narrow, 50.0) < 0.05 && level(&narrow, 15_000.0) < 0.05);
        let dry = Settings { mix: 0.0, ..narrow };
        assert!((level(&dry, 50.0) - 1.0).abs() < 1e-3);
    }

    #[test]
    fn transitions_are_smooth_and_silence_remains_silent() {
        let mut reverb = Reverb::new(FS);
        let steps = [
            Some(Settings::PRESETS[3]),
            Some(Settings::PRESETS[1]),
            None,
            Some(Settings::PRESETS[4]),
            Some(room(1.0, 0.0)),
            Some(room(0.0, 1.0)),
        ];
        let mut output = Vec::new();
        let mut time = 0.0;
        for step in steps.iter().cycle().take(30) {
            reverb.change(step.as_ref());
            for i in 1..=2400 {
                let weight = (f64::from(i) / 960.0).min(1.0);
                let weight = 0.5 - 0.5 * (PI * weight).cos();
                let x = 0.25 * (2.0 * PI * 100.0 * time / FS).sin();
                output.push(reverb.process([x; 2], weight)[0]);
                if i == 960 {
                    reverb.finish_change();
                }
                time += 1.0;
            }
        }
        let roughness = output
            .windows(3)
            .map(|w| (w[0] - 2.0 * w[1] + w[2]).abs())
            .fold(0.0, f64::max);
        assert!(roughness < 0.002, "{roughness}");

        // Nothing of the old sound is left after it has been off.
        reverb.change(None);
        reverb.finish_change();
        assert_eq!(reverb.process([0.5, -0.5], 1.0), [0.5, -0.5]);
        reverb.change(Some(&room(1.0, 0.0)));
        reverb.finish_change();
        for _ in 0..20_000 {
            assert_eq!(reverb.process([0.0; 2], 1.0), [0.0; 2]);
        }
    }

    #[test]
    fn presets_and_extremes_stay_bounded_at_every_rate() {
        let extreme = |x: f64| Settings::new(x, x * 1e9, x, x, x * 1e9, x * 1e9, x);
        let settings = Settings::PRESETS
            .into_iter()
            .chain([extreme(-1.0), extreme(2.0)]);
        for settings in settings {
            for rate in [8000.0, 44_100.0, 384_000.0, 768_000.0] {
                let mut reverb = Reverb::new(rate);
                reverb.restart(Some(&settings), rate);
                for i in 0..40_000 {
                    let x = if i / 100 % 2 == 0 { 1.0 } else { -1.0 };
                    for y in reverb.process([x, -x], 1.0) {
                        assert!(y.abs() < 8.0, "{y} {settings:?} {rate}");
                    }
                }
            }
        }
    }
}
