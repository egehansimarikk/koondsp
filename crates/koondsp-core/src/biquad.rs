// SPDX-License-Identifier: GPL-3.0-or-later
//! Second-order IIR sections after Robert Bristow-Johnson's Audio EQ Cookbook.

use std::f64::consts::PI;

use serde::{Deserialize, Serialize};

/// Q of a Butterworth (maximally flat) second-order section.
pub const BUTTERWORTH_Q: f64 = std::f64::consts::FRAC_1_SQRT_2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterKind {
    Peaking,
    LowShelf,
    HighShelf,
    LowPass,
    HighPass,
    /// Constant 0 dB peak gain.
    BandPass,
    Notch,
}

impl FilterKind {
    pub const ALL: [Self; 7] = [
        Self::Peaking,
        Self::LowShelf,
        Self::HighShelf,
        Self::LowPass,
        Self::HighPass,
        Self::BandPass,
        Self::Notch,
    ];

    /// Whether the gain parameter has any effect on this kind.
    #[must_use]
    pub const fn uses_gain(self) -> bool {
        matches!(self, Self::Peaking | Self::LowShelf | Self::HighShelf)
    }
}

/// User-facing description of one equalizer band.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Filter {
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
    pub kind: FilterKind,
    /// Centre frequency (midpoint of the slope for shelves), in Hz.
    pub freq: f64,
    #[serde(default)]
    pub gain_db: f64,
    pub q: f64,
}

const fn enabled_by_default() -> bool {
    true
}

impl Filter {
    #[must_use]
    pub const fn new(kind: FilterKind, freq: f64, gain_db: f64, q: f64) -> Self {
        Self {
            enabled: true,
            kind,
            freq,
            gain_db,
            q,
        }
    }

    /// True when every parameter is finite and inside its mathematical domain.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.freq.is_finite()
            && self.freq > 0.0
            && self.q.is_finite()
            && self.q > 0.0
            && self.gain_db.is_finite()
    }

    /// Coefficients for this band, or a pass-through if it is off or invalid.
    ///
    /// Frequencies at or above Nyquist are pulled just below it, so a preset made for a higher
    /// sample rate can never yield an unstable filter.
    #[must_use]
    pub fn coefficients(&self, sample_rate: f64) -> Coefficients {
        if !self.enabled || !self.is_valid() {
            return Coefficients::IDENTITY;
        }

        let freq = self.freq.min(sample_rate * 0.499);
        let (sn, cs) = (2.0 * PI * freq / sample_rate).sin_cos();
        let alpha = sn / (2.0 * self.q);
        let a = 10f64.powf(self.gain_db / 40.0);
        let beta = 2.0 * a.sqrt() * alpha;
        let (ap, am) = (a + 1.0, a - 1.0);

        let (b, a) = match self.kind {
            FilterKind::Peaking => (
                [1.0 + alpha * a, -2.0 * cs, 1.0 - alpha * a],
                [1.0 + alpha / a, -2.0 * cs, 1.0 - alpha / a],
            ),
            FilterKind::LowShelf => (
                [
                    a * (ap - am * cs + beta),
                    2.0 * a * (am - ap * cs),
                    a * (ap - am * cs - beta),
                ],
                [
                    ap + am * cs + beta,
                    -2.0 * (am + ap * cs),
                    ap + am * cs - beta,
                ],
            ),
            FilterKind::HighShelf => (
                [
                    a * (ap + am * cs + beta),
                    -2.0 * a * (am + ap * cs),
                    a * (ap + am * cs - beta),
                ],
                [
                    ap - am * cs + beta,
                    2.0 * (am - ap * cs),
                    ap - am * cs - beta,
                ],
            ),
            FilterKind::LowPass => (
                [(1.0 - cs) / 2.0, 1.0 - cs, (1.0 - cs) / 2.0],
                [1.0 + alpha, -2.0 * cs, 1.0 - alpha],
            ),
            FilterKind::HighPass => (
                [(1.0 + cs) / 2.0, -(1.0 + cs), (1.0 + cs) / 2.0],
                [1.0 + alpha, -2.0 * cs, 1.0 - alpha],
            ),
            FilterKind::BandPass => ([alpha, 0.0, -alpha], [1.0 + alpha, -2.0 * cs, 1.0 - alpha]),
            FilterKind::Notch => ([1.0, -2.0 * cs, 1.0], [1.0 + alpha, -2.0 * cs, 1.0 - alpha]),
        };

        Coefficients {
            b0: b[0] / a[0],
            b1: b[1] / a[0],
            b2: b[2] / a[0],
            a1: a[1] / a[0],
            a2: a[2] / a[0],
        }
    }
}

