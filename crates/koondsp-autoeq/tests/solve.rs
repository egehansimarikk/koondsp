// SPDX-License-Identifier: GPL-3.0-or-later
//! End-to-end checks of the solver against the bundled targets.

use koondsp_autoeq::{Alignment, Curve, Options, Solution, Target, solve};
use koondsp_core::{
    Filter, FilterKind, eqapo,
    response::{chain_response_db, peak_gain_db, standard_grid},
};

/// A plausible headphone: the target, distorted by known deviations and narrow ripple.
fn headphone(target: &Curve, level: f64) -> Curve {
    let grid = standard_grid();
    let deviation = chain_response_db(
        &[
            Filter::new(FilterKind::LowShelf, 90.0, -5.0, 0.7),
            Filter::new(FilterKind::Peaking, 250.0, 3.0, 0.9),
            Filter::new(FilterKind::Peaking, 1800.0, -2.5, 1.8),
            Filter::new(FilterKind::Peaking, 4500.0, -4.0, 2.5),
            Filter::new(FilterKind::Peaking, 8200.0, 6.0, 4.0),
        ],
        &grid,
        48_000.0,
    );
    Curve::new(grid.iter().zip(deviation).enumerate().map(|(i, (&f, d))| {
        let ripple = 0.3 * (i as f64 * 1.7).sin();
        (f, target.at(f) + d + ripple + level)
    }))
    .unwrap()
}

fn run(options: &Options) -> Solution {
    let target = Target::HarmanIe2019.curve();
    solve(&headphone(&target, 94.0), &target, options).unwrap()
}

#[test]
fn reaches_every_bundled_target() {
    for target in Target::ALL {
        let curve = target.curve();
        let s = solve(&headphone(&curve, 94.0), &curve, &Options::default()).unwrap();
        assert!(s.rmse_before > 2.0, "{target:?}: {}", s.rmse_before);
        assert!(s.rmse_after < 0.5, "{target:?}: {}", s.rmse_after);
    }
}

#[test]
fn respects_user_constraints() {
    for (bands, max_gain_db, min_q, max_q) in
        [(5, 6.0, 0.5, 10.0), (8, 3.0, 1.0, 2.0), (12, 9.0, 0.5, 4.0)]
    {
        let s = run(&Options {
            bands,
            max_gain_db,
            min_q,
            max_q,
            ..Options::default()
        });
        assert!((1..=bands).contains(&s.preset.filters.len()));
        for f in &s.preset.filters {
            assert!(f.enabled && f.is_valid());
            assert!((-12.0..=max_gain_db).contains(&f.gain_db), "{f:?}");
            assert!((min_q..=max_q).contains(&f.q), "{f:?}");
            assert!((20.0..=20_000.0).contains(&f.freq), "{f:?}");
        }
        assert!(s.rmse_after < s.rmse_before);
        // Overlapping filters may add up, but not far beyond the cap.
        assert!(peak_gain_db(&s.preset.filters, 48_000.0) < max_gain_db + 1.0);
    }
}

#[test]
fn more_bands_never_fit_worse() {
    let rmse = |bands| {
        run(&Options {
            bands,
            ..Options::default()
        })
        .rmse_after
    };
    let (five, eight, twelve) = (rmse(5), rmse(8), rmse(12));
    assert!(eight <= five + 0.02, "{eight} vs {five}");
    assert!(twelve <= eight + 0.02, "{twelve} vs {eight}");
}

#[test]
fn preamp_prevents_clipping_exactly() {
    let s = run(&Options::default());
    let peak = peak_gain_db(&s.preset.filters, 48_000.0);
    assert!(peak > 1.0);
    assert!((s.preset.preamp_db + peak).abs() < 1e-9);
}

#[test]
fn absolute_level_of_the_measurement_is_irrelevant() {
    let target = Target::HarmanOe2018.curve();
    let solve_at = |level| {
        solve(&headphone(&target, level), &target, &Options::default())
            .unwrap()
            .preset
    };
    assert_eq!(solve_at(0.0), solve_at(64.0));
}

#[test]
fn treble_spikes_are_not_boosted() {
    let target = Target::HarmanIe2019.curve();
    let measured = Curve::new(standard_grid().into_iter().map(|f| {
        // A deep, narrow null as caused by a coupler resonance.
        let null = -25.0 * (-((f / 15_000.0).log2() * 12.0).powi(2)).exp();
        (f, target.at(f) + null)
    }))
    .unwrap();
    let boost_at_null = |damping| {
        let options = Options {
            treble_damping: damping,
            ..Options::default()
        };
        let s = solve(&measured, &target, &options).unwrap();
        chain_response_db(&s.preset.filters, &[15_000.0], 48_000.0)[0]
    };
    assert!(boost_at_null(0.0) > 4.0);
    assert!(boost_at_null(1.0) < 3.5);
}

#[test]
fn missing_bass_data_is_not_extrapolated() {
    let target = Target::HarmanIe2019.curve();
    // Measured from 150 Hz up, and on target there.
    let measured = Curve::new(
        standard_grid()
            .into_iter()
            .filter(|f| *f >= 150.0)
            .map(|f| (f, target.at(f))),
    )
    .unwrap();
    let s = solve(&measured, &target, &Options::default()).unwrap();
    // The two curves are sampled at different frequencies, hence the small tolerance.
    assert!(s.correction.iter().all(|c| c.abs() < 0.05));
    assert!(s.preset.filters.is_empty());
    assert_eq!(s.preset.preamp_db, 0.0);
}

#[test]
fn band_alignment_is_supported() {
    let s = run(&Options {
        alignment: Alignment::Band(100.0, 1000.0),
        ..Options::default()
    });
    let mean: f64 = {
        let band: Vec<f64> = s
            .freqs
            .iter()
            .zip(&s.measured)
            .filter(|(f, _)| (100.0..=1000.0).contains(*f))
            .map(|(_, m)| *m)
            .collect();
        band.iter().sum::<f64>() / band.len() as f64
    };
    assert!(mean.abs() < 0.05, "{mean}");
    assert!(s.rmse_after < 0.5);
}

#[test]
fn exported_text_reproduces_the_solution() {
    let s = run(&Options::default());
    let import = eqapo::parse(&eqapo::write(&s.preset)).unwrap();
    assert!(import.warnings.is_empty());
    assert_eq!(import.preset.filters, s.preset.filters);
}

#[test]
fn invalid_options_are_rejected() {
    let curve = Target::DiffuseField.curve();
    for options in [
        Options {
            bands: 0,
            ..Options::default()
        },
        Options {
            max_gain_db: f64::NAN,
            ..Options::default()
        },
        Options {
            min_q: 5.0,
            max_q: 2.0,
            ..Options::default()
        },
        Options {
            alignment: Alignment::Frequency(0.0),
            ..Options::default()
        },
        Options {
            treble_damping: 2.0,
            ..Options::default()
        },
        Options {
            sample_rate: 0.0,
            ..Options::default()
        },
    ] {
        assert!(solve(&curve, &curve, &options).is_err(), "{options:?}");
    }
}
