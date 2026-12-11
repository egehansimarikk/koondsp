// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded Levenberg–Marquardt fit of biquad bands to a correction curve.
//!
//! Bands are added one at a time where they help most, and all bands are re-optimised together
//! after each addition. Finally every band is removed and placed again in turn, which escapes
//! most of the local minima that a purely greedy placement gets stuck in. The procedure is
//! deterministic.

use koondsp_core::{Filter, FilterKind, biquad::phi};

/// Parameters of a band in optimiser space: ln(frequency), gain in dB, ln(Q).
type Params = [f64; 3];

/// Cost, in mean squared dB, per squared dB of filter gain. Just large enough to stop two bands
/// from drifting towards huge opposing gains that cancel out.
const GAIN_PENALTY: f64 = 2e-5;

#[derive(Debug, Clone, Copy)]
struct Band {
    kind: FilterKind,
    p: Params,
}

impl Band {
    fn filter(&self) -> Filter {
        Filter::new(self.kind, self.p[0].exp(), self.p[1], self.p[2].exp())
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    pub max_boost: f64,
    pub max_cut: f64,
    pub min_q: f64,
    pub max_q: f64,
}

impl Limits {
    /// Lower and upper parameter bounds, or `None` if the Q range rules this kind out.
    fn bounds(&self, kind: FilterKind) -> Option<(Params, Params)> {
        let (f_lo, f_hi, q_lo, q_hi) = match kind {
            // Shelves steeper than this ring and overshoot.
            FilterKind::LowShelf => (30.0, 500.0, self.min_q, self.max_q.min(0.9)),
            FilterKind::HighShelf => (1500.0, 14_000.0, self.min_q, self.max_q.min(0.9)),
            _ => (20.0, 20_000.0, self.min_q, self.max_q),
        };
        (q_lo <= q_hi).then(|| {
            (
                [f64::ln(f_lo), -self.max_cut, q_lo.ln()],
                [f64::ln(f_hi), self.max_boost, q_hi.ln()],
            )
        })
    }
}

pub(crate) struct Problem<'a> {
    freqs: &'a [f64],
    phis: Vec<f64>,
    target: &'a [f64],
    sample_rate: f64,
    limits: Limits,
}

impl<'a> Problem<'a> {
    pub fn new(freqs: &'a [f64], target: &'a [f64], sample_rate: f64, limits: Limits) -> Self {
        assert_eq!(freqs.len(), target.len());
        Self {
            freqs,
            phis: freqs.iter().map(|&f| phi(f, sample_rate)).collect(),
            target,
            sample_rate,
            limits,
        }
    }

    /// Fits up to `count` bands and returns them ordered by frequency.
    pub fn fit(&self, count: usize) -> Vec<Filter> {
        let mut bands: Vec<Band> = Vec::with_capacity(count);
        while bands.len() < count && self.add_best_band(&mut bands) {
            self.levenberg_marquardt(&mut bands, 20);
        }
        self.levenberg_marquardt(&mut bands, 100);

        for _ in 0..3 {
            let before = self.cost(&bands);
            for i in 0..bands.len() {
                let mut trial = bands.clone();
                trial.remove(i);
                if self.add_best_band(&mut trial) {
                    self.levenberg_marquardt(&mut trial, 40);
                    if self.cost(&trial) < self.cost(&bands) {
                        bands = trial;
                    }
                }
            }
            if self.cost(&bands) > before * 0.99 {
                break;
            }
        }
        self.levenberg_marquardt(&mut bands, 200);

        let mut filters: Vec<Filter> = bands.iter().map(Band::filter).collect();
        filters.sort_by(|a, b| a.freq.total_cmp(&b.freq));
        filters
    }

    fn response(&self, band: &Band) -> Vec<f64> {
        let c = band.filter().coefficients(self.sample_rate);
        self.phis
            .iter()
            .map(|&p| 10.0 * c.power_at_phi(p).log10())
            .collect()
    }

    fn residual(&self, bands: &[Band]) -> Vec<f64> {
        let mut r = self.target.to_vec();
        for band in bands {
            for (r, y) in r.iter_mut().zip(self.response(band)) {
                *r -= y;
            }
        }
        r
    }

    fn cost(&self, bands: &[Band]) -> f64 {
        cost_of(&self.residual(bands), bands)
    }

