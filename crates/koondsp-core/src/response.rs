// SPDX-License-Identifier: GPL-3.0-or-later
//! Magnitude response of filter chains on logarithmic frequency grids.

use crate::biquad::{Coefficients, Filter, phi, power_to_db};

pub const MIN_FREQ: f64 = 20.0;
pub const MAX_FREQ: f64 = 20_000.0;
/// Standard resolution used for curve fitting and plotting.
pub const POINTS_PER_OCTAVE: usize = 48;

/// Frequencies from `min` up to at most `max`, spaced exactly `1/points_per_octave` octaves apart.
#[must_use]
pub fn log_grid(min: f64, max: f64, points_per_octave: usize) -> Vec<f64> {
    let ppo = points_per_octave as f64;
    // The epsilon keeps `max` itself when it is a whole number of steps away.
    let steps = ((max / min).log2() * ppo + 1e-9).floor() as usize;
    (0..=steps).map(|i| min * (i as f64 / ppo).exp2()).collect()
}

/// The 20 Hz – 20 kHz, 48 points per octave grid used throughout the application.
#[must_use]
pub fn standard_grid() -> Vec<f64> {
    log_grid(MIN_FREQ, MAX_FREQ, POINTS_PER_OCTAVE)
}

/// Combined gain of a chain, in dB, at every frequency of `freqs`. Excludes any preamp.
#[must_use]
pub fn chain_response_db(filters: &[Filter], freqs: &[f64], sample_rate: f64) -> Vec<f64> {
    sections_response_db(&coefficients(filters, sample_rate), freqs, sample_rate)
}

/// Like [`chain_response_db`], for filters that are given by their coefficients.
#[must_use]
pub fn sections_response_db(chain: &[Coefficients], freqs: &[f64], sample_rate: f64) -> Vec<f64> {
    freqs
        .iter()
        .map(|&f| chain_at_phi(chain, phi(f, sample_rate)))
        .collect()
}

/// Highest gain of the chain between DC and Nyquist, in dB.
#[must_use]
pub fn peak_gain_db(filters: &[Filter], sample_rate: f64) -> f64 {
    let centres = filters.iter().map(|f| f.freq);
    highest_gain_db(&coefficients(filters, sample_rate), centres, sample_rate)
}

/// Like [`peak_gain_db`], for filters that are given by their coefficients.
#[must_use]
pub fn sections_peak_gain_db(chain: &[Coefficients], sample_rate: f64) -> f64 {
    let resonances = chain.iter().filter_map(|c| c.resonance(sample_rate));
    highest_gain_db(chain, resonances, sample_rate)
}

/// `centres` join the grid, so that a resonance narrower than a grid step is not missed.
fn highest_gain_db(
    chain: &[Coefficients],
    centres: impl Iterator<Item = f64>,
    sample_rate: f64,
) -> f64 {
    let nyquist = sample_rate / 2.0;
    let at = |freq: f64| chain_at_phi(chain, phi(freq, sample_rate));

    let mut freqs = log_grid(5.0, nyquist, POINTS_PER_OCTAVE);
    freqs.extend(centres.filter(|f| *f < nyquist));
    freqs.extend([0.0, nyquist]);
    freqs.retain(|f| f.is_finite() && *f >= 0.0);
    freqs.sort_by(f64::total_cmp);

    let gains: Vec<f64> = freqs.iter().map(|&f| at(f)).collect();
    let mut peak = f64::NEG_INFINITY;
    for i in 0..freqs.len() {
        peak = peak.max(gains[i]);
        let is_local_maximum =
            i > 0 && i + 1 < freqs.len() && gains[i] >= gains[i - 1] && gains[i] >= gains[i + 1];
        if is_local_maximum {
            peak = peak.max(golden_section_max(freqs[i - 1], freqs[i + 1], at));
        }
    }
    peak
}

/// Preamp that brings the chain's highest boost down to exactly 0 dB. Never positive.
#[must_use]
pub fn auto_preamp_db(filters: &[Filter], sample_rate: f64) -> f64 {
    // `0.0 - x` rather than `-x`, so that a flat chain yields 0.0 and not -0.0.
    0.0 - peak_gain_db(filters, sample_rate).max(0.0)
}