/// Transfer function coefficients normalised so that `a0 == 1`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Coefficients {
    pub b0: f64,
    pub b1: f64,
    pub b2: f64,
    pub a1: f64,
    pub a2: f64,
}

impl Coefficients {
    pub const IDENTITY: Self = Self {
        b0: 1.0,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
    };

    /// Squared magnitude at `phi = sin²(ω/2)`.
    ///
    /// Working in `phi` instead of `cos ω` avoids the cancellation that ruins the textbook form
    /// at low frequencies. It also lets callers precompute `phi` once per grid point.
    #[must_use]
    pub fn power_at_phi(&self, phi: f64) -> f64 {
        let Self { b0, b1, b2, a1, a2 } = *self;
        let poly = |c0: f64, c1: f64, c2: f64| {
            let sum = c0 + c1 + c2;
            sum * sum - 4.0 * phi * (c0 * c1 + 4.0 * c0 * c2 + c1 * c2) + 16.0 * c0 * c2 * phi * phi
        };
        // Rounding can push an exact zero (notch, pass filters) marginally below zero.
        poly(b0, b1, b2).max(0.0) / poly(1.0, a1, a2)
    }

    /// Magnitude in dB at `freq`, floored at -300 dB so that exact zeros stay finite.
    #[must_use]
    pub fn magnitude_db(&self, freq: f64, sample_rate: f64) -> f64 {
        power_to_db(self.power_at_phi(phi(freq, sample_rate)))
    }

    /// Frequency of a pair of complex poles in Hz, which is where a resonance peaks.
    #[must_use]
    pub fn resonance(&self, sample_rate: f64) -> Option<f64> {
        let cos = -self.a1 / (2.0 * self.a2.max(0.0).sqrt());
        (cos.abs() < 1.0).then(|| cos.acos() / (2.0 * PI) * sample_rate)
    }

    /// Whether both poles lie strictly inside the unit circle.
    #[must_use]
    pub fn is_stable(&self) -> bool {
        self.a2.abs() < 1.0 && self.a1.abs() < 1.0 + self.a2
    }
}

/// `sin²(ω/2)` for a frequency in Hz; see [`Coefficients::power_at_phi`].
#[must_use]
pub fn phi(freq: f64, sample_rate: f64) -> f64 {
    (PI * freq / sample_rate).sin().powi(2)
}

#[must_use]
pub(crate) fn power_to_db(power: f64) -> f64 {
    10.0 * power.max(1e-30).log10()
}

/// A running filter for one channel (transposed direct form II).
///
/// Allocation-free and lock-free, so it may be used on the audio thread.
#[derive(Debug, Clone, Copy)]
pub struct Biquad {
    coefficients: Coefficients,
    z1: f64,
    z2: f64,
}

impl Biquad {
    #[must_use]
    pub const fn new(coefficients: Coefficients) -> Self {
        Self {
            coefficients,
            z1: 0.0,
            z2: 0.0,
        }
    }

    /// Swaps coefficients while keeping the filter memory, which avoids a hard click.
    pub const fn set_coefficients(&mut self, coefficients: Coefficients) {
        self.coefficients = coefficients;
    }

