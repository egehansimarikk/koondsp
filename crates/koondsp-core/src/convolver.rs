// SPDX-License-Identifier: GPL-3.0-or-later
//! Convolution with long impulse responses, without any delay.
//!
//! The response is cut into partitions of [`BLOCK`] samples. The first one is applied directly,
//! sample by sample. The influence of all others on the current block of output depends only on
//! blocks of input that are already complete. It is calculated ahead with the overlap-save
//! method: each block of input is transformed once, multiplied with the spectra of all partitions,
//! and the sum is transformed back once.
//!
//! The multiplications are spread evenly over the duration of a block, so that the processor load
//! is the same in every cycle however small those are.
//!
//! Up to two kernels run on the same input at the same time. That lets the engine fade from one
//! response to another while both already know everything that was played before.

use std::{fmt, sync::Arc};

use realfft::{ComplexToReal, RealFftPlanner, RealToComplex, num_complex::Complex};

use crate::{impulse::Impulse, memory};

/// Samples per partition.
const BLOCK: usize = 512;
const FFT: usize = 2 * BLOCK;
const BINS: usize = BLOCK + 1;
/// Longest usable response, in samples: 5.4 seconds at 48 kHz.
pub const MAX_TAPS: usize = 1 << 18;
const MAX_PARTITIONS: usize = MAX_TAPS / BLOCK;
/// Samples over which the end fades out if a response has to be shortened.
const FADE_OUT: usize = 1024;
/// Samples between two portions of work. Divides `BLOCK`.
const PORTION: usize = 16;

type Spectrum = [Complex<f32>];
const ZERO: Complex<f32> = Complex { re: 0.0, im: 0.0 };

/// An impulse response prepared for one sample rate.
pub struct Kernel {
    sample_rate: u32,
    partitions: usize,
    responses: Vec<Response>,
    /// `(input, output, index into responses)`
    routes: &'static [(usize, usize, usize)],
    is_shortened: bool,
}

struct Response {
    /// First partition, backwards.
    head: Vec<f32>,
    /// Spectra of all other partitions, one after the other.
    tail: Vec<Complex<f32>>,
}

impl Kernel {
    /// Prepares a response, resampling it if necessary. One that would make any frequency louder
    /// is turned down as a whole, so that its highest gain is 0 dB.
    ///
    /// This takes a while and must not run on the audio thread.
    #[must_use]
    pub fn new(impulse: &Impulse, sample_rate: u32) -> Self {
        let resampled = impulse.resampled(sample_rate);
        let mut channels = resampled.channels().to_vec();
        let is_shortened = channels[0].len() > MAX_TAPS;
        if is_shortened {
            for channel in &mut channels {
                channel.truncate(MAX_TAPS);
                for (i, x) in channel.iter_mut().rev().take(FADE_OUT).enumerate() {
                    *x *= i as f32 / FADE_OUT as f32;
                }
            }
        }
        let routes: &[_] = match channels.len() {
            1 => &[(0, 0, 0), (1, 1, 0)],
            2 => &[(0, 0, 0), (1, 1, 1)],
            _ => &[(0, 0, 0), (0, 1, 1), (1, 0, 2), (1, 1, 3)],
        };

        let mut planner = RealFftPlanner::new();
        let scale = 1.0 / highest_gain(&channels, routes, &mut planner).max(1.0);
        let partitions = channels[0].len().div_ceil(BLOCK);
        let forward = planner.plan_fft_forward(FFT);
        let response = |channel: &Vec<f32>| {
            let mut taps = channel.clone();
            taps.resize(partitions * BLOCK, 0.0);
            let (head, rest) = taps.split_at(BLOCK);
            let mut tail = vec![ZERO; (partitions - 1) * BINS];
            for (partition, spectrum) in rest.chunks(BLOCK).zip(tail.chunks_mut(BINS)) {
                let mut block = vec![0.0; FFT];
                // The transforms themselves are not normalised.
                for (to, from) in block.iter_mut().zip(partition) {
                    *to = from * scale / FFT as f32;
                }
                transform(
                    &*forward,
                    &mut block,
                    spectrum,
                    &mut forward.make_scratch_vec(),
                );
            }
            Response {
                head: head.iter().rev().map(|x| x * scale).collect(),
                tail,
            }
        };
        Self {
            sample_rate,
            partitions,
            responses: channels.iter().map(response).collect(),
            routes,
            is_shortened,
        }
    }

