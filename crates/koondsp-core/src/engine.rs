// SPDX-License-Identifier: GPL-3.0-or-later
//! The real-time signal chain for one stereo stream: convolver, preamp, DDC filters, parametric and
//! graphic equalizer, bass boost, tube, stereo width, crossfeed, reverb, script, compressor, sound
//! mode, calibration of the speakers and limiter.
//!
//! [`create`] returns two halves. [`Controls`] stays with the control threads, [`Engine`] moves to
//! the audio thread. They share a triple buffer for parameters and a few atomics for the meters:
//! neither side ever waits for the other, and [`Engine::process`] never allocates, frees or makes
//! a system call.
//!
//! New parameters take effect by crossfading from the old filter chain to the new one. That is
//! free of clicks for every kind of change, including another filter type or number of filters.
//! The convolver comes first because it needs to hear the same input before and after a change.
//! The calibration is a convolver as well, and hears the faded sound of everything before it.
//! Reverb and script have too much memory to exist twice. They run once, between the two faded
//! parts of the chain, and change over by themselves in the same time.
//!
//! For comparisons, the original can be played instead at the loudness of the processed sound.
//! The chain goes on running meanwhile, so that switching is instant and the loudness follows
//! every change.
//!
//! Impulse responses and scripts are too large to be copied. The audio thread receives a reference,
//! and [`Controls`] keeps another one for as long as the audio thread might use it, so that the
//! memory is always freed on the control side.

use std::{
    f64::consts::PI,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
    },
};

use koondsp_liveprog::Values;

use crate::{
    bass::{self, BassBoost},
    biquad::{Biquad, Coefficients, Filter, FilterKind},
    compressor::{self, Compressor},
    convolver::{Convolver, Kernel},
    crossfeed::{self, Crossfeed},
    ddc, graphic,
    limiter::{Limiter, db_to_gain},
    loudness::Matcher,
    preset::Preset,
    reverb::{self, Reverb},
    script::{Instance, Stage},
    stereo,
    studio::{OutputKind, Sound, Studio},
    tube::{self, Tube},
};

/// Highest number of parametric filters the engine runs. Further filters of a preset are ignored.
pub const MAX_FILTERS: usize = 32;

const CROSSFADE_SECONDS: f64 = 0.02;

/// Reference to something large. Two are equal if they refer to the same thing.
#[derive(Debug)]
struct Shared<T>(Arc<T>);

impl<T> Clone for Shared<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T> PartialEq for Shared<T> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// Keeps everything alive that the audio thread may still refer to.
#[derive(Debug)]
struct Kept<T> {
    current: Option<Arc<T>>,
    all: Vec<Arc<T>>,
}

impl<T> Kept<T> {
    const fn new() -> Self {
        Self {
            current: None,
            all: Vec::new(),
        }
    }

    fn set(&mut self, current: Option<Arc<T>>) {
        if let Some(new) = &current
            && !self.all.iter().any(|old| Arc::ptr_eq(old, new))
        {
            self.all.push(Arc::clone(new));
        }
        self.current = current;
    }

    /// Frees what nobody else refers to any more.
    fn clean_up(&mut self) {
        // A count of one means that only this list has a reference.
        self.all.retain(|item| Arc::strong_count(item) > 1);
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
    ddc: ddc::Sections,
    bass: Option<bass::Settings>,
    tube: Option<tube::Settings>,
    convolver: Option<(Shared<Kernel>, f64)>,
    width: Option<f64>,
    crossfeed: Option<crossfeed::Settings>,
    reverb: Option<reverb::Settings>,
    script: Option<(Shared<Instance>, Values)>,
    compressor: Option<compressor::Settings>,
    studio: Option<Sound>,
    calibration: Option<Shared<Kernel>>,
}

impl Parameters {
    const BYPASS: Self = Self {
        enabled: false,
        preamp_db: 0.0,
        equalizer: Filters::EMPTY,
        graphic: Filters::EMPTY,
        ddc: ddc::Sections::EMPTY,
        bass: None,
        tube: None,
        convolver: None,
        width: None,
        crossfeed: None,
        reverb: None,
        script: None,
        compressor: None,
        studio: None,
        calibration: None,
    };