    /// Tries a band at each prominent residual lobe plus the unused shelf types, tunes each
    /// candidate on its own and keeps the best. Returns false if none improves the fit.
    fn add_best_band(&self, bands: &mut Vec<Band>) -> bool {
        let residual = self.residual(bands);
        let mut candidates = self.lobes(&residual);
        for (kind, freq) in [
            (FilterKind::LowShelf, 105.0),
            (FilterKind::HighShelf, 8000.0),
        ] {
            if bands.iter().all(|b| b.kind != kind) {
                let is_low = kind == FilterKind::LowShelf;
                let side = self
                    .freqs
                    .iter()
                    .zip(&residual)
                    .filter(|(f, _)| (**f < freq) == is_low);
                let (sum, n) = side.fold((0.0, 0.0), |(s, n), (_, r)| (s + r, n + 1.0));
                candidates.push(Band {
                    kind,
                    p: [f64::ln(freq), sum / f64::max(n, 1.0), f64::ln(0.7)],
                });
            }
        }

        let single = Problem {
            freqs: self.freqs,
            phis: self.phis.clone(),
            target: &residual,
            sample_rate: self.sample_rate,
            limits: self.limits,
        };
        let best = candidates
            .into_iter()
            .filter_map(|mut band| {
                let (lo, hi) = self.limits.bounds(band.kind)?;
                for k in 0..3 {
                    band.p[k] = band.p[k].clamp(lo[k], hi[k]);
                }
                let mut fitted = [band];
                single.levenberg_marquardt(&mut fitted, 25);
                Some((single.cost(&fitted), fitted[0]))
            })
            .min_by(|a, b| a.0.total_cmp(&b.0));

        match best {
            Some((cost, band)) if cost < cost_of(&residual, &[]) - 1e-9 => {
                bands.push(band);
                true
            }
            _ => false,
        }
    }

    /// Peaking bands matching the residual's largest same-sign regions.
    fn lobes(&self, residual: &[f64]) -> Vec<Band> {
        let mut lobes: Vec<(f64, Band)> = Vec::new();
        let mut start = 0;
        for lobe in residual.chunk_by(|a, b| (*a >= 0.0) == (*b >= 0.0)) {
            let area: f64 = lobe.iter().map(|r| r.abs()).sum();
            let (offset, peak) = lobe
                .iter()
                .copied()
                .enumerate()
                .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
                .unwrap_or((0, 0.0));
            if peak != 0.0 {
                // Bandwidth of a rectangle with the same area and height.
                let points = area / peak.abs();
                let step = (self.freqs[1] / self.freqs[0]).log2();
                let octaves = (points * step).clamp(0.05, 6.0);
                let q = 1.0 / (2.0 * (std::f64::consts::LN_2 / 2.0 * octaves).sinh());
                lobes.push((
                    area * peak.abs(),
                    Band {
                        kind: FilterKind::Peaking,
                        p: [self.freqs[start + offset].ln(), peak, q.ln()],
                    },
                ));
            }
            start += lobe.len();
        }
        lobes.sort_by(|a, b| b.0.total_cmp(&a.0));
        lobes.into_iter().take(5).map(|(_, b)| b).collect()
    }

    /// Minimises the cost over all parameters of `bands`, keeping them inside their bounds.
    ///
    /// Parameters sitting on a bound with the gradient pointing outwards are frozen for the
    /// iteration. The remaining step is clamped, and accepted only if it lowers the cost.
    fn levenberg_marquardt(&self, bands: &mut [Band], max_iterations: usize) {
        let bounds: Vec<(Params, Params)> = bands
            .iter()
            .filter_map(|b| self.limits.bounds(b.kind))
            .collect();
        if bands.is_empty() || bounds.len() != bands.len() {
            return;
        }
        let n = bands.len() * 3;
        let m = self.target.len() as f64;
        let mut residual = self.residual(bands);
        let mut cost = cost_of(&residual, bands);
        let mut lambda = 1e-2;

        for _ in 0..max_iterations {
            let jacobian: Vec<Vec<f64>> = (0..n)
                .map(|j| self.derivative(&bands[j / 3], j % 3))
                .collect();

            let mut gradient = vec![0.0; n];
            let mut hessian = vec![vec![0.0; n]; n];
            for i in 0..n {
                gradient[i] = dot(&jacobian[i], &residual) / m;
                for j in 0..=i {
                    let h = dot(&jacobian[i], &jacobian[j]) / m;
                    hessian[i][j] = h;
                    hessian[j][i] = h;
                }
                if i % 3 == 1 {
                    gradient[i] -= GAIN_PENALTY * bands[i / 3].p[1];
                    hessian[i][i] += GAIN_PENALTY;
                }
            }

            let free: Vec<usize> = (0..n)
                .filter(|&i| {
                    let (lo, hi) = &bounds[i / 3];
                    let p = bands[i / 3].p[i % 3];
                    !(p <= lo[i % 3] && gradient[i] < 0.0 || p >= hi[i % 3] && gradient[i] > 0.0)
                })
                .collect();

            let mut improvement = None;
            while lambda < 1e8 {
                let trial = solve_damped(&hessian, &gradient, &free, lambda).map(|step| {
                    let mut trial = bands.to_vec();
                    for (&i, d) in free.iter().zip(step) {
                        let (lo, hi) = &bounds[i / 3];
                        let p = &mut trial[i / 3].p[i % 3];
                        *p = (*p + d).clamp(lo[i % 3], hi[i % 3]);
                    }
                    let r = self.residual(&trial);
                    (cost_of(&r, &trial), r, trial)
                });
                if let Some((c, r, trial)) = trial
                    && c < cost
                {
                    improvement = Some(cost - c);
                    cost = c;
                    residual = r;
                    bands.copy_from_slice(&trial);
                    lambda = (lambda * 0.2).max(1e-9);
                    break;
                }
                lambda *= 5.0;
            }
            match improvement {
                Some(gain) if gain > cost * 1e-7 => {}
                _ => break,
            }
        }
    }