    #[must_use]
    pub const fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Whether the end was cut off because the response exceeds [`MAX_TAPS`].
    #[must_use]
    pub const fn is_shortened(&self) -> bool {
        self.is_shortened
    }
}

impl fmt::Debug for Kernel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Kernel")
            .field("sample_rate", &self.sample_rate)
            .field("partitions", &self.partitions)
            .finish_non_exhaustive()
    }
}

/// Upper limit of how much louder any frequency gets on either side.
fn highest_gain(
    channels: &[Vec<f32>],
    routes: &[(usize, usize, usize)],
    planner: &mut RealFftPlanner<f32>,
) -> f32 {
    // Twice the length shows peaks that fall between the frequencies of the plain transform.
    let length = (2 * channels[0].len()).next_power_of_two();
    let fft = planner.plan_fft_forward(length);
    let magnitudes: Vec<Vec<f32>> = channels
        .iter()
        .map(|channel| {
            let mut padded = channel.clone();
            padded.resize(length, 0.0);
            let mut spectrum = fft.make_output_vec();
            transform(
                &*fft,
                &mut padded,
                &mut spectrum,
                &mut fft.make_scratch_vec(),
            );
            spectrum.iter().map(|c| c.norm()).collect()
        })
        .collect();
    let mut highest = 0.0f32;
    for output in 0..2 {
        let mut sums = vec![0.0f32; length / 2 + 1];
        for route in routes.iter().filter(|r| r.1 == output) {
            for (sum, magnitude) in sums.iter_mut().zip(&magnitudes[route.2]) {
                *sum += magnitude;
            }
        }
        highest = sums.into_iter().fold(highest, f32::max);
    }
    highest
}

fn transform(
    fft: &dyn RealToComplex<f32>,
    input: &mut [f32],
    output: &mut Spectrum,
    scratch: &mut Spectrum,
) {
    let result = fft.process_with_scratch(input, output, scratch);
    debug_assert!(result.is_ok(), "all buffers have the right length");
}

/// Spectra of the last blocks of input.
struct History {
    /// Ring of [`MAX_PARTITIONS`] spectra for each channel.
    spectra: [Vec<Complex<f32>>; 2],
    newest: usize,
    filled: usize,
}

impl History {
    /// Spectrum of the block that was completed `age` blocks before the newest one.
    fn spectrum(&self, channel: usize, age: usize) -> Option<&Spectrum> {
        if age >= self.filled {
            return None;
        }
        let slot = (self.newest + MAX_PARTITIONS - age) % MAX_PARTITIONS;
        Some(&self.spectra[channel][slot * BINS..][..BINS])
    }
}

/// How far a voice is from giving correct output.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Readiness {
    /// Waits for the next block to begin.
    Waiting,
    /// Calculates its first block.
    Preparing,
    Ready,
}

/// One kernel at work.
struct Voice {
    kernel: Option<Arc<Kernel>>,
    readiness: Readiness,
    /// Influence of the later partitions on the current block of output.
    tail: [Vec<f32>; 2],
    /// The same for the next block, under construction.
    sum: [Vec<Complex<f32>>; 2],
    /// Number of partitions the sum takes into account, including the first two, which it does
    /// not need or cannot know yet.
    done: usize,
}

impl Voice {
    fn new() -> Self {
        Self {
            kernel: None,
            readiness: Readiness::Ready,
            tail: [vec![0.0; BLOCK], vec![0.0; BLOCK]],
            sum: [vec![ZERO; BINS], vec![ZERO; BINS]],
            done: 2,
        }
    }

    fn start(&mut self, kernel: Option<Arc<Kernel>>, needs_history: bool) {
        self.readiness = if needs_history && kernel.is_some() {
            Readiness::Waiting
        } else {
            Readiness::Ready
        };
        self.kernel = kernel;
        for tail in &mut self.tail {
            tail.fill(0.0);
        }
        self.clear_sum();
    }