    fn new(
        preset: &Preset,
        kernel: Option<&Arc<Kernel>>,
        script: Option<(&Arc<Instance>, Values)>,
        output: (OutputKind, Option<&Arc<Kernel>>),
        enabled: bool,
    ) -> Self {
        // Nobody should pass on such a preset, but noise at full volume would be a bad answer.
        if !enabled || !preset.is_valid() {
            return Self::BYPASS;
        }
        let effects = &preset.effects;
        let graphic = Some(&effects.graphic).filter(|g| g.enabled);
        let (low, high) = stereo::WIDTH_RANGE;
        let (output, calibration) = output;
        Self {
            enabled: true,
            preamp_db: preset.preamp_db,
            equalizer: Filters::new(preset.filters.iter().copied()),
            graphic: Filters::new(graphic.into_iter().flat_map(|g| g.filters())),
            ddc: Some(&effects.ddc)
                .filter(|d| d.enabled)
                .map_or(ddc::Sections::EMPTY, ddc::Sections::new),
            bass: Some(effects.bass).filter(|b| b.enabled),
            tube: Some(effects.tube).filter(|t| t.enabled),
            convolver: kernel
                .filter(|_| effects.convolver.enabled)
                .map(|k| (Shared(Arc::clone(k)), effects.convolver.gain_db)),
            width: Some(effects.stereo)
                .filter(|s| s.enabled)
                .map(|s| s.width.clamp(low, high)),
            crossfeed: Some(effects.crossfeed).filter(|c| c.enabled),
            reverb: Some(effects.reverb).filter(|r| r.enabled),
            script: script
                .filter(|_| effects.liveprog.enabled)
                .map(|(instance, values)| (Shared(Arc::clone(instance)), values)),
            compressor: Some(effects.compressor).filter(|c| c.enabled),
            studio: effects.studio.resolve(output),
            calibration: calibration.map(|k| Shared(Arc::clone(k))),
        }
    }

    /// The kernel, unless it was made for another sample rate. After a change of the rate, a
    /// suitable one arrives a moment later.
    fn kernel(&self, sample_rate: f64) -> Option<&Arc<Kernel>> {
        let (Shared(kernel), _) = self.convolver.as_ref()?;
        (f64::from(kernel.sample_rate()) == sample_rate).then_some(kernel)
    }

    /// The calibration, with the same restriction.
    fn calibration(&self, sample_rate: f64) -> Option<&Arc<Kernel>> {
        let Shared(kernel) = self.calibration.as_ref()?;
        (f64::from(kernel.sample_rate()) == sample_rate).then_some(kernel)
    }

