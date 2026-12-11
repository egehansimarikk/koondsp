// SPDX-License-Identifier: GPL-3.0-or-later
//! The complete AutoEQ procedure, from two curves to a ready-to-use preset.

use koondsp_core::{
    DEFAULT_SAMPLE_RATE, Filter, Preset,
    response::{POINTS_PER_OCTAVE, chain_response_db, standard_grid},
};
use thiserror::Error;

use crate::{
    curve::{Alignment, Curve, smooth},
    optimizer::{Limits, Problem},
};

/// Upper end of the band in which the reported RMSE is computed. Coupler measurements are not
/// reliable above it.
const RMSE_MAX_FREQ: f64 = 10_000.0;

#[derive(Debug, Clone, PartialEq)]
pub struct Options {
    /// Highest number of filters to use. Fewer are returned if more would not help.
    pub bands: usize,
    /// Cap on the boost of each filter and on the correction the solver aims for.
    pub max_gain_db: f64,
    /// Largest cut per filter, as a positive number.
    pub max_cut_db: f64,
    pub min_q: f64,
    pub max_q: f64,
    pub alignment: Alignment,
    /// Smooths the error curve over `1/n` octave. Zero disables smoothing.
    pub smoothing: f64,
    /// Frequency above which the correction fades out, over one octave.
    pub treble_damping_from: f64,
    /// How far it fades: 0 keeps the full correction, 1 removes it entirely.
    pub treble_damping: f64,
    pub sample_rate: f64,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            bands: 10,
            max_gain_db: 6.0,
            max_cut_db: 12.0,
            min_q: 0.5,
            max_q: 10.0,
            alignment: Alignment::default(),
            smoothing: 12.0,
            treble_damping_from: 10_000.0,
            treble_damping: 1.0,
            sample_rate: DEFAULT_SAMPLE_RATE,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("invalid AutoEQ option: {0}")]
