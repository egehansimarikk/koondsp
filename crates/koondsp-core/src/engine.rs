// SPDX-License-Identifier: GPL-3.0-or-later
//! The real-time signal chain for one stereo stream: convolver, preamp, parametric and graphic
//! equalizer, bass boost, stereo width, crossfeed and limiter.
//!
//! [`create`] returns two halves. [`Controls`] stays with the control threads, [`Engine`] moves to
//! the audio thread. They share a triple buffer for parameters and a few atomics for the meters:
//! neither side ever waits for the other, and [`Engine::process`] never allocates, frees or makes
//! a system call.
//!
//! New parameters take effect by crossfading from the old filter chain to the new one. That is
//! free of clicks for every kind of change, including another filter type or number of filters.
//! The convolver comes first because it needs to hear the same input before and after a change.
//!
//! Impulse responses are too large to be copied. The audio thread receives a reference, and
//! [`Controls`] keeps another one for as long as the audio thread might use it, so that the memory
//! is always freed on the control side.

use std::{
    f64::consts::PI,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering::Relaxed},
    },
};

use crate::{
    bass::{self, BassBoost},
    biquad::{Biquad, Coefficients, Filter, FilterKind},
    convolver::{Convolver, Kernel},
    crossfeed::{self, Crossfeed},
    graphic,
    limiter::{Limiter, db_to_gain},
    preset::Preset,
    stereo,
};

/// Highest number of parametric filters the engine runs. Further filters of a preset are ignored.
pub const MAX_FILTERS: usize = 32;

const CROSSFADE_SECONDS: f64 = 0.02;

/// Reference to an impulse response. Two are equal if they refer to the same one.
#[derive(Debug, Clone)]
struct KernelRef(Arc<Kernel>);

impl PartialEq for KernelRef {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// Up to `N` filters in one fixed-size value.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Filters<const N: usize> {
    filters: [Filter; N],
    count: usize,
}

impl<const N: usize> Filters<N> {
    const EMPTY: Self = Self {
        filters: [Filter::new(FilterKind::Peaking, 1000.0, 0.0, 1.0); N],
        count: 0,
    };

    fn new(filters: impl Iterator<Item = Filter>) -> Self {
        let mut this = Self::EMPTY;
        for (slot, filter) in this.filters.iter_mut().zip(filters) {
            *slot = filter;
            this.count += 1;
        }
        this
    }

    fn as_slice(&self) -> &[Filter] {
        &self.filters[..self.count]
    }
}

/// Everything the audio thread needs to know. Cloning it does not allocate.
#[derive(Debug, Clone, PartialEq)]
struct Parameters {
    enabled: bool,
    preamp_db: f64,
    equalizer: Filters<MAX_FILTERS>,
    graphic: Filters<{ graphic::MAX_BANDS }>,
    bass: Option<bass::Settings>,
    convolver: Option<(KernelRef, f64)>,
    width: Option<f64>,
    crossfeed: Option<crossfeed::Settings>,
}

impl Parameters {
    const BYPASS: Self = Self {
        enabled: false,
        preamp_db: 0.0,
        equalizer: Filters::EMPTY,
        graphic: Filters::EMPTY,
        bass: None,
        convolver: None,
        width: None,
        crossfeed: None,
    };

    fn new(preset: &Preset, kernel: Option<&Arc<Kernel>>, enabled: bool) -> Self {
        // Nobody should pass on such a preset, but noise at full volume would be a bad answer.
        if !enabled || !preset.is_valid() {
            return Self::BYPASS;
        }
        let effects = &preset.effects;
        let graphic = Some(&effects.graphic).filter(|g| g.enabled);
        let (low, high) = stereo::WIDTH_RANGE;
        Self {
            enabled: true,
            preamp_db: preset.preamp_db,
            equalizer: Filters::new(preset.filters.iter().copied()),
            graphic: Filters::new(graphic.into_iter().flat_map(|g| g.filters())),
            bass: Some(effects.bass).filter(|b| b.enabled),
            convolver: kernel
                .filter(|_| effects.convolver.enabled)
                .map(|k| (KernelRef(Arc::clone(k)), effects.convolver.gain_db)),
            width: Some(effects.stereo)
                .filter(|s| s.enabled)
                .map(|s| s.width.clamp(low, high)),
            crossfeed: Some(effects.crossfeed).filter(|c| c.enabled),
        }
    }