    fn clear_sum(&mut self) {
        for sum in &mut self.sum {
            sum.fill(ZERO);
        }
        self.done = 2;
    }

    #[inline]
    fn output(&self, input: &[Vec<f32>; 2], position: usize, frame: [f64; 2]) -> [f64; 2] {
        let Some(kernel) = &self.kernel else {
            return frame;
        };
        let mut output = [0, 1].map(|channel: usize| self.tail[channel][position]);
        for &(from, to, response) in kernel.routes {
            let samples = &input[from][position + 1..][..BLOCK];
            output[to] += dot(&kernel.responses[response].head, samples);
        }
        output.map(f64::from)
    }

    /// Adds as many partitions to the sum as are due after `position` samples of the block.
    /// The newest complete block is the one before the current, which the third partition covers.
    fn advance(&mut self, history: &History, position: usize) {
        let Some(kernel) = &self.kernel else { return };
        if self.readiness == Readiness::Waiting {
            return;
        }
        let later = kernel.partitions.saturating_sub(2);
        let target = 2 + (later * position).div_ceil(BLOCK);
        for partition in self.done..target {
            accumulate(&mut self.sum, kernel, history, partition, partition - 2);
        }
        self.done = self.done.max(target);
    }

    /// Called after a block of input was added to the history.
    fn finish_block(
        &mut self,
        history: &History,
        inverse: &dyn ComplexToReal<f32>,
        block: &mut [f32],
        scratch: &mut Spectrum,
    ) {
        let Some(kernel) = &self.kernel else { return };
        if self.readiness == Readiness::Waiting {
            self.clear_sum();
            self.readiness = Readiness::Preparing;
            return;
        }
        if kernel.partitions > 1 {
            accumulate(&mut self.sum, kernel, history, 1, 0);
            for (sum, tail) in self.sum.iter_mut().zip(&mut self.tail) {
                let result = inverse.process_with_scratch(sum, block, scratch);
                debug_assert!(result.is_ok(), "all buffers have the right length");
                tail.copy_from_slice(&block[BLOCK..]);
            }
        }
        self.clear_sum();
        self.readiness = Readiness::Ready;
    }
}

/// Adds the influence of one partition on the block of input with the given age.
fn accumulate(
    sum: &mut [Vec<Complex<f32>>; 2],
    kernel: &Kernel,
    history: &History,
    partition: usize,
    age: usize,
) {
    for &(from, to, response) in kernel.routes {
        let Some(input) = history.spectrum(from, age) else {
            return;
        };
        let response = &kernel.responses[response].tail[(partition - 1) * BINS..][..BINS];
        for ((sum, a), b) in sum[to].iter_mut().zip(input).zip(response) {
            sum.re += a.re * b.re - a.im * b.im;
            sum.im += a.re * b.im + a.im * b.re;
        }
    }
}

/// Sum of products. Added up in lanes, which the compiler turns into vector instructions.
fn dot(a: &[f32], b: &[f32]) -> f32 {
    let mut lanes = [0.0; 16];
    let (a, b) = (a.as_chunks::<16>().0, b.as_chunks::<16>().0);
    for (a, b) in a.iter().zip(b) {
        for i in 0..16 {
            lanes[i] += a[i] * b[i];
        }
    }
    lanes.iter().sum()
}

/// Audio side of the convolver. Apart from [`Convolver::new`] nothing here allocates.
pub struct Convolver {
    forward: Arc<dyn RealToComplex<f32>>,
    inverse: Arc<dyn ComplexToReal<f32>>,
    scratch: Vec<Complex<f32>>,
    block: Vec<f32>,
    /// The previous and the current block of each channel.
    input: [Vec<f32>; 2],
    position: usize,
    history: History,
    current: Voice,
    next: Voice,
    is_switching: bool,
}