pub struct OptionsError(&'static str);

impl Options {
    fn validate(&self) -> Result<(), OptionsError> {
        let check = |ok: bool, what| if ok { Ok(()) } else { Err(OptionsError(what)) };
        check((1..=32).contains(&self.bands), "bands must be 1 to 32")?;
        check(
            (0.0..=30.0).contains(&self.max_gain_db),
            "max gain must be 0 to 30 dB",
        )?;
        check(
            (0.0..=30.0).contains(&self.max_cut_db),
            "max cut must be 0 to 30 dB",
        )?;
        check(
            0.1 <= self.min_q && self.min_q <= self.max_q && self.max_q <= 50.0,
            "Q range must lie within 0.1 to 50",
        )?;
        check(
            self.smoothing.is_finite() && self.smoothing >= 0.0,
            "smoothing must not be negative",
        )?;
        check(
            (0.0..=1.0).contains(&self.treble_damping),
            "treble damping must be 0 to 1",
        )?;
        check(
            self.treble_damping_from.is_finite() && self.treble_damping_from > 0.0,
            "treble damping frequency must be positive",
        )?;
        check(
            (40_000.0..=800_000.0).contains(&self.sample_rate),
            "sample rate must be at least 40 kHz",
        )?;
        let audible = |f: f64| (20.0..=20_000.0).contains(&f);
        check(
            match self.alignment {
                Alignment::Frequency(f) => audible(f),
                Alignment::Band(a, b) => audible(a) && audible(b),
            },
            "alignment must lie within 20 Hz to 20 kHz",
        )
    }
}

/// Fitted preset and all curves needed to judge or plot it.
///
/// Curves are sampled at [`Solution::freqs`] and aligned so that the reference is at 0 dB.
#[derive(Debug, Clone, PartialEq)]
pub struct Solution {
    pub preset: Preset,
    pub freqs: Vec<f64>,
    pub measured: Vec<f64>,
    pub target: Vec<f64>,
    /// Correction the optimiser aimed for: smoothed, damped and capped.
    pub correction: Vec<f64>,
    /// `measured` with the filters applied. Excludes the preamp, which only shifts the curve.
    pub predicted: Vec<f64>,
    /// Deviation of `measured` from `target` between 20 Hz and 10 kHz, in dB.
    pub rmse_before: f64,
    /// Deviation of `predicted` from `target` over the same range.
    pub rmse_after: f64,
}

/// Resamples a curve and shifts it so that its alignment reference is at 0 dB.
#[must_use]
pub fn aligned(curve: &Curve, alignment: Alignment, freqs: &[f64]) -> Vec<f64> {
    let reference = curve.reference_level(alignment);
    freqs.iter().map(|&f| curve.at(f) - reference).collect()
}

/// Finds the filters that bring `measured` closest to `target`.
///
/// # Errors
/// Fails if an option is outside its documented range.
pub fn solve(
    measured: &Curve,
    target: &Curve,
    options: &Options,
) -> Result<Solution, OptionsError> {
    options.validate()?;
    let freqs = standard_grid();
    let correction = correction(measured, target, options, &freqs);

    let limits = Limits {
        max_boost: options.max_gain_db,
        max_cut: options.max_cut_db,
        min_q: options.min_q,
        max_q: options.max_q,
    };
    let filters: Vec<Filter> = Problem::new(&freqs, &correction, options.sample_rate, limits)
        .fit(options.bands)
        .into_iter()
        .map(|f| rounded(f, &limits))
        .filter(|f| f.gain_db != 0.0)
        .collect();

    let measured = aligned(measured, options.alignment, &freqs);
    let target = aligned(target, options.alignment, &freqs);
    let predicted: Vec<f64> = chain_response_db(&filters, &freqs, options.sample_rate)
        .iter()
        .zip(&measured)
        .map(|(eq, m)| eq + m)
        .collect();

    Ok(Solution {
        rmse_before: deviation(&freqs, &measured, &target),
        rmse_after: deviation(&freqs, &predicted, &target),
        preset: Preset::with_auto_preamp(filters, options.sample_rate),
        freqs,
        measured,
        target,
        correction,
        predicted,
    })
}

fn correction(measured: &Curve, target: &Curve, options: &Options, freqs: &[f64]) -> Vec<f64> {
    let offset =
        target.reference_level(options.alignment) - measured.reference_level(options.alignment);
    // Where either curve has no data, hold the last known error instead of chasing the other one.
    let (m, t) = (measured.points(), target.points());
    let first = m[0].0.max(t[0].0);
    let last = m[m.len() - 1].0.min(t[t.len() - 1].0);
    let error: Vec<f64> = freqs
        .iter()
        .map(|f| f.max(first).min(last))
        .map(|f| target.at(f) - measured.at(f) - offset)
        .collect();

    smooth(&error, POINTS_PER_OCTAVE, options.smoothing)
        .into_iter()
        .zip(freqs)
        .map(|(e, &f)| {
            let x = (f / options.treble_damping_from).log2().clamp(0.0, 1.0);
            let fade = x * x * (3.0 - 2.0 * x);
            // Cap first: fading an uncapped deep null would still ask for a large boost.
            e.clamp(-options.max_cut_db, options.max_gain_db)
                * (1.0 - options.treble_damping * fade)
        })
        .collect()
}

/// Rounds to values people would type in. What is shown, saved and exported is then the same.
fn rounded(f: Filter, limits: &Limits) -> Filter {
    let gain = (f.gain_db * 10.0).round() / 10.0;
    Filter {
        freq: f.freq.round(),
        gain_db: gain.clamp(-limits.max_cut, limits.max_boost),
        q: ((f.q * 100.0).round() / 100.0).clamp(limits.min_q, limits.max_q),
        ..f
    }
}

/// Root mean square difference of two curves between 20 Hz and 10 kHz, in dB.
#[must_use]
pub fn deviation(freqs: &[f64], a: &[f64], b: &[f64]) -> f64 {
    let (sum, n) = freqs
        .iter()
        .zip(a.iter().zip(b))
        .take_while(|(f, _)| **f <= RMSE_MAX_FREQ)
        .fold((0.0, 0.0), |(s, n), (_, (a, b))| {
            (s + (a - b).powi(2), n + 1.0)
        });
    f64::sqrt(sum / f64::max(n, 1.0))
}