    pub const fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }

    #[inline]
    pub fn process(&mut self, x: f64) -> f64 {
        let c = &self.coefficients;
        let y = c.b0 * x + self.z1;
        self.z1 = c.b1 * x - c.a1 * y + self.z2;
        self.z2 = c.b2 * x - c.a2 * y;
        y
    }

    /// Filters a block in place.
    pub fn process_block(&mut self, samples: &mut [f64]) {
        for s in samples {
            *s = self.process(*s);
        }
        self.flush_denormals();
    }

    /// Clears vanishingly small filter memory, which would slow the processor down during
    /// silence. Call it once per block.
    pub fn flush_denormals(&mut self) {
        for z in [&mut self.z1, &mut self.z2] {
            if z.abs() < 1e-30 {
                *z = 0.0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FS: f64 = 48_000.0;

    fn db(f: Filter, freq: f64) -> f64 {
        f.coefficients(FS).magnitude_db(freq, FS)
    }

    #[track_caller]
    fn close(a: f64, b: f64, tol: f64) {
        assert!((a - b).abs() <= tol, "{a} vs {b} (tolerance {tol})");
    }

    #[test]
    fn peaking_hits_its_gain_at_centre_and_is_flat_far_away() {
        for gain in [-12.0, -3.0, 4.5, 9.0] {
            let f = Filter::new(FilterKind::Peaking, 1000.0, gain, 2.0);
            close(db(f, 1000.0), gain, 1e-9);
            close(db(f, 1e-3), 0.0, 1e-9);
            close(db(f, FS / 2.0), 0.0, 1e-9);
        }
    }

    #[test]
    fn shelves_reach_full_gain_on_one_side_and_half_at_centre() {
        let low = Filter::new(FilterKind::LowShelf, 105.0, 6.0, 0.7);
        close(db(low, 0.0), 6.0, 1e-9);
        close(db(low, 105.0), 3.0, 1e-9);
        close(db(low, FS / 2.0), 0.0, 1e-9);

        let high = Filter::new(FilterKind::HighShelf, 8000.0, -5.0, 0.7);
        close(db(high, 0.0), 0.0, 1e-9);
        close(db(high, 8000.0), -2.5, 1e-9);
        close(db(high, FS / 2.0), -5.0, 1e-9);
    }

    #[test]
    fn pass_filters_are_minus_3_db_at_cutoff_with_butterworth_q() {
        for kind in [FilterKind::LowPass, FilterKind::HighPass] {
            let f = Filter::new(kind, 500.0, 0.0, BUTTERWORTH_Q);
            close(db(f, 500.0), -3.0103, 1e-4);
        }
        let lp = Filter::new(FilterKind::LowPass, 500.0, 0.0, BUTTERWORTH_Q);
        close(db(lp, 0.0), 0.0, 1e-9);
        // 12 dB per octave, measured far above cutoff but far below Nyquist.
        let lp = Filter::new(FilterKind::LowPass, 50.0, 0.0, BUTTERWORTH_Q);
        close(db(lp, 500.0) - db(lp, 1000.0), 12.04, 0.05);
    }

    #[test]
    fn band_pass_and_notch_behave_at_centre() {
        let bp = Filter::new(FilterKind::BandPass, 1000.0, 0.0, 1.0);
        close(db(bp, 1000.0), 0.0, 1e-9);
        assert!(db(bp, 10.0) < -35.0);

        let notch = Filter::new(FilterKind::Notch, 1000.0, 0.0, 5.0);
        assert!(db(notch, 1000.0) < -100.0);
        close(db(notch, 10.0), 0.0, 1e-3);
    }

    #[test]
    fn boost_and_cut_cancel() {
        for kind in [
            FilterKind::Peaking,
            FilterKind::LowShelf,
            FilterKind::HighShelf,
        ] {
            let up = Filter::new(kind, 2500.0, 7.0, 1.3);
            let down = Filter::new(kind, 2500.0, -7.0, 1.3);
            for freq in [20.0, 400.0, 2500.0, 9000.0, 20_000.0] {
                close(db(up, freq) + db(down, freq), 0.0, 1e-9);
            }
        }
    }

    #[test]
    fn every_kind_is_stable_across_extreme_parameters() {
        for kind in FilterKind::ALL {
            for freq in [1.0, 20.0, 1000.0, 20_000.0, 23_999.0, 24_000.0, 96_000.0] {
                for q in [0.05, 0.7, 10.0, 100.0] {
                    for gain in [-30.0, 0.0, 30.0] {
                        let c = Filter::new(kind, freq, gain, q).coefficients(FS);
                        assert!(c.is_stable(), "{kind:?} {freq} {q} {gain}: {c:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn disabled_or_invalid_filters_pass_audio_through() {
        let mut f = Filter::new(FilterKind::Peaking, 1000.0, 6.0, 1.0);
        f.enabled = false;
        assert_eq!(f.coefficients(FS), Coefficients::IDENTITY);
        for bad in [
            Filter::new(FilterKind::Peaking, f64::NAN, 6.0, 1.0),
            Filter::new(FilterKind::Peaking, 0.0, 6.0, 1.0),
            Filter::new(FilterKind::Peaking, 1000.0, 6.0, 0.0),
            Filter::new(FilterKind::Peaking, 1000.0, f64::INFINITY, 1.0),
        ] {
            assert_eq!(bad.coefficients(FS), Coefficients::IDENTITY);
        }
    }

    /// The time-domain filter and the analytic response must describe the same system.
    #[test]
    fn measured_impulse_response_matches_analytic_magnitude() {
        for kind in FilterKind::ALL {
            let c = Filter::new(kind, 3000.0, 6.0, 1.4).coefficients(FS);
            let mut bq = Biquad::new(c);
            let mut h = vec![0.0; 8192];
            h[0] = 1.0;
            bq.process_block(&mut h);
            for freq in [100.0, 1000.0, 2500.0, 8000.0, 15_000.0] {
                let w = 2.0 * PI * freq / FS;
                let (mut re, mut im) = (0.0, 0.0);
                for (n, x) in h.iter().enumerate() {
                    let (s, c) = (w * n as f64).sin_cos();
                    re += x * c;
                    im -= x * s;
                }
                close(
                    10.0 * (re * re + im * im).log10(),
                    c.magnitude_db(freq, FS),
                    1e-6,
                );
            }
        }
    }
}