    /// The kernel, unless it was made for another sample rate. After a change of the rate, a
    /// suitable one arrives a moment later.
    fn kernel(&self, sample_rate: f64) -> Option<&Arc<Kernel>> {
        let (KernelRef(kernel), _) = self.convolver.as_ref()?;
        (f64::from(kernel.sample_rate()) == sample_rate).then_some(kernel)
    }
}

/// Peak levels since the previous reading, as linear amplitudes (1.0 is full scale).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Peaks {
    pub input: [f32; 2],
    pub output: [f32; 2],
}

/// Highest absolute sample values, kept as the bits of non-negative `f32` numbers. Those sort
/// exactly like the numbers themselves, so an integer maximum is all it takes.
#[derive(Debug, Default)]
struct PeakTracker([AtomicU32; 4]);

impl PeakTracker {
    fn record(&self, peaks: [f32; 4]) {
        for (cell, peak) in self.0.iter().zip(peaks) {
            cell.fetch_max(peak.to_bits(), Relaxed);
        }
    }

    fn take(&self) -> Peaks {
        let [a, b, c, d] = [0, 1, 2, 3].map(|i| f32::from_bits(self.0[i].swap(0, Relaxed)));
        Peaks {
            input: [a, b],
            output: [c, d],
        }
    }
}

/// Creates a connected pair. The engine passes audio through until it receives a preset.
#[must_use]
pub fn create() -> (Controls, Engine) {
    let (input, output) = triple_buffer::triple_buffer(&Parameters::BYPASS);
    let peaks = Arc::new(PeakTracker::default());
    let controls = Controls {
        parameters: input,
        peaks: Arc::clone(&peaks),
        kernel: None,
        kept: Vec::new(),
    };
    (controls, Engine::new(output, peaks))
}

/// Control side of the engine.
#[derive(Debug)]
pub struct Controls {
    parameters: triple_buffer::Input<Parameters>,
    peaks: Arc<PeakTracker>,
    kernel: Option<Arc<Kernel>>,
    /// Every kernel that the audio thread may still refer to.
    kept: Vec<Arc<Kernel>>,
}

impl Controls {
    /// Replaces preset and bypass state together. If the audio thread has not picked up an earlier
    /// change yet, that one is skipped.
    pub fn set(&mut self, preset: &Preset, enabled: bool) {
        let parameters = Parameters::new(preset, self.kernel.as_ref(), enabled);
        self.parameters.write(parameters);
        // A count of one means that only this list refers to the kernel.
        self.kept.retain(|kernel| Arc::strong_count(kernel) > 1);
    }

    /// Chooses the impulse response that the next call of [`Self::set`] makes available to the
    /// convolver. It must have been made for the sample rate the engine runs at.
    pub fn set_kernel(&mut self, kernel: Option<Arc<Kernel>>) {
        if let Some(kernel) = &kernel
            && !self.kept.iter().any(|k| Arc::ptr_eq(k, kernel))
        {
            self.kept.push(Arc::clone(kernel));
        }
        self.kernel = kernel;
    }

    /// Returns the peaks since the last call and starts over.
    #[must_use]
    pub fn take_peaks(&self) -> Peaks {
        self.peaks.take()
    }
}

/// Running filters for both channels.
type Sections<const N: usize> = [[Biquad; 2]; N];

fn sections<const N: usize>(filters: &Filters<N>, sample_rate: f64) -> Sections<N> {
    let mut sections = [[Biquad::new(Coefficients::IDENTITY); 2]; N];
    for (section, filter) in sections.iter_mut().zip(filters.as_slice()) {
        *section = [Biquad::new(filter.coefficients(sample_rate)); 2];
    }
    sections
}

/// Continues from the filter memory of `previous` where a filter corresponds to the one before.
/// Its output then starts close to where it would be had it always been running.
fn continue_sections<const N: usize>(
    (sections, filters): (&mut Sections<N>, &Filters<N>),
    (old_sections, old_filters): (&Sections<N>, &Filters<N>),
    sample_rate: f64,
) {
    let pairs = filters.as_slice().iter().zip(old_filters.as_slice());
    for (i, (new, old)) in pairs.enumerate() {
        if new.kind == old.kind && new.enabled == old.enabled {
            sections[i] = old_sections[i];
            for section in &mut sections[i] {
                section.set_coefficients(new.coefficients(sample_rate));
            }
        }
    }
}