impl Convolver {
    #[must_use]
    pub fn new() -> Self {
        let mut planner = RealFftPlanner::new();
        let (forward, inverse) = (planner.plan_fft_forward(FFT), planner.plan_fft_inverse(FFT));
        let scratch = forward.get_scratch_len().max(inverse.get_scratch_len());
        Self {
            forward,
            inverse,
            scratch: vec![ZERO; scratch],
            block: vec![0.0; FFT],
            input: [vec![0.0; FFT], vec![0.0; FFT]],
            position: 0,
            history: History {
                spectra: [0, 1].map(|_| memory::touched(ZERO, MAX_PARTITIONS * BINS)),
                newest: 0,
                filled: 0,
            },
            current: Voice::new(),
            next: Voice::new(),
            is_switching: false,
        }
    }

    /// Forgets everything and uses this kernel from now on.
    pub fn restart(&mut self, kernel: Option<Arc<Kernel>>) {
        self.forget_input();
        self.current.start(kernel, false);
        self.next.start(None, false);
        self.is_switching = false;
    }

    /// Whether this is the kernel in use, or the one that is being switched to.
    #[must_use]
    pub fn uses(&self, kernel: Option<&Arc<Kernel>>) -> bool {
        let voice = if self.is_switching {
            &self.next
        } else {
            &self.current
        };
        voice.kernel.as_ref().map(Arc::as_ptr) == kernel.map(Arc::as_ptr)
    }

    /// Starts to prepare another kernel. Until it is ready, [`Self::process`] returns nothing
    /// useful for it.
    ///
    /// That takes up to two blocks, even if nothing was running before. A response that starts
    /// with silence, like that of a linear-phase filter, would otherwise set in with a jump once
    /// its peak reaches the first sample that the convolver has heard.
    pub fn prepare(&mut self, kernel: Option<Arc<Kernel>>) {
        self.next.start(kernel, true);
        self.is_switching = true;
    }

    #[must_use]
    pub fn is_ready(&self) -> bool {
        !self.is_switching || self.next.readiness == Readiness::Ready
    }

    /// Drops the old kernel after a switch. The control side still holds it, so that no memory is
    /// freed here.
    pub fn finish_switch(&mut self) {
        if self.is_switching {
            std::mem::swap(&mut self.current, &mut self.next);
            self.next.kernel = None;
            self.is_switching = false;
            if !self.is_running() {
                self.forget_input();
            }
        }
    }

    const fn is_running(&self) -> bool {
        self.current.kernel.is_some() || self.next.kernel.is_some()
    }

    fn forget_input(&mut self) {
        for input in &mut self.input {
            input.fill(0.0);
        }
        self.position = 0;
        self.history.filled = 0;
    }

    /// Returns the frame as heard through the current and through the next kernel. Both are the
    /// same unless the convolver is switching.
    #[inline]
    pub fn process(&mut self, frame: [f64; 2]) -> ([f64; 2], [f64; 2]) {
        if !self.is_running() {
            return (frame, frame);
        }
        let position = self.position;
        for (input, x) in self.input.iter_mut().zip(frame) {
            input[BLOCK + position] = x as f32;
        }
        let current = self.current.output(&self.input, position, frame);
        let next = if self.is_switching {
            self.next.output(&self.input, position, frame)
        } else {
            current
        };

        self.position += 1;
        if self.position.is_multiple_of(PORTION) {
            self.current.advance(&self.history, self.position);
            self.next.advance(&self.history, self.position);
        }
        if self.position == BLOCK {
            self.finish_block();
        }
        (current, next)
    }

    fn finish_block(&mut self) {
        self.position = 0;
        let history = &mut self.history;
        history.newest = (history.newest + 1) % MAX_PARTITIONS;
        history.filled = (history.filled + 1).min(MAX_PARTITIONS);
        for (input, spectra) in self.input.iter_mut().zip(&mut history.spectra) {
            self.block.copy_from_slice(input);
            let spectrum = &mut spectra[history.newest * BINS..][..BINS];
            transform(&*self.forward, &mut self.block, spectrum, &mut self.scratch);
            input.copy_within(BLOCK.., 0);
        }
        for voice in [&mut self.current, &mut self.next] {
            voice.finish_block(
                &self.history,
                &*self.inverse,
                &mut self.block,
                &mut self.scratch,
            );
        }
    }
}