/// Filters that are turned on, by their coefficients.
#[must_use]
pub fn coefficients(filters: &[Filter], sample_rate: f64) -> Vec<Coefficients> {
    filters
        .iter()
        .filter(|f| f.enabled)
        .map(|f| f.coefficients(sample_rate))
        .collect()
}

fn chain_at_phi(chain: &[Coefficients], phi: f64) -> f64 {
    chain.iter().map(|c| power_to_db(c.power_at_phi(phi))).sum()
}

fn golden_section_max(mut lo: f64, mut hi: f64, f: impl Fn(f64) -> f64) -> f64 {
    const INV_PHI: f64 = 0.618_033_988_749_894_9;
    for _ in 0..40 {
        let a = hi - (hi - lo) * INV_PHI;
        let b = lo + (hi - lo) * INV_PHI;
        if f(a) > f(b) {
            hi = b;
        } else {
            lo = a;
        }
    }
    f(f64::midpoint(lo, hi))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FilterKind::{HighPass, LowShelf, Peaking};

    const FS: f64 = 48_000.0;

    #[test]
    fn standard_grid_has_constant_log_spacing_inside_the_audible_band() {
        let g = standard_grid();
        assert_eq!(g.len(), 479);
        assert_eq!(g[0], MIN_FREQ);
        assert!(*g.last().unwrap() <= MAX_FREQ && *g.last().unwrap() > 19_800.0);
        for w in g.windows(2) {
            assert!(((w[1] / w[0]).log2() - 1.0 / 48.0).abs() < 1e-12);
        }
    }

    #[test]
    fn grid_includes_an_endpoint_that_falls_on_a_step() {
        let g = log_grid(20.0, 640.0, 12);
        assert_eq!(g.len(), 61);
        assert!((g.last().unwrap() - 640.0).abs() < 1e-9);
    }

    #[test]
    fn chain_is_the_sum_of_its_enabled_filters() {
        let a = Filter::new(Peaking, 200.0, 4.0, 1.0);
        let b = Filter::new(Peaking, 3000.0, -6.0, 2.0);
        let mut off = Filter::new(Peaking, 1000.0, 12.0, 1.0);
        off.enabled = false;
        let grid = standard_grid();
        let both = chain_response_db(&[a, off, b], &grid, FS);
        let (ra, rb) = (
            chain_response_db(&[a], &grid, FS),
            chain_response_db(&[b], &grid, FS),
        );
        for i in 0..grid.len() {
            assert!((both[i] - ra[i] - rb[i]).abs() < 1e-12);
        }
    }

    #[test]
    fn preamp_exactly_offsets_the_peak() {
        let f = Filter::new(Peaking, 1234.5, 6.3, 8.0);
        assert!((auto_preamp_db(&[f], FS) + 6.3).abs() < 1e-9);

        // Overlapping boosts add up between their centres; compare against a brute-force scan.
        let chain = [
            Filter::new(Peaking, 900.0, 4.0, 3.0),
            Filter::new(Peaking, 1100.0, 4.0, 3.0),
        ];
        let brute = (0..200_000)
            .map(|i| 800.0 + f64::from(i) * 0.002)
            .map(|f| chain_response_db(&chain, &[f], FS)[0])
            .fold(f64::MIN, f64::max);
        assert!(brute > 4.5);
        assert!((auto_preamp_db(&chain, FS) + brute).abs() < 1e-6);
    }

    #[test]
    fn preamp_sees_boosts_below_the_audible_band() {
        let shelf = Filter::new(LowShelf, 15.0, 6.0, 0.7);
        assert!((auto_preamp_db(&[shelf], FS) + 6.0).abs() < 0.01);
    }

    #[test]
    fn preamp_is_zero_without_boost() {
        assert_eq!(auto_preamp_db(&[], FS), 0.0);
        assert!(auto_preamp_db(&[], FS).is_sign_positive());
        let cut = Filter::new(Peaking, 1000.0, -6.0, 1.0);
        assert!(auto_preamp_db(&[cut], FS).abs() < 1e-9);
        let hp = Filter::new(HighPass, 30.0, 0.0, 0.7);
        assert!(auto_preamp_db(&[hp], FS).abs() < 1e-6);
    }
}