/// Everything between convolver and limiter.
#[derive(Debug, Clone)]
struct Chain {
    parameters: Parameters,
    gain: f64,
    equalizer: Sections<MAX_FILTERS>,
    graphic: Sections<{ graphic::MAX_BANDS }>,
    bass: Option<BassBoost>,
    crossfeed: Option<Crossfeed>,
}

impl Chain {
    fn new(parameters: Parameters, sample_rate: f64) -> Self {
        let convolver_db = match parameters.convolver {
            Some((_, gain_db)) if parameters.kernel(sample_rate).is_some() => gain_db,
            _ => 0.0,
        };
        Self {
            gain: db_to_gain(parameters.preamp_db + convolver_db),
            equalizer: sections(&parameters.equalizer, sample_rate),
            graphic: sections(&parameters.graphic, sample_rate),
            bass: parameters.bass.map(|b| BassBoost::new(&b, sample_rate)),
            crossfeed: parameters
                .crossfeed
                .map(|c| Crossfeed::new(&c, sample_rate)),
            parameters,
        }
    }

    /// Like [`Self::new`], but goes on where `previous` is now.
    fn following(previous: &Self, parameters: Parameters, sample_rate: f64) -> Self {
        let mut chain = Self::new(parameters, sample_rate);
        continue_sections(
            (&mut chain.equalizer, &chain.parameters.equalizer),
            (&previous.equalizer, &previous.parameters.equalizer),
            sample_rate,
        );
        continue_sections(
            (&mut chain.graphic, &chain.parameters.graphic),
            (&previous.graphic, &previous.parameters.graphic),
            sample_rate,
        );
        if let (Some(new), Some(old), Some(settings)) =
            (&mut chain.bass, &previous.bass, &chain.parameters.bass)
        {
            new.continue_from(old, sample_rate, settings);
        }
        if let (Some(new), Some(old)) = (&mut chain.crossfeed, &previous.crossfeed) {
            new.continue_from(old);
        }
        chain
    }

    #[inline]
    fn process(&mut self, frame: [f64; 2]) -> [f64; 2] {
        let [mut left, mut right] = frame.map(|x| x * self.gain);
        let equalizer = &mut self.equalizer[..self.parameters.equalizer.count];
        let graphic = &mut self.graphic[..self.parameters.graphic.count];
        for [l, r] in equalizer.iter_mut().chain(graphic) {
            left = l.process(left);
            right = r.process(right);
        }
        let mut frame = [left, right];
        if let Some(bass) = &mut self.bass {
            frame = bass.process(frame);
        }
        if let Some(width) = self.parameters.width {
            frame = stereo::widen(frame, width);
        }
        if let Some(crossfeed) = &mut self.crossfeed {
            frame = crossfeed.process(frame);
        }
        frame
    }

    fn flush_denormals(&mut self) {
        let equalizer = &mut self.equalizer[..self.parameters.equalizer.count];
        let graphic = &mut self.graphic[..self.parameters.graphic.count];
        for section in equalizer.iter_mut().chain(graphic).flatten() {
            section.flush_denormals();
        }
        if let Some(bass) = &mut self.bass {
            bass.flush_denormals();
        }
        if let Some(crossfeed) = &mut self.crossfeed {
            crossfeed.flush_denormals();
        }
    }
}

/// Audio side of the engine.
#[derive(Debug)]
pub struct Engine {
    parameters: triple_buffer::Output<Parameters>,
    peaks: Arc<PeakTracker>,
    sample_rate: f64,
    convolver: Convolver,
    /// Parameters that wait until the convolver is ready for them.
    pending: Option<Parameters>,
    current: Chain,
    /// Chain being faded in, while `fade_position` is below `fade_length`.
    next: Chain,
    fade_position: usize,
    fade_length: usize,
    limiter: Limiter,
}