impl Default for Convolver {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Convolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Convolver")
            .field("current", &self.current.kernel)
            .field("next", &self.next.kernel)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FS: u32 = 48_000;

    /// Reproducible noise between -1 and 1.
    fn noise(seed: u32, length: usize) -> Vec<f32> {
        let mut state = seed;
        let mut next = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (f64::from(state) / f64::from(u32::MAX) * 2.0 - 1.0) as f32
        };
        (0..length).map(|_| next()).collect()
    }

    /// Decaying noise that no frequency passes at more than 0 dB.
    fn response(seed: u32, length: usize) -> Vec<f32> {
        let decay = |i: usize| (-4.0 * i as f32 / length as f32).exp();
        let noise = noise(seed, length);
        let taps: Vec<f32> = noise
            .iter()
            .enumerate()
            .map(|(i, x)| x * decay(i))
            .collect();
        let sum: f32 = taps.iter().map(|x| x.abs()).sum();
        taps.iter().map(|x| x / sum / 2.0).collect()
    }

    fn kernel(channels: Vec<Vec<f32>>) -> Arc<Kernel> {
        Arc::new(Kernel::new(&Impulse::new(FS, channels).unwrap(), FS))
    }

    /// Convolution by definition.
    fn reference(input: &[f32], taps: &[f32]) -> Vec<f64> {
        (0..input.len())
            .map(|n| {
                let pairs = taps.iter().zip(input[..=n].iter().rev());
                pairs.map(|(h, x)| f64::from(*h) * f64::from(*x)).sum()
            })
            .collect()
    }

    fn run(convolver: &mut Convolver, left: &[f32], right: &[f32]) -> [Vec<f64>; 2] {
        let frames = left.iter().zip(right);
        let frames = frames.map(|(l, r)| convolver.process([f64::from(*l), f64::from(*r)]).0);
        let (left, right) = frames.map(|[l, r]| (l, r)).unzip();
        [left, right]
    }

    #[track_caller]
    fn assert_close(actual: &[f64], expected: &[f64]) {
        assert_eq!(actual.len(), expected.len());
        for (i, (a, b)) in actual.iter().zip(expected).enumerate() {
            assert!((a - b).abs() < 2e-6, "sample {i}: {a} instead of {b}");
        }
    }

    #[test]
    fn an_impulse_returns_the_response_at_once_and_exactly() {
        // Around every kind of border between partitions.
        for length in [1, 2, 511, 512, 513, 1024, 1025, 1536, 1537, 5000, 20_000] {
            let taps = response(length as u32, length);
            for start in [0, 1, 300, 511, 512] {
                let mut convolver = Convolver::new();
                convolver.restart(Some(kernel(vec![taps.clone()])));
                let mut input = vec![0.0; start + length + 1000];
                input[start] = 1.0;
                let [left, right] = run(&mut convolver, &input, &vec![0.0; input.len()]);
                let mut expected = vec![0.0; input.len()];
                for (to, from) in expected[start..].iter_mut().zip(&taps) {
                    *to = f64::from(*from);
                }
                assert_close(&left, &expected);
                assert!(right.iter().all(|x| x.abs() < 1e-9));
            }
        }
    }

    #[test]
    fn mono_stereo_and_true_stereo_match_direct_convolution() {
        let (left, right) = (noise(1, 6000), noise(2, 6000));
        let taps: Vec<Vec<f32>> = (3..7).map(|seed| response(seed, 2500)).collect();
        let sum = |a: Vec<f64>, b: Vec<f64>| -> Vec<f64> {
            a.iter().zip(b).map(|(a, b)| a + b).collect()
        };
        for count in [1, 2, 4] {
            let mut convolver = Convolver::new();
            convolver.restart(Some(kernel(taps[..count].to_vec())));
            let output = run(&mut convolver, &left, &right);
            let expected = match count {
                1 => [reference(&left, &taps[0]), reference(&right, &taps[0])],
                2 => [reference(&left, &taps[0]), reference(&right, &taps[1])],
                _ => [
                    sum(reference(&left, &taps[0]), reference(&right, &taps[2])),
                    sum(reference(&left, &taps[1]), reference(&right, &taps[3])),
                ],
            };
            assert_close(&output[0], &expected[0]);
            assert_close(&output[1], &expected[1]);
        }
    }

    #[test]
    fn a_new_kernel_knows_what_was_played_before_it() {
        let input = noise(9, 12_000);
        let (old, new) = (response(1, 3000), response(2, 4000));
        for start in [2048, 2049, 2500, 2559] {
            let mut convolver = Convolver::new();
            convolver.restart(Some(kernel(vec![old.clone()])));
            run(&mut convolver, &input[..start], &input[..start]);
            let next = kernel(vec![new.clone()]);
            convolver.prepare(Some(Arc::clone(&next)));
            assert!(convolver.uses(Some(&next)) && !convolver.is_ready());

            let expected = [reference(&input, &old), reference(&input, &new)];
            let mut switched_at = None;
            for i in start..input.len() {
                let is_ready = convolver.is_ready();
                let (a, b) = convolver.process([f64::from(input[i]); 2]);
                let current = usize::from(switched_at.is_some());
                assert!((a[0] - expected[current][i]).abs() < 2e-6, "{i}");
                if is_ready {
                    assert!((b[1] - expected[1][i]).abs() < 2e-6, "{i}");
                    if switched_at.is_none() && i > start + 2000 {
                        convolver.finish_switch();
                        switched_at = Some(i);
                    }
                }
                assert!(is_ready || i < start + 2 * BLOCK, "takes too long");
            }
            assert!(switched_at.is_some());
        }
    }

    #[test]
    fn without_a_kernel_nothing_changes() {
        let mut convolver = Convolver::new();
        let frame = [0.1, -1.7];
        assert_eq!(convolver.process(frame), (frame, frame));
        convolver.restart(Some(kernel(vec![vec![0.5]])));
        assert_eq!(convolver.process([0.5, 1.0]).0, [0.25, 0.5]);
        convolver.prepare(None);
        assert!(convolver.is_ready());
        assert_eq!(convolver.process([0.5, 1.0]), ([0.25, 0.5], [0.5, 1.0]));
        convolver.finish_switch();
        assert_eq!(convolver.process(frame), (frame, frame));
    }

    #[test]
    fn loud_responses_are_turned_down_and_quiet_ones_kept() {
        let first = |channels: Vec<Vec<f32>>| {
            let mut convolver = Convolver::new();
            convolver.restart(Some(kernel(channels)));
            convolver.process([1.0, 1.0]).0
        };
        assert_eq!(first(vec![vec![4.0]]), [1.0; 2]);
        assert_eq!(first(vec![vec![0.25]]), [0.25; 2]);
        // Balance between the sides is kept.
        assert_eq!(first(vec![vec![4.0], vec![2.0]]), [1.0, 0.5]);
        // Both inputs may reach one output at the same time.
        let quad = [1.0, 0.5, 1.0, 0.5].map(|x| vec![x]);
        assert_eq!(first(quad.into()), [1.0, 0.5]);
    }

    #[test]
    fn overlong_responses_are_shortened() {
        let mut taps = vec![0.0; MAX_TAPS + 5000];
        taps[0] = 0.4;
        taps[MAX_TAPS - 2000] = 0.3;
        *taps.last_mut().unwrap() = 0.2;
        let kernel = kernel(vec![taps]);
        assert!(kernel.is_shortened());
        assert_eq!(kernel.partitions, MAX_PARTITIONS);
        let mut convolver = Convolver::new();
        convolver.restart(Some(kernel));
        for i in 0..MAX_TAPS + 10_000 {
            let x = if i == 0 { 1.0 } else { 0.0 };
            let ([y, _], _) = convolver.process([x; 2]);
            let expected = match i {
                0 => 0.4,
                _ if i == MAX_TAPS - 2000 => 0.3,
                _ => 0.0,
            };
            assert!((y - expected).abs() < 1e-6, "{i}: {y}");
        }
    }
}