    /// Derivative of a band's response with respect to one of its parameters.
    fn derivative(&self, band: &Band, parameter: usize) -> Vec<f64> {
        const H: f64 = 1e-4;
        let shifted = |h: f64| {
            let mut b = *band;
            b.p[parameter] += h;
            self.response(&b)
        };
        let mut up = shifted(H);
        for (u, d) in up.iter_mut().zip(shifted(-H)) {
            *u = (*u - d) / (2.0 * H);
        }
        up
    }
}

fn cost_of(residual: &[f64], bands: &[Band]) -> f64 {
    let penalty: f64 = bands.iter().map(|b| b.p[1] * b.p[1]).sum();
    dot(residual, residual) / residual.len() as f64 + GAIN_PENALTY * penalty
}

fn dot(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// Solves `(H + λ·diag(H)) x = g` restricted to the `free` parameters by Cholesky decomposition.
/// Returns `None` if the matrix is not positive definite, in which case λ has to grow.
fn solve_damped(h: &[Vec<f64>], g: &[f64], free: &[usize], lambda: f64) -> Option<Vec<f64>> {
    let n = free.len();
    let mut l = vec![vec![0.0; n]; n];
    for i in 0..n {
        for j in 0..=i {
            let mut sum = h[free[i]][free[j]];
            if i == j {
                // The constant handles parameters without influence, such as Q at 0 dB gain.
                sum += lambda * sum + 1e-9;
            }
            sum -= dot(&l[i][..j], &l[j][..j]);
            if i == j {
                if sum <= 0.0 || !sum.is_finite() {
                    return None;
                }
                l[i][i] = sum.sqrt();
            } else {
                l[i][j] = sum / l[j][j];
            }
        }
    }
    let mut x = vec![0.0; n];
    for i in 0..n {
        x[i] = (g[free[i]] - dot(&l[i][..i], &x[..i])) / l[i][i];
    }
    for i in (0..n).rev() {
        let tail: f64 = (i + 1..n).map(|k| l[k][i] * x[k]).sum();
        x[i] = (x[i] - tail) / l[i][i];
    }
    Some(x)
}

#[cfg(test)]
mod tests {
    use super::*;
    use koondsp_core::response::{chain_response_db, standard_grid};

    const FS: f64 = 48_000.0;
    const LIMITS: Limits = Limits {
        max_boost: 9.0,
        max_cut: 12.0,
        min_q: 0.5,
        max_q: 10.0,
    };

    #[test]
    fn cholesky_solves_a_small_system_and_honours_the_free_set() {
        let h = vec![
            vec![4.0, 2.0, 9.0],
            vec![2.0, 3.0, 9.0],
            vec![9.0, 9.0, 9.0],
        ];
        let x = solve_damped(&h, &[10.0, 8.0, 0.0], &[0, 1], 0.0).unwrap();
        assert!(
            (x[0] - 1.75).abs() < 1e-6 && (x[1] - 1.5).abs() < 1e-6,
            "{x:?}"
        );
        assert!(solve_damped(&[vec![-1.0]], &[1.0], &[0], 0.0).is_none());
    }

    #[test]
    fn recovers_known_filters() {
        let truth = [
            Filter::new(FilterKind::Peaking, 180.0, -3.0, 0.8),
            Filter::new(FilterKind::Peaking, 1200.0, 2.5, 1.5),
            Filter::new(FilterKind::Peaking, 3200.0, -5.0, 3.0),
            Filter::new(FilterKind::Peaking, 7000.0, 4.0, 4.0),
        ];
        let grid = standard_grid();
        let target = chain_response_db(&truth, &grid, FS);
        let found = Problem::new(&grid, &target, FS, LIMITS).fit(4);
        assert_eq!(found.len(), 4);
        for (a, b) in truth.iter().zip(&found) {
            assert_eq!(a.kind, b.kind);
            assert!((a.freq / b.freq).log2().abs() < 0.01, "{a:?} {b:?}");
            assert!((a.gain_db - b.gain_db).abs() < 0.05, "{a:?} {b:?}");
            assert!((a.q / b.q).ln().abs() < 0.03, "{a:?} {b:?}");
        }
    }

    #[test]
    fn finds_shelves() {
        let truth = [
            Filter::new(FilterKind::LowShelf, 120.0, 6.0, 0.7),
            Filter::new(FilterKind::HighShelf, 6000.0, -4.0, 0.7),
        ];
        let grid = standard_grid();
        let target = chain_response_db(&truth, &grid, FS);
        let found = Problem::new(&grid, &target, FS, LIMITS).fit(2);
        assert_eq!(found[0].kind, FilterKind::LowShelf);
        assert_eq!(found[1].kind, FilterKind::HighShelf);
        assert!((found[0].gain_db - 6.0).abs() < 0.1);
        assert!((found[1].gain_db + 4.0).abs() < 0.1);
    }

    #[test]
    fn needs_no_bands_for_a_flat_target() {
        let grid = standard_grid();
        let target = vec![0.0; grid.len()];
        assert!(Problem::new(&grid, &target, FS, LIMITS).fit(5).is_empty());
    }
}