impl Engine {
    fn new(parameters: triple_buffer::Output<Parameters>, peaks: Arc<PeakTracker>) -> Self {
        let sample_rate = crate::DEFAULT_SAMPLE_RATE;
        let chain = Chain::new(Parameters::BYPASS, sample_rate);
        let fade_length = (sample_rate * CROSSFADE_SECONDS) as usize;
        Self {
            parameters,
            peaks,
            sample_rate,
            convolver: Convolver::new(),
            pending: None,
            current: chain.clone(),
            next: chain,
            fade_position: fade_length,
            fade_length,
            limiter: Limiter::new(sample_rate),
        }
    }

    /// Processes `frames` stereo frames. `read` and `write` access the frame with the given index.
    ///
    /// `sample_rate` may change between calls, which restarts the filters.
    pub fn process(
        &mut self,
        sample_rate: f64,
        frames: usize,
        read: impl Fn(usize) -> [f32; 2],
        mut write: impl FnMut(usize, [f32; 2]),
    ) {
        if sample_rate != self.sample_rate {
            self.restart(sample_rate);
        }
        self.start_fade_if_changed();

        let mut peaks = [0f32; 4];
        for i in 0..frames {
            // A single NaN or infinity would otherwise stay in the filter memory for good.
            let input = read(i).map(|x| if x.is_finite() { x } else { 0.0 });
            let output = self.process_frame(input.map(f64::from));
            write(i, output);
            for (peak, x) in peaks
                .iter_mut()
                .zip([input[0], input[1], output[0], output[1]])
            {
                *peak = peak.max(x.abs());
            }
        }
        self.peaks.record(peaks);
        self.current.flush_denormals();
    }

    fn restart(&mut self, sample_rate: f64) {
        self.sample_rate = sample_rate;
        let parameters = self.parameters.read().clone();
        self.convolver
            .restart(parameters.kernel(sample_rate).map(Arc::clone));
        self.pending = None;
        self.current = Chain::new(parameters, sample_rate);
        self.fade_length = ((sample_rate * CROSSFADE_SECONDS) as usize).max(1);
        self.fade_position = self.fade_length;
        self.limiter = Limiter::new(sample_rate);
    }

    /// Changes that arrive during a fade wait for its end; only the latest one is kept.
    fn start_fade_if_changed(&mut self) {
        if self.is_fading() {
            return;
        }
        if self.pending.is_none() && self.parameters.updated() {
            let parameters = self.parameters.read().clone();
            if parameters != self.current.parameters {
                let kernel = parameters.kernel(self.sample_rate);
                if !self.convolver.uses(kernel) {
                    self.convolver.prepare(kernel.map(Arc::clone));
                }
                self.pending = Some(parameters);
            }
        }
        if self.convolver.is_ready()
            && let Some(parameters) = self.pending.take()
        {
            self.next = Chain::following(&self.current, parameters, self.sample_rate);
            self.fade_position = 0;
        }
    }

    const fn is_fading(&self) -> bool {
        self.fade_position < self.fade_length
    }

