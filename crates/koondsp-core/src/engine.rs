// SPDX-License-Identifier: GPL-3.0-or-later
//! The real-time signal chain: preamp, filters and limiter for one stereo stream.
//!
//! [`create`] returns two halves. [`Controls`] stays with the control threads, [`Engine`] moves to
//! the audio thread. They share a triple buffer for parameters and a few atomics for the meters:
//! neither side ever waits for the other, and [`Engine::process`] never allocates, frees or makes
//! a system call.
//!
//! New parameters take effect by crossfading from the old filter chain to the new one. That is
//! free of clicks for every kind of change, including another filter type or number of filters.

use std::{
    f64::consts::PI,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering::Relaxed},
    },
};

use crate::{
    biquad::{Biquad, Coefficients, Filter, FilterKind},
    limiter::{Limiter, db_to_gain},
    preset::Preset,
};

/// Highest number of filters the engine runs. Further filters of a preset are ignored.
pub const MAX_FILTERS: usize = 32;

const CROSSFADE_SECONDS: f64 = 0.02;

/// Everything the audio thread needs to know, in one fixed-size value.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Parameters {
    enabled: bool,
    preamp_db: f64,
    filters: [Filter; MAX_FILTERS],
    count: usize,
}

impl Parameters {
    const BYPASS: Self = Self {
        enabled: false,
        preamp_db: 0.0,
        filters: [Filter::new(FilterKind::Peaking, 1000.0, 0.0, 1.0); MAX_FILTERS],
        count: 0,
    };

    fn new(preset: &Preset, enabled: bool) -> Self {
        if !enabled {
            return Self::BYPASS;
        }
        let count = preset.filters.len().min(MAX_FILTERS);
        let mut filters = Self::BYPASS.filters;
        filters[..count].copy_from_slice(&preset.filters[..count]);
        Self {
            enabled: true,
            preamp_db: if preset.preamp_db.is_finite() {
                preset.preamp_db
            } else {
                0.0
            },
            filters,
            count,
        }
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
    };
    (controls, Engine::new(output, peaks))
}

/// Control side of the engine.
#[derive(Debug)]
pub struct Controls {
    parameters: triple_buffer::Input<Parameters>,
    peaks: Arc<PeakTracker>,
}

impl Controls {
    /// Replaces preset and bypass state together. If the audio thread has not picked up an earlier
    /// change yet, that one is skipped.
    pub fn set(&mut self, preset: &Preset, enabled: bool) {
        self.parameters.write(Parameters::new(preset, enabled));
    }

    /// Returns the peaks since the last call and starts over.
    #[must_use]
    pub fn take_peaks(&self) -> Peaks {
        self.peaks.take()
    }
}

/// Preamp and filters for both channels.
#[derive(Debug, Clone)]
struct Chain {
    parameters: Parameters,
    gain: f64,
    sections: [[Biquad; 2]; MAX_FILTERS],
}

impl Chain {
    fn new(parameters: Parameters, sample_rate: f64) -> Self {
        let mut sections = [[Biquad::new(Coefficients::IDENTITY); 2]; MAX_FILTERS];
        for (section, filter) in sections.iter_mut().zip(parameters.filters()) {
            *section = [Biquad::new(filter.coefficients(sample_rate)); 2];
        }
        Self {
            parameters,
            gain: db_to_gain(parameters.preamp_db),
            sections,
        }
    }

    /// Continues from the filter memory of `previous` where a filter corresponds to the one
    /// before. Its output then starts close to where it would be had it always been running.
    fn following(previous: &Self, parameters: Parameters, sample_rate: f64) -> Self {
        let mut chain = Self::new(parameters, sample_rate);
        let both = parameters.count.min(previous.parameters.count);
        for i in 0..both {
            let (new, old) = (parameters.filters[i], previous.parameters.filters[i]);
            if new.kind == old.kind && new.enabled == old.enabled {
                for channel in 0..2 {
                    let coefficients = new.coefficients(sample_rate);
                    chain.sections[i][channel] = previous.sections[i][channel];
                    chain.sections[i][channel].set_coefficients(coefficients);
                }
            }
        }
        chain
    }

    #[inline]
    fn process(&mut self, frame: [f64; 2]) -> [f64; 2] {
        let [mut left, mut right] = frame.map(|x| x * self.gain);
        for [l, r] in &mut self.sections[..self.parameters.count] {
            left = l.process(left);
            right = r.process(right);
        }
        [left, right]
    }

    fn flush_denormals(&mut self) {
        for section in self.sections[..self.parameters.count].as_flattened_mut() {
            section.flush_denormals();
        }
    }
}

impl Parameters {
    fn filters(&self) -> &[Filter] {
        &self.filters[..self.count]
    }
}

/// Audio side of the engine.
#[derive(Debug)]
pub struct Engine {
    parameters: triple_buffer::Output<Parameters>,
    peaks: Arc<PeakTracker>,
    sample_rate: f64,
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
        self.current = Chain::new(*self.parameters.read(), sample_rate);
        self.fade_length = ((sample_rate * CROSSFADE_SECONDS) as usize).max(1);
        self.fade_position = self.fade_length;
        self.limiter = Limiter::new(sample_rate);
    }

    /// Changes that arrive during a fade wait for its end; only the latest one is kept.
    fn start_fade_if_changed(&mut self) {
        if self.is_fading() || !self.parameters.updated() {
            return;
        }
        let parameters = *self.parameters.read();
        if parameters != self.current.parameters {
            self.next = Chain::following(&self.current, parameters, self.sample_rate);
            self.fade_position = 0;
        }
    }

    const fn is_fading(&self) -> bool {
        self.fade_position < self.fade_length
    }

    #[inline]
    fn process_frame(&mut self, frame: [f64; 2]) -> [f32; 2] {
        let mut output = self.current.process(frame);
        let mut limit = self.current.parameters.enabled;
        if self.is_fading() {
            let next = self.next.process(frame);
            limit |= self.next.parameters.enabled;
            self.fade_position += 1;
            let progress = self.fade_position as f64 / self.fade_length as f64;
            let weight = 0.5 - 0.5 * (PI * progress).cos();
            for (out, next) in output.iter_mut().zip(next) {
                *out += (next - *out) * weight;
            }
            if !self.is_fading() {
                std::mem::swap(&mut self.current, &mut self.next);
            }
        }
        self.limiter.process(output, limit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{limiter::CEILING_DB, response::chain_response_db};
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
            },
            Preset {
                preamp_db: -3.0,
                filters: vec![Filter::new(FilterKind::HighPass, 400.0, 0.0, 0.7)],
            },
            Preset {
                preamp_db: 0.0,
                filters: vec![Filter::new(FilterKind::LowPass, 80.0, 0.0, 0.7); MAX_FILTERS],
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
                    let gain = p.filters[0].gain_db;
                    assert_eq!(p.count, 16);
                    assert!(p.filters().iter().all(|f| f.gain_db == gain));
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
        assert_eq!(engine.current.parameters, Parameters::new(&preset(7), true));
    }
}