    /// The script, with the same restriction.
    fn script(&self, sample_rate: f64) -> Option<(&Arc<Instance>, &Values)> {
        let (Shared(instance), values) = self.script.as_ref()?;
        (instance.sample_rate() == sample_rate).then_some((instance, values))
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

/// Switches the level-matched original, and reports its level.
#[derive(Debug, Default)]
struct Comparison {
    is_on: AtomicBool,
    /// Bits of an `f32`.
    gain_db: AtomicU32,
}

/// Creates a connected pair. The engine passes audio through until it receives a preset.
#[must_use]
pub fn create() -> (Controls, Engine) {
    let (input, output) = triple_buffer::triple_buffer(&Parameters::BYPASS);
    let peaks = Arc::new(PeakTracker::default());
    let comparison = Arc::new(Comparison::default());
    let controls = Controls {
        parameters: input,
        peaks: Arc::clone(&peaks),
        comparison: Arc::clone(&comparison),
        kernels: Kept::new(),
        scripts: Kept::new(),
        values: None,
        output: OutputKind::default(),
        calibrations: Kept::new(),
    };
    (controls, Engine::new(output, peaks, comparison))
}

/// Control side of the engine.
#[derive(Debug)]
pub struct Controls {
    parameters: triple_buffer::Input<Parameters>,
    peaks: Arc<PeakTracker>,
    comparison: Arc<Comparison>,
    kernels: Kept<Kernel>,
    scripts: Kept<Instance>,
    /// Parameters of the script.
    values: Option<Values>,
    output: OutputKind,
    calibrations: Kept<Kernel>,
}

impl Controls {
    /// Replaces preset and bypass state together. If the audio thread has not picked up an earlier
    /// change yet, that one is skipped.
    pub fn set(&mut self, preset: &Preset, enabled: bool) {
        let script = self.scripts.current.as_ref().zip(self.values);
        let kernel = self.kernels.current.as_ref();
        let output = (self.output, self.calibrations.current.as_ref());
        let parameters = Parameters::new(preset, kernel, script, output, enabled);
        self.parameters.write(parameters);
        self.kernels.clean_up();
        self.calibrations.clean_up();
        self.scripts.clean_up();
    }

    /// Chooses the impulse response that the next call of [`Self::set`] makes available to the
    /// convolver. It must have been made for the sample rate the engine runs at.
    pub fn set_kernel(&mut self, kernel: Option<Arc<Kernel>>) {
        self.kernels.set(kernel);
    }

    /// Chooses the script and its parameters that the next call of [`Self::set`] makes available.
    /// It must have been prepared for the sample rate the engine runs at.
    pub fn set_script(&mut self, script: Option<(Arc<Instance>, Values)>) {
        let (instance, values) = script.unzip();
        self.scripts.set(instance);
        self.values = values;
    }

    /// Describes the output that the next call of [`Self::set`] takes into account: what the sound
    /// is heard through, and the correction that this very output needs. The latter must have been
    /// made for the sample rate the engine runs at.
    pub fn set_output(&mut self, kind: OutputKind, calibration: Option<Arc<Kernel>>) {
        self.output = kind;
        self.calibrations.set(calibration);
    }

    /// Plays the original at the loudness of the processed sound, to compare the two. Has no
    /// effect while processing is off.
    pub fn set_compare(&mut self, is_on: bool) {
        self.comparison.is_on.store(is_on, Relaxed);
    }

    /// Gain in dB that the original needs to be as loud as the processed sound.
    #[must_use]
    pub fn match_gain_db(&self) -> f32 {
        f32::from_bits(self.comparison.gain_db.load(Relaxed))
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

fn ddc_sections(parameters: &Parameters, sample_rate: f64) -> Sections<{ ddc::MAX_SECTIONS }> {
    let mut sections = [[Biquad::new(Coefficients::IDENTITY); 2]; ddc::MAX_SECTIONS];
    let coefficients = parameters.ddc.coefficients(sample_rate);
    for (section, coefficients) in sections.iter_mut().zip(coefficients) {
        *section = [Biquad::new(coefficients); 2];
    }
    sections
}

/// Everything between convolver and limiter, apart from reverb and script.
#[derive(Debug, Clone)]
struct Chain {
    parameters: Parameters,
    gain: f64,
    ddc: Sections<{ ddc::MAX_SECTIONS }>,
    ddc_count: usize,
    equalizer: Sections<MAX_FILTERS>,
    graphic: Sections<{ graphic::MAX_BANDS }>,
    bass: Option<BassBoost>,
    tube: Option<Tube>,
    crossfeed: Option<Crossfeed>,
    compressor: Option<Compressor>,
    studio: Option<Studio>,
}

impl Chain {
    fn new(parameters: Parameters, sample_rate: f64) -> Self {
        let convolver_db = match parameters.convolver {
            Some((_, gain_db)) if parameters.kernel(sample_rate).is_some() => gain_db,
            _ => 0.0,
        };
        Self {
            gain: db_to_gain(parameters.preamp_db + convolver_db),
            ddc: ddc_sections(&parameters, sample_rate),
            ddc_count: parameters.ddc.coefficients(sample_rate).count(),
            equalizer: sections(&parameters.equalizer, sample_rate),
            graphic: sections(&parameters.graphic, sample_rate),
            bass: parameters.bass.map(|b| BassBoost::new(&b, sample_rate)),
            tube: parameters.tube.map(|t| Tube::new(&t, sample_rate)),
            crossfeed: parameters
                .crossfeed
                .map(|c| Crossfeed::new(&c, sample_rate)),
            compressor: parameters
                .compressor
                .map(|c| Compressor::new(&c, sample_rate)),
            studio: parameters.studio.map(|s| Studio::new(&s, sample_rate)),
            parameters,
        }
    }

    /// Like [`Self::new`], but goes on where `previous` is now.
    fn following(previous: &Self, parameters: Parameters, sample_rate: f64) -> Self {
        let mut chain = Self::new(parameters, sample_rate);
        if chain.parameters.ddc == previous.parameters.ddc {
            chain.ddc = previous.ddc;
        }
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
        if let (Some(new), Some(old)) = (&mut chain.tube, &previous.tube) {
            new.continue_from(old);
        }
        if let (Some(new), Some(old)) = (&mut chain.compressor, &previous.compressor) {
            new.continue_from(old);
        }
        if let (Some(new), Some(old)) = (&mut chain.studio, &previous.studio) {
            new.continue_from(old, sample_rate);
        }
        chain
    }

    /// Everything before the reverb.
    #[inline]
    fn process(&mut self, frame: [f64; 2]) -> [f64; 2] {
        let [mut left, mut right] = frame.map(|x| x * self.gain);
        let ddc = &mut self.ddc[..self.ddc_count];
        let equalizer = &mut self.equalizer[..self.parameters.equalizer.count];
        let graphic = &mut self.graphic[..self.parameters.graphic.count];
        for [l, r] in ddc.iter_mut().chain(equalizer).chain(graphic) {
            left = l.process(left);
            right = r.process(right);
        }
        let mut frame = [left, right];
        if let Some(bass) = &mut self.bass {
            frame = bass.process(frame);
        }
        if let Some(tube) = &mut self.tube {
            frame = tube.process(frame);
        }
        if let Some(width) = self.parameters.width {
            frame = stereo::widen(frame, width);
        }
        if let Some(crossfeed) = &mut self.crossfeed {
            frame = crossfeed.process(frame);
        }
        frame
    }

    /// Everything between the script and the calibration.
    #[inline]
    fn finish(&mut self, mut frame: [f64; 2]) -> [f64; 2] {
        if let Some(compressor) = &mut self.compressor {
            frame = compressor.process(frame);
        }
        if let Some(studio) = &mut self.studio {
            frame = studio.process(frame);
        }
        frame
    }

    fn flush_denormals(&mut self) {
        let ddc = &mut self.ddc[..self.ddc_count];
        let equalizer = &mut self.equalizer[..self.parameters.equalizer.count];
        let graphic = &mut self.graphic[..self.parameters.graphic.count];
        for section in ddc.iter_mut().chain(equalizer).chain(graphic).flatten() {
            section.flush_denormals();
        }
        if let Some(bass) = &mut self.bass {
            bass.flush_denormals();
        }
        if let Some(tube) = &mut self.tube {
            tube.flush_denormals();
        }
        if let Some(compressor) = &mut self.compressor {
            compressor.flush_denormals();
        }
        if let Some(studio) = &mut self.studio {
            studio.flush_denormals();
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
    /// Parameters that wait until both convolvers are ready for them.
    pending: Option<Parameters>,
    current: Chain,
    /// Chain being faded in, while `fade_position` is below `fade_length`.
    next: Chain,
    fade_position: usize,
    fade_length: usize,
    reverb: Reverb,
    script: Stage,
    calibrator: Convolver,
    limiter: Limiter,

    comparison: Arc<Comparison>,
    matcher: Matcher,
    /// Delays the original like the processed sound, and keeps it below the ceiling.
    original: Limiter,
    /// Share of the original in the output, between 0 and 1.
    original_share: f64,
}

impl Engine {
    fn new(
        parameters: triple_buffer::Output<Parameters>,
        peaks: Arc<PeakTracker>,
        comparison: Arc<Comparison>,
    ) -> Self {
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
            reverb: Reverb::new(sample_rate),
            script: Stage::default(),
            calibrator: Convolver::new(),
            limiter: Limiter::new(sample_rate),
            comparison,
            matcher: Matcher::new(sample_rate),
            original: Limiter::new(sample_rate),
            original_share: 0.0,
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
        let is_comparing = self.comparison.is_on.load(Relaxed);

        let mut peaks = [0f32; 4];
        for i in 0..frames {
            // A single NaN or infinity would otherwise stay in the filter memory for good.
            let input = read(i).map(|x| if x.is_finite() { x } else { 0.0 });
            let output = self.process_frame(input.map(f64::from), is_comparing);
            write(i, output);
            for (peak, x) in peaks
                .iter_mut()
                .zip([input[0], input[1], output[0], output[1]])
            {
                *peak = peak.max(x.abs());
            }
        }
        self.peaks.record(peaks);
        self.matcher.finish_block();
        let gain_db = self.matcher.gain_db() as f32;
        self.comparison.gain_db.store(gain_db.to_bits(), Relaxed);
        self.current.flush_denormals();
        self.reverb.flush_denormals();
        self.script.finish_block();
    }

    fn restart(&mut self, sample_rate: f64) {
        self.sample_rate = sample_rate;
        let parameters = self.parameters.read().clone();
        self.convolver
            .restart(parameters.kernel(sample_rate).map(Arc::clone));
        self.reverb.restart(parameters.reverb.as_ref(), sample_rate);
        self.script.restart(parameters.script(sample_rate));
        self.calibrator
            .restart(parameters.calibration(sample_rate).map(Arc::clone));
        self.pending = None;
        // It may refer to a script that is no longer in use.
        self.next.parameters.convolver = None;
        self.next.parameters.script = None;
        self.next.parameters.calibration = None;
        self.current = Chain::new(parameters, sample_rate);
        self.fade_length = ((sample_rate * CROSSFADE_SECONDS) as usize).max(1);
        self.fade_position = self.fade_length;
        self.limiter = Limiter::new(sample_rate);
        self.original = Limiter::new(sample_rate);
        self.matcher.restart(sample_rate);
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
                let calibration = parameters.calibration(self.sample_rate);
                if !self.calibrator.uses(calibration) {
                    self.calibrator.prepare(calibration.map(Arc::clone));
                }
                self.pending = Some(parameters);
            }
        }
        if self.convolver.is_ready()
            && self.calibrator.is_ready()
            && let Some(parameters) = self.pending.take()
        {
            self.reverb.change(parameters.reverb.as_ref());
            self.script.change(parameters.script(self.sample_rate));
            self.next = Chain::following(&self.current, parameters, self.sample_rate);
            self.fade_position = 0;
        }
    }

    const fn is_fading(&self) -> bool {
        self.fade_position < self.fade_length
    }

    #[inline]
    fn process_frame(&mut self, input: [f64; 2], is_comparing: bool) -> [f32; 2] {
        let (frame, next_frame) = self.convolver.process(input);
        let mut output = self.current.process(frame);
        let mut limit = self.current.parameters.enabled;
        let is_fading = self.is_fading();
        let mut weight = 1.0;
        if is_fading {
            self.fade_position += 1;
            let progress = self.fade_position as f64 / self.fade_length as f64;
            weight = 0.5 - 0.5 * (PI * progress).cos();
            fade(&mut output, self.next.process(next_frame), weight);
            limit |= self.next.parameters.enabled;
        }

        let frame = self
            .script
            .process(self.reverb.process(output, weight), weight);

        let mut output = self.current.finish(frame);
        if is_fading {
            fade(&mut output, self.next.finish(frame), weight);
        }
        let (mut output, next_output) = self.calibrator.process(output);
        if is_fading {
            fade(&mut output, next_output, weight);
            if !self.is_fading() {
                std::mem::swap(&mut self.current, &mut self.next);
                self.convolver.finish_switch();
                self.calibrator.finish_switch();
                self.reverb.finish_change();
                self.script.finish_change();
                // Lets the control side free the old kernels and the old script.
                self.next.parameters.convolver = None;
                self.next.parameters.script = None;
                self.next.parameters.calibration = None;
            }
        }
        let processed = self.limiter.process(output, limit);
        let is_processing = self.current.parameters.enabled;
        if is_processing && !is_fading {
            self.matcher.measure(input, processed.map(f64::from));
        }
        self.compare(input, processed, is_comparing && is_processing)
    }

    /// Fades between the processed sound and the original at the same loudness.
    #[inline]
    fn compare(&mut self, input: [f64; 2], processed: [f32; 2], is_comparing: bool) -> [f32; 2] {
        let gain = self.matcher.next_gain();
        // Runs all the time, so that its delay line is filled when it is needed.
        let original = self.original.process(input.map(|x| x * gain), true);

        // As long as the crossfade between two presets.
        let step = 1.0 / self.fade_length as f64;
        let share = if is_comparing {
            (self.original_share + step).min(1.0)
        } else {
            (self.original_share - step).max(0.0)
        };
        self.original_share = share;
        if share == 0.0 {
            return processed;
        }
        let mut output = processed;
        for (x, original) in output.iter_mut().zip(original) {
            *x += (original - *x) * share as f32;
        }
        output
    }
}

/// Replaces a share of `frame` with `next`.
#[inline]
fn fade(frame: &mut [f64; 2], next: [f64; 2], weight: f64) {
    for (x, next) in frame.iter_mut().zip(next) {
        *x += (next - *x) * weight;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        calibration,
        graphic::{GraphicEq, Layout},
        impulse::Impulse,
        limiter::CEILING_DB,
        response::chain_response_db,
        studio,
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

    /// A preset that is audibly louder or quieter than the original.
    fn comparable(preamp_db: f64, gain_db: f64) -> Preset {
        Preset {
            preamp_db,
            filters: vec![peaking(1000.0, gain_db)],
            ..Preset::default()
        }
    }

    #[test]
    fn the_original_is_compared_at_the_loudness_of_the_processed_sound() {
        for preset in [comparable(-12.0, 0.0), comparable(-6.0, 9.0)] {
            let (mut controls, mut engine) = create();
            controls.set(&preset, true);
            let tone = sine(1000.0, 0.2, 0, 96_000);
            let processed = peak(&run(&mut engine, &tone)[48_000..]);
            controls.set_compare(true);
            let output = run(&mut engine, &tone);
            let original = peak(&output[48_000..]);
            let difference = 20.0 * (original / processed).log10();
            assert!(difference.abs() < 0.1, "{difference}");
            let expected = 20.0 * (processed / 0.2).log10();
            assert!((f64::from(controls.match_gain_db()) - expected).abs() < 0.1);
            // Only the level differs from the input, delayed like the processed sound.
            let delay = engine.limiter.latency();
            let gain = original / 0.2;
            for (out, sample) in output[48_000..].iter().zip(&tone[48_000 - delay..]) {
                assert!((f64::from(*out) - f64::from(*sample) * gain).abs() < 1e-3);
            }
        }
    }

    #[test]
    fn a_comparison_follows_changes_and_ignores_silence() {
        let (mut controls, mut engine) = create();
        controls.set(&comparable(-6.0, 0.0), true);
        controls.set_compare(true);
        let tone = sine(1000.0, 0.2, 0, 144_000);
        run(&mut engine, &tone);
        assert!((controls.match_gain_db() + 6.0).abs() < 0.1);
        run(&mut engine, &vec![0.0; 144_000]);
        assert!((controls.match_gain_db() + 6.0).abs() < 0.1);
        // Changed while listening to the original.
        controls.set(&comparable(-10.0, 0.0), true);
        run(&mut engine, &tone);
        run(&mut engine, &tone);
        assert!((controls.match_gain_db() + 10.0).abs() < 0.2);
    }

    #[test]
    fn a_comparison_neither_clicks_nor_exceeds_the_ceiling() {
        let (mut controls, mut engine) = create();
        controls.set(&comparable(0.0, 12.0), true);
        let mut output = Vec::new();
        for block in 0..400 {
            controls.set_compare(block % 3 == 0);
            output.extend(run(&mut engine, &sine(100.0, 0.25, block * 480, 480)));
        }
        let roughness = output
            .windows(3)
            .skip(200)
            .map(|w| (w[0] - 2.0 * w[1] + w[2]).abs())
            .fold(0.0, f32::max);
        assert!(roughness < 0.002, "{roughness}");

        // A boost that asks for a much louder original.
        controls.set(&comparable(0.0, 20.0), true);
        run(&mut engine, &sine(1000.0, 0.09, 0, 96_000));
        controls.set_compare(true);
        let loud = run(&mut engine, &sine(1000.0, 0.99, 0, 9600));
        assert!(peak(&loud) <= db_to_gain(CEILING_DB));
    }

    #[test]
    fn there_is_nothing_to_compare_while_processing_is_off() {
        let (mut controls, mut engine) = create();
        controls.set(&comparable(-12.0, 0.0), false);
        controls.set_compare(true);
        let delay = engine.limiter.latency();
        let input = sine(997.0, 0.5, 0, 9600);
        assert_eq!(run(&mut engine, &input)[delay..], input[..9600 - delay]);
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
            Parameters::new(&preset(7), None, None, (OutputKind::Speaker, None), true)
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
        assert_eq!(controls.kernels.all.len(), 1);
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
            for _ in 0..4 {
                engine.process(rate, 2400, |_| [0.5; 2], |_, [l, _]| last = l);
            }
            last
        };
        assert_eq!(level(48_000.0), 0.25);
        assert_eq!(level(96_000.0), 0.5);
        controls.set_kernel(Some(Arc::new(Kernel::new(&half, 96_000))));
        controls.set(&preset, true);
        assert!((level(96_000.0) - 0.25).abs() < 1e-4);
    }

    fn script(source: &str) -> (Arc<Instance>, Values) {
        let program = koondsp_liveprog::Program::compile(source).unwrap();
        let values = program.defaults();
        let instance = Instance::new(Arc::new(program), FS, &values).unwrap();
        (Arc::new(instance), values)
    }

    fn values(source: &str, name: &str, value: f64) -> Values {
        let program = koondsp_liveprog::Program::compile(source).unwrap();
        program.values(&[(name.to_owned(), value)].into())
    }

    const GAIN: &str = "gain:0.5<0,4>Gain\n@slider\ng = gain;\n@sample\nspl0 *= g; spl1 *= g;";

    /// All effects except the convolver, with everything that bends the curve of the sound.
    fn new_effects() -> Preset {
        let mut preset = all_effects();
        let effects = &mut preset.effects;
        effects.convolver.enabled = false;
        effects.ddc = ddc::parse("SR_48000:1.01,-1.9,0.9,1.9,-0.91").unwrap().0;
        effects.tube.enabled = true;
        effects.reverb = reverb::Settings {
            enabled: true,
            ..reverb::Settings::PRESETS[3]
        };
        effects.liveprog.enabled = true;
        effects.compressor.enabled = true;
        preset
    }

    #[test]
    fn large_effects_can_be_switched_without_clicks() {
        let verb = koondsp_liveprog::builtin::find("builtin/hadamVerb").unwrap();
        let scripts = [script(verb.source), script(GAIN)];
        let off = Preset {
            preamp_db: -14.0,
            ..Preset::default()
        };
        let mut other = new_effects();
        other.effects.reverb = reverb::Settings {
            enabled: true,
            ..reverb::Settings::PRESETS[1]
        };
        other.effects.tube.drive = 1.0;
        other.effects.compressor.threshold_db = -50.0;
        let steps = [
            (new_effects(), Some(0)),
            (off, None),
            (other.clone(), Some(1)),
            (new_effects(), Some(1)),
            (other, Some(0)),
        ];
        let (mut controls, mut engine) = create();
        let mut output = Vec::new();
        for block in 0..400 {
            let (preset, script) = &steps[(block / 7) % steps.len()];
            controls.set_script(script.map(|i: usize| scripts[i].clone()));
            controls.set(preset, block % 50 != 0);
            output.extend(run(&mut engine, &sine(100.0, 0.25, block * 480, 480)));
        }
        let roughness = output
            .windows(3)
            .skip(200)
            .map(|w| (w[0] - 2.0 * w[1] + w[2]).abs())
            .fold(0.0, f32::max);
        assert!(roughness < 0.003, "{roughness}");
        assert!(scripts.iter().all(|(script, _)| script.failure().is_none()));
    }

    #[test]
    fn scripts_take_new_values_while_they_play() {
        let (mut controls, mut engine) = create();
        let mut preset = Preset::default();
        preset.effects.liveprog.enabled = true;
        let (instance, defaults) = script(GAIN);
        let mut level = |values: Option<Values>, rate: f64| {
            controls.set_script(values.map(|v| (Arc::clone(&instance), v)));
            controls.set(&preset, true);
            let mut last = 0.0;
            for _ in 0..4 {
                engine.process(rate, 2400, |_| [0.5; 2], |_, [l, _]| last = l);
            }
            last
        };
        assert_eq!(level(None, FS), 0.5);
        assert_eq!(level(Some(defaults), FS), 0.25);
        assert_eq!(level(Some(values(GAIN, "gain", 1.5)), FS), 0.75);
        // It was made for another rate.
        assert_eq!(level(Some(defaults), 96_000.0), 0.5);
        assert_eq!(level(Some(defaults), FS), 0.25);
    }

    #[test]
    fn a_script_that_takes_too_long_is_skipped_and_reported() {
        let (mut controls, mut engine) = create();
        let mut preset = Preset::default();
        preset.effects.liveprog.enabled = true;
        let (instance, values) = script("@sample\nwhile(1); spl0 = 0;");
        controls.set_script(Some((Arc::clone(&instance), values)));
        controls.set(&preset, true);
        let output = run(&mut engine, &[0.5; 9600]);
        assert_eq!(output[9599], 0.5);
        assert_eq!(
            instance.failure(),
            Some(koondsp_liveprog::ErrorKind::TooSlow)
        );
    }

    #[test]
    fn scripts_are_freed_by_the_control_side_once_unused() {
        let (mut controls, mut engine) = create();
        let mut preset = Preset::default();
        preset.effects.liveprog.enabled = true;
        let mut previous = Vec::new();
        for step in 0..6 {
            let new = script(GAIN);
            previous.push(Arc::downgrade(&new.0));
            controls.set_script(Some(new));
            for _ in 0..4 {
                preset.preamp_db -= 0.1;
                controls.set(&preset, true);
                let rate = if step == 3 { 96_000.0 } else { FS };
                engine.process(rate, 4800, |_| [0.1; 2], |_, _| {});
            }
        }
        let alive = previous.iter().filter(|s| s.strong_count() > 0).count();
        assert_eq!(alive, 1, "only the one in use");
    }

    #[test]
    fn the_compressor_works_in_front_of_the_limiter() {
        let (mut controls, mut engine) = create();
        let mut preset = Preset::default();
        preset.effects.compressor = compressor::Settings {
            enabled: true,
            detector: compressor::Detector::Peak,
            threshold_db: -20.0,
            ratio: 4.0,
            knee_db: 0.0,
            makeup_db: 0.0,
            ..compressor::Settings::default()
        };
        controls.set(&preset, true);
        let output = run(&mut engine, &[1.0; 96_000]);
        let level = 20.0 * f64::from(output[95_999]).log10();
        assert!((level + 15.0).abs() < 0.01, "{level}");

        preset.effects.compressor.makeup_db = 24.0;
        controls.set(&preset, true);
        let output = run(&mut engine, &[1.0; 48_000]);
        assert!(peak(&output) <= db_to_gain(CEILING_DB));
        assert!(f64::from(output[47_999]) > 0.99 * db_to_gain(CEILING_DB));
    }

    #[test]
    fn ddc_filters_shape_the_sound_as_calculated() {
        let mut preset = Preset {
            filters: vec![peaking(700.0, 4.0)],
            ..Preset::default()
        };
        let text = "SR_48000:1.02,-1.9,0.9,1.9,-0.92,0.98,-1.5,0.7,1.5,-0.68";
        preset.effects.ddc = ddc::parse(text).unwrap().0;
        preset.preamp_db = preset.auto_preamp_db(FS);
        assert!(preset.preamp_db < -3.0);
        let (mut controls, mut engine) = create();
        controls.set(&preset, true);
        let chain = preset.correction(FS);
        assert_eq!(chain.len(), 3);
        for freq in [100.0, 1500.0, 6000.0] {
            let output = run(&mut engine, &sine(freq, 0.25, 0, 48_000));
            let measured = 20.0 * (peak(&output[24_000..]) / 0.25).log10();
            let response = crate::response::sections_response_db(&chain, &[freq], FS)[0];
            let expected = preset.preamp_db + response;
            assert!((measured - expected).abs() < 0.05, "{measured} {expected}");
        }
        preset.effects.ddc.enabled = false;
        assert_eq!(preset.correction(FS).len(), 1);
    }

    #[test]
    fn invalid_presets_are_bypassed() {
        let change: [fn(&mut Preset); 6] = [
            |p| p.effects.studio.surround = Some(f64::NAN),
            |p| p.effects.crossfeed.freq = f64::NAN,
            |p| p.effects.reverb.mix = f64::INFINITY,
            |p| p.effects.tube.drive = f64::NAN,
            |p| p.effects.compressor.ratio = f64::NAN,
            // Unstable
            |p| p.effects.ddc.sections_48000.push([1.0, 0.0, 0.0, 0.0, 1.5]),
        ];
        for change in change {
            let mut preset = all_effects();
            assert!(preset.is_valid());
            change(&mut preset);
            let output = (OutputKind::Speaker, None);
            let parameters = Parameters::new(&preset, None, None, output, true);
            assert_eq!(parameters, Parameters::BYPASS);
        }
    }

    /// Level in dB of a tone in both channels after the sound has settled.
    fn level_db(engine: &mut Engine, rate: f64, freq: f64) -> [f64; 2] {
        const BLOCK: usize = 441;
        let mut peaks = [0.0f64; 2];
        let tone = |i: usize| 0.1 * (2.0 * PI * freq * i as f64 / rate).sin();
        for start in (0..rate as usize).step_by(BLOCK) {
            let mut block = [[0.0; 2]; BLOCK];
            engine.process(
                rate,
                BLOCK,
                |i| [tone(start + i) as f32; 2],
                |i, frame| block[i] = frame,
            );
            if start > rate as usize / 2 {
                for (peak, x) in peaks.iter_mut().zip([0, 1].map(|c| block.map(|f| f[c]))) {
                    *peak = x.iter().fold(*peak, |p, x| p.max(f64::from(x.abs())));
                }
            }
        }
        peaks.map(|p| 20.0 * (p / 0.1).log10())
    }

    #[test]
    fn the_calibration_comes_and_goes_with_the_output() {
        let (mut controls, mut engine) = create();
        let preset = Preset::default();
        let close = |[l, r]: [f64; 2], left: f64, right: f64| {
            assert!((l - left).abs() < 0.2 && (r - right).abs() < 0.2, "{l} {r}");
        };
        let made_for = |rate| Some(Arc::new(calibration::kernel(rate)));
        controls.set_output(OutputKind::Speaker, made_for(48_000));
        controls.set(&preset, true);
        close(level_db(&mut engine, FS, 2500.0), -6.6, -11.3);
        // Headphones are plugged in: neither filter nor preamp may stay.
        controls.set_output(OutputKind::Headphone, None);
        controls.set(&preset, true);
        close(level_db(&mut engine, FS, 2500.0), 0.0, 0.0);
        controls.set_output(OutputKind::Speaker, made_for(48_000));
        controls.set(&preset, true);
        close(level_db(&mut engine, FS, 2500.0), -6.6, -11.3);
        // After a change of the rate, it waits for one that suits.
        close(level_db(&mut engine, 44_100.0, 2500.0), 0.0, 0.0);
        controls.set_output(OutputKind::Speaker, made_for(44_100));
        controls.set(&preset, true);
        close(level_db(&mut engine, 44_100.0, 2500.0), -6.6, -11.3);
        // Bypassing means bypassing everything.
        controls.set(&preset, false);
        close(level_db(&mut engine, 44_100.0, 2500.0), 0.0, 0.0);
        assert!(controls.calibrations.all.len() <= 2);
    }

    #[test]
    fn a_mode_sounds_different_through_headphones() {
        let (mut controls, mut engine) = create();
        let mut preset = Preset::default();
        // Of PUBG, the speakers only get effects that a tone in the middle does not notice.
        preset.effects.studio = studio::Settings::new("PUBG");
        controls.set_output(OutputKind::Speaker, None);
        controls.set(&preset, true);
        let [speaker, _] = level_db(&mut engine, FS, 200.0);
        controls.set_output(OutputKind::Headphone, None);
        controls.set(&preset, true);
        let [headphone, _] = level_db(&mut engine, FS, 200.0);
        assert!(
            speaker.abs() < 0.1 && headphone < -4.0,
            "{speaker} {headphone}"
        );
    }

    #[test]
    fn modes_and_calibration_change_without_clicks() {
        let kernel = Arc::new(calibration::kernel(48_000));
        let (mut controls, mut engine) = create();
        let mut output = Vec::new();
        for block in 0..600 {
            let mode = &studio::modes()[(block / 7) % studio::modes().len()];
            let mut preset = Preset::default();
            preset.effects.studio = studio::Settings::new(&mode.name);
            // As fast as a wildly dragged slider
            preset.effects.studio.bass = Some((block % 5) as f64 / 4.0);
            let is_speaker = (block / 20) % 2 == 0;
            let (kind, calibration) = if is_speaker {
                (OutputKind::Speaker, Some(Arc::clone(&kernel)))
            } else {
                (OutputKind::Headphone, None)
            };
            controls.set_output(kind, calibration);
            controls.set(&preset, true);
            output.extend(run(&mut engine, &sine(100.0, 0.1, block * 480, 480)));
        }
        let roughness = output
            .windows(3)
            .skip(200)
            .map(|w| (w[0] - 2.0 * w[1] + w[2]).abs())
            .fold(0.0, f32::max);
        assert!(roughness < 0.003, "{roughness}");
    }

    /// Nothing has run through the calibration before, and its peak comes 5 ms late.
    #[test]
    fn the_calibration_sets_in_without_a_click() {
        let kernel = Arc::new(calibration::kernel(48_000));
        let (mut controls, mut engine) = create();
        let mut output = Vec::new();
        for block in 0..200 {
            let calibration = (block / 10 % 2 == 1).then(|| Arc::clone(&kernel));
            controls.set_output(OutputKind::Speaker, calibration);
            controls.set(&Preset::default(), true);
            output.extend(run(&mut engine, &sine(100.0, 0.25, block * 480, 480)));
        }
        let roughness = output
            .windows(3)
            .skip(200)
            .map(|w| (w[0] - 2.0 * w[1] + w[2]).abs())
            .fold(0.0, f32::max);
        assert!(roughness < 0.001, "{roughness}");
    }

    #[test]
    fn every_mode_stays_below_the_ceiling() {
        for mode in studio::modes() {
            for kind in [OutputKind::Speaker, OutputKind::Headphone] {
                let (mut controls, mut engine) = create();
                let mut preset = Preset::default();
                preset.effects.studio = studio::Settings::new(&mode.name);
                controls.set_output(kind, Some(Arc::new(calibration::kernel(48_000))));
                controls.set(&preset, true);
                let mut loud = sine(60.0, 0.6, 0, 48_000);
                for (x, y) in loud.iter_mut().zip(sine(8000.0, 0.4, 0, 48_000)) {
                    *x += y;
                }
                // Until the mode applies, the sound is bypassed.
                for block in loud.chunks(480).take(20) {
                    run(&mut engine, block);
                }
                let level = peak(&run(&mut engine, &loud));
                assert!(level <= db_to_gain(-0.5), "{}: {level}", mode.name);
            }
        }
    }
}