    #[inline]
    fn process_frame(&mut self, frame: [f64; 2]) -> [f32; 2] {
        let (frame, next_frame) = self.convolver.process(frame);
        let mut output = self.current.process(frame);
        let mut limit = self.current.parameters.enabled;
        if self.is_fading() {
            let next = self.next.process(next_frame);
            limit |= self.next.parameters.enabled;
            self.fade_position += 1;
            let progress = self.fade_position as f64 / self.fade_length as f64;
            let weight = 0.5 - 0.5 * (PI * progress).cos();
            for (out, next) in output.iter_mut().zip(next) {
                *out += (next - *out) * weight;
            }
            if !self.is_fading() {
                std::mem::swap(&mut self.current, &mut self.next);
                self.convolver.finish_switch();
                // Lets the control side free the old kernel.
                self.next.parameters.convolver = None;
            }
        }
        self.limiter.process(output, limit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        graphic::{GraphicEq, Layout},
        impulse::Impulse,
        limiter::CEILING_DB,
        response::chain_response_db,
    };
    use std::{
        sync::atomic::{AtomicBool, Ordering},
        thread,
    };

    const FS: f64 = 48_000.0;

    fn run(engine: &mut Engine, input: &[f32]) -> Vec<f32> {
        let mut output = vec![0.0; input.len()];
        engine.process(
            FS,
            input.len(),
            |i| [input[i]; 2],
            |i, [l, _]| output[i] = l,
        );
        output
    }

    fn sine(freq: f64, level: f64, start: usize, frames: usize) -> Vec<f32> {
        (start..start + frames)
            .map(|i| (level * (2.0 * PI * freq * i as f64 / FS).sin()) as f32)
            .collect()
    }

    fn peaking(freq: f64, gain: f64) -> Filter {
        Filter::new(FilterKind::Peaking, freq, gain, 1.4)
    }

    fn peak(samples: &[f32]) -> f64 {
        samples.iter().fold(0.0, |p, x| p.max(f64::from(x.abs())))
    }

    #[test]
    fn unconfigured_or_bypassed_engine_is_bit_transparent() {
        let (mut controls, mut engine) = create();
        let delay = engine.limiter.latency();
        let input: Vec<f32> = sine(997.0, 1.4, 0, 9600);
        assert_eq!(run(&mut engine, &input)[delay..], input[..9600 - delay]);

        let preset = Preset {
            preamp_db: -6.0,
            filters: vec![peaking(1000.0, 12.0)],
            ..Preset::default()
        };
        controls.set(&preset, true);
        assert_ne!(run(&mut engine, &input)[delay..], input[..9600 - delay]);
        controls.set(&preset, false);
        run(&mut engine, &sine(50.0, 0.1, 0, 96_000));
        assert_eq!(run(&mut engine, &input)[delay..], input[..9600 - delay]);
    }

    #[test]
    fn steady_state_matches_the_calculated_response() {
        let preset = Preset {
            preamp_db: -7.0,
            filters: vec![
                Filter::new(FilterKind::LowShelf, 105.0, 5.0, 0.7),
                peaking(2500.0, -4.0),
                peaking(6000.0, 3.0),
            ],
            ..Preset::default()
        };
        let (mut controls, mut engine) = create();
        controls.set(&preset, true);
        for freq in [60.0, 1000.0, 2500.0, 6100.0] {
            let output = run(&mut engine, &sine(freq, 0.25, 0, 48_000));
            let measured = 20.0 * (peak(&output[24_000..]) / 0.25).log10();
            let expected = -7.0 + chain_response_db(&preset.filters, &[freq], FS)[0];
            assert!(
                (measured - expected).abs() < 0.05,
                "{freq}: {measured} {expected}"
            );
        }
    }

    #[test]
    fn parameter_changes_do_not_click() {
        // Parameters jump between extremes every 10 ms, as fast as a wildly dragged slider.
        let presets = [
            Preset::default(),
            Preset {
                preamp_db: -12.0,
                filters: vec![peaking(200.0, 10.0), peaking(3000.0, -20.0)],
                ..Preset::default()
            },
            Preset {
                preamp_db: -3.0,
                filters: vec![Filter::new(FilterKind::HighPass, 400.0, 0.0, 0.7)],
                ..Preset::default()
            },
            Preset {
                preamp_db: 0.0,
                filters: vec![Filter::new(FilterKind::LowPass, 80.0, 0.0, 0.7); MAX_FILTERS],
                ..Preset::default()
            },
        ];
        let (mut controls, mut engine) = create();
        let mut output = Vec::new();
        for block in 0..400 {
            let enabled = block % 7 != 0;
            controls.set(&presets[block % presets.len()], enabled);
            output.extend(run(&mut engine, &sine(100.0, 0.25, block * 480, 480)));
        }
        // High-frequency content is what makes a click audible. The second difference of a 100 Hz
        // tone is minute, whereas a jump of just 1 % of full scale would show up as 0.01.
        let roughness = output
            .windows(3)
            .skip(200)
            .map(|w| (w[0] - 2.0 * w[1] + w[2]).abs())
            .fold(0.0, f32::max);
        assert!(roughness < 0.002, "{roughness}");
    }

    #[test]
    fn excessive_boost_is_limited_without_exceeding_the_ceiling() {
        let (mut controls, mut engine) = create();
        let preset = Preset {
            preamp_db: 12.0,
            filters: vec![peaking(1000.0, 20.0)],
            ..Preset::default()
        };
        controls.set(&preset, true);
        let output = run(&mut engine, &sine(1000.0, 1.0, 0, 48_000));
        let ceiling = db_to_gain(CEILING_DB);
        // The first samples still belong to the bypassed state before the change.
        assert!(peak(&output) <= ceiling);
        assert!(peak(&output[24_000..]) > ceiling * 0.95);
    }

    #[test]
    fn invalid_input_does_not_poison_the_filters() {
        let (mut controls, mut engine) = create();
        let preset = Preset {
            preamp_db: 0.0,
            filters: vec![peaking(1000.0, 3.0)],
            ..Preset::default()
        };
        controls.set(&preset, true);
        run(&mut engine, &[0.5, f32::NAN, f32::INFINITY, 0.5]);
        let output = run(&mut engine, &sine(1000.0, 0.1, 0, 4800));
        assert!(output.iter().all(|x| x.is_finite()));
        assert!(peak(&output) > 0.1);
    }

    #[test]
    fn peaks_are_reported_once() {
        let (controls, mut engine) = create();
        engine.process(FS, 200, |_| [0.5, -0.25], |_, _| {});
        let peaks = controls.take_peaks();
        assert_eq!(peaks.input, [0.5, 0.25]);
        assert_eq!(peaks.output, [0.5, 0.25]);
        assert_eq!(controls.take_peaks(), Peaks::default());
    }

    #[test]
    fn sample_rate_changes_keep_the_preset() {
        let (mut controls, mut engine) = create();
        let preset = Preset {
            preamp_db: -6.0,
            filters: vec![],
            ..Preset::default()
        };
        controls.set(&preset, true);
        for rate in [44_100.0, 96_000.0, 384_000.0] {
            let mut last = 0.0;
            engine.process(rate, 40_000, |_| [0.5; 2], |_, [l, _]| last = l);
            assert!((f64::from(last) - 0.5 * db_to_gain(-6.0)).abs() < 1e-6);
        }
    }

    /// Writes parameters from one thread while another one processes audio. Each preset encodes
    /// one number twice, so a mixture of two presets would give an impossible output level.
    #[test]
    fn concurrent_updates_are_never_torn_and_the_last_one_wins() {
        let (mut controls, mut engine) = create();
        let done = Arc::new(AtomicBool::new(false));
        let writer_done = Arc::clone(&done);
        let preset = |step: u32| {
            let gain = f64::from(step % 40) / 2.0;
            Preset {
                // Shelves at inaudibly low frequencies act as plain gain on the test signal.
                preamp_db: -gain * 16.0,
                filters: vec![Filter::new(FilterKind::HighShelf, 1.0, gain, 0.7); 16],
                ..Preset::default()
            }
        };
        let writer = thread::spawn(move || {
            for step in 0..50_000 {
                controls.set(&preset(step), true);
            }
            controls.set(&preset(7), true);
            writer_done.store(true, Ordering::Release);
            controls
        });
        let mut blocks = 0;
        while !done.load(Ordering::Acquire) {
            engine.start_fade_if_changed();
            for chain in [&engine.current, &engine.next] {
                let p = &chain.parameters;
                if p.enabled {
                    let gain = p.equalizer.filters[0].gain_db;
                    assert_eq!(p.equalizer.count, 16);
                    assert!(p.equalizer.as_slice().iter().all(|f| f.gain_db == gain));
                    assert_eq!(p.preamp_db, -gain * 16.0);
                }
            }
            run(&mut engine, &[0.1; 64]);
            blocks += 1;
        }
        assert!(blocks > 0);
        let _controls = writer.join().unwrap();
        run(&mut engine, &[0.1; 4800]);
        run(&mut engine, &[0.1; 4800]);
        assert_eq!(
            engine.current.parameters,
            Parameters::new(&preset(7), None, true)
        );
    }

    fn impulse(seed: f64, length: usize) -> Impulse {
        let taps = (0..length).map(|i| {
            let decay = (-5.0 * i as f64 / length as f64).exp();
            ((i as f64 * seed).sin() * decay * 0.2) as f32
        });
        Impulse::new(48_000, vec![taps.collect()]).unwrap()
    }

    fn all_effects() -> Preset {
        let mut preset = Preset {
            preamp_db: -14.0,
            filters: vec![peaking(700.0, 4.0)],
            ..Preset::default()
        };
        let effects = &mut preset.effects;
        effects.graphic = GraphicEq {
            enabled: true,
            layout: Layout::ThirdOctave,
            gains: (0..31).map(|i| f64::from(i % 5) - 2.0).collect(),
        };
        effects.bass.enabled = true;
        effects.stereo.enabled = true;
        effects.stereo.width = 1.5;
        effects.crossfeed.enabled = true;
        effects.convolver.enabled = true;
        effects.convolver.gain_db = -3.0;
        preset
    }

    #[test]
    fn graphic_equalizer_and_bass_boost_shape_the_sound_as_calculated() {
        let mut preset = all_effects();
        preset.effects.convolver.enabled = false;
        // For equal channels, the width has no effect and crossfeed hardly any at 30 Hz.
        let (mut controls, mut engine) = create();
        controls.set(&preset, true);
        let mut filters = preset.equalizer_filters();
        assert_eq!(filters.len(), 32);
        filters.push(preset.effects.bass.filter());
        for freq in [30.0, 63.0] {
            let output = run(&mut engine, &sine(freq, 0.1, 0, 96_000));
            let measured = 20.0 * (peak(&output[48_000..]) / 0.1).log10();
            let expected = -14.0 + chain_response_db(&filters, &[freq], FS)[0];
            assert!((measured - expected).abs() < 0.1, "{measured} {expected}");
        }
    }

    #[test]
    fn effects_can_be_switched_without_clicks() {
        let kernels = [0.11, 0.23].map(|seed| Arc::new(Kernel::new(&impulse(seed, 3000), 48_000)));
        let off = Preset {
            preamp_db: -14.0,
            ..Preset::default()
        };
        let mut convolver_only = off.clone();
        convolver_only.effects.convolver.enabled = true;
        let steps = [
            (all_effects(), Some(0)),
            (off, None),
            (all_effects(), Some(1)),
            (all_effects(), Some(0)),
            (convolver_only, Some(1)),
        ];
        let (mut controls, mut engine) = create();
        let mut output = Vec::new();
        for block in 0..400 {
            let (preset, kernel) = &steps[(block / 7) % steps.len()];
            controls.set_kernel(kernel.map(|i| Arc::clone(&kernels[i])));
            controls.set(preset, true);
            output.extend(run(&mut engine, &sine(100.0, 0.25, block * 480, 480)));
        }
        let roughness = output
            .windows(3)
            .skip(200)
            .map(|w| (w[0] - 2.0 * w[1] + w[2]).abs())
            .fold(0.0, f32::max);
        assert!(roughness < 0.002, "{roughness}");
    }

    #[test]
    fn kernels_are_freed_by_the_control_side_once_unused() {
        let (mut controls, mut engine) = create();
        let mut preset = Preset::default();
        preset.effects.convolver.enabled = true;
        let mut previous = Vec::new();
        for step in 1..8 {
            let kernel = Arc::new(Kernel::new(&impulse(f64::from(step), 2000), 48_000));
            previous.push(Arc::downgrade(&kernel));
            controls.set_kernel(Some(kernel));
            for _ in 0..4 {
                preset.preamp_db -= 0.1;
                controls.set(&preset, true);
                run(&mut engine, &[0.1; 4800]);
            }
        }
        let alive = previous.iter().filter(|k| k.strong_count() > 0).count();
        assert_eq!(alive, 1, "only the one in use");
        assert_eq!(controls.kept.len(), 1);
    }

    #[test]
    fn a_kernel_for_another_rate_is_not_used() {
        let (mut controls, mut engine) = create();
        let mut preset = Preset::default();
        preset.effects.convolver.enabled = true;
        let half = Impulse::new(48_000, vec![vec![0.5]]).unwrap();
        controls.set_kernel(Some(Arc::new(Kernel::new(&half, 48_000))));
        controls.set(&preset, true);
        let mut level = |rate| {
            let mut last = 0.0;
            engine.process(rate, 9600, |_| [0.5; 2], |_, [l, _]| last = l);
            last
        };
        assert_eq!(level(48_000.0), 0.25);
        assert_eq!(level(96_000.0), 0.5);
        controls.set_kernel(Some(Arc::new(Kernel::new(&half, 96_000))));
        controls.set(&preset, true);
        assert!((level(96_000.0) - 0.25).abs() < 1e-4);
    }

    #[test]
    fn invalid_presets_are_bypassed() {
        let mut preset = all_effects();
        preset.effects.crossfeed.freq = f64::NAN;
        assert_eq!(Parameters::new(&preset, None, true), Parameters::BYPASS);
    }
}
