// SPDX-License-Identifier: GPL-3.0-or-later
//! Plays sound through the scripts that come with the application.

use std::{collections::BTreeMap, f64::consts::TAU, sync::Arc};

use koondsp_liveprog::{Machine, Program, builtin};

const FS: f64 = 48_000.0;

fn load(name: &str, rate: f64, values: &[(&str, f64)]) -> Machine {
    let script = builtin::find(&format!("builtin/{name}")).unwrap();
    let program = Program::compile(script.source).unwrap_or_else(|e| panic!("{name}: {e}"));
    let params = &program.metadata().params;
    for (param, _) in values {
        assert!(params.iter().any(|p| p.name == *param), "{name}: {param}");
    }
    let values = values.iter().map(|(k, v)| ((*k).to_owned(), *v));
    let values = program.values(&values.collect());
    Machine::new(Arc::new(program), rate, &values).unwrap()
}

/// Output for a second of sound after a second of settling.
fn play(machine: &mut Machine, input: impl Fn(f64) -> [f64; 2]) -> Vec<[f64; 2]> {
    let output = (0..96_000).map(|i| machine.process(input(f64::from(i) / FS)));
    let output: Vec<_> = output.collect();
    assert_eq!(machine.failure(), None);
    output[48_000..].to_vec()
}

fn sine(freq: f64, time: f64) -> f64 {
    (TAU * freq * time).sin()
}

/// Amplitude of one frequency.
fn amplitude(samples: impl Iterator<Item = f64>, freq: f64) -> f64 {
    let (mut re, mut im, mut count) = (0.0, 0.0, 0.0);
    for (i, x) in samples.enumerate() {
        let (sin, cos) = (TAU * freq * i as f64 / FS).sin_cos();
        re += x * cos;
        im += x * sin;
        count += 1.0;
    }
    2.0 * f64::hypot(re, im) / count
}

fn left(frames: &[[f64; 2]]) -> impl Iterator<Item = f64> + '_ {
    frames.iter().map(|f| f[0])
}

#[test]
fn every_script_is_described_in_both_languages() {
    assert_eq!(builtin::scripts().len(), 6);
    for script in builtin::scripts() {
        assert!(builtin::is_builtin(script.id));
        let program = Program::compile(script.source).unwrap_or_else(|e| panic!("{e}"));
        assert!(program.has_slider_section(), "{}", script.name());
        let metadata = program.metadata();
        let texts = metadata.params.iter().map(|p| &p.label);
        for text in texts.chain([&metadata.description]) {
            assert!(!text.get("en").is_empty(), "{}", script.name());
            assert_ne!(text.get("en"), text.get("tr"), "{}", script.name());
        }
    }
    assert!(builtin::find("hadamVerb").is_none());
}

#[test]
fn extreme_parameters_are_harmless_at_every_rate() {
    for script in builtin::scripts() {
        let program = Arc::new(Program::compile(script.source).unwrap());
        let params = &program.metadata().params;
        let all = |pick: fn(&koondsp_liveprog::Param) -> f64| -> BTreeMap<String, f64> {
            params.iter().map(|p| (p.name.clone(), pick(p))).collect()
        };
        for rate in [44_100.0, 48_000.0, 192_000.0, 384_000.0] {
            let values = program.defaults();
            let mut machine = Machine::new(Arc::clone(&program), rate, &values).unwrap();
            for values in [all(|p| p.min), all(|p| p.max), all(|p| p.default)] {
                machine.set_values(&program.values(&values));
                for i in 0..30_000 {
                    let noise = f64::from(i * 7919 % 1009) / 504.5 - 1.0;
                    for y in machine.process([noise, -0.3 * noise]) {
                        assert!(y.abs() < 40.0, "{} at {rate}: {y}", script.name());
                    }
                }
                assert_eq!(machine.failure(), None, "{} at {rate}", script.name());
            }
        }
    }
}

#[test]
fn hadam_verb_decays_in_the_chosen_time() {
    let values = [("mix", 100.0), ("decay", 1.0), ("damping", 0.0)];
    let mut machine = load("hadamVerb", FS, &values);
    // Lets the mix arrive at its value.
    for _ in 0..48_000 {
        machine.process([0.0; 2]);
    }
    let impulse = (0..72_000).map(|i| machine.process([f64::from(u8::from(i == 0)), 0.0]));
    let output: Vec<_> = impulse.collect();
    let energy = |from: usize| -> f64 {
        let part = &output[from..from + 9600];
        part.iter().map(|[l, r]| l * l + r * r).sum()
    };
    let drop = 10.0 * (energy(12_000) / energy(36_000)).log10();
    assert!((drop - 30.0).abs() < 3.0, "{drop}");
    assert_eq!(machine.failure(), None);
}

#[test]
fn autopeakfilter_finds_the_strongest_frequency() {
    for (freq, gain) in [(440.0, 6.0), (2500.0, -9.0)] {
        let mut machine = load("autopeakfilter", FS, &[("gain", gain)]);
        let output = play(&mut machine, |t| [0.2 * sine(freq, t); 2]);
        let change = 20.0 * (amplitude(left(&output), freq) / 0.2).log10();
        assert!((change - gain).abs() < 0.5, "{freq}: {change}");
        // Quiet sound is left alone.
        let output = play(&mut machine, |t| [0.001 * sine(freq, t); 2]);
        let change = 20.0 * (amplitude(left(&output), freq) / 0.001).log10();
        assert!(change.abs() < 0.1, "{freq}: {change}");
    }
}

#[test]
fn dc_remove_keeps_everything_but_the_offset() {
    let mut machine = load("dc_remove", FS, &[]);
    let output = play(&mut machine, |t| [0.3 + 0.2 * sine(100.0, t), -0.3]);
    let mean = left(&output).sum::<f64>() / output.len() as f64;
    assert!(mean.abs() < 1e-4 && output.iter().all(|f| f[1].abs() < 1e-4));
    assert!((amplitude(left(&output), 100.0) - 0.2).abs() < 1e-3);
}

#[test]
fn phaseshifter_moves_notches_through_the_sound() {
    let values = [("rate", 1.0), ("depth", 100.0), ("feedback", 0.0)];
    let mut machine = load("phaseshifter", FS, &values);
    let output = play(&mut machine, |t| [0.5 * sine(700.0, t); 2]);
    let peaks: Vec<f64> = output
        .chunks(480)
        .map(|c| left(c).fold(0.0f64, |p, x| p.max(x.abs())))
        .collect();
    let highest = peaks.iter().copied().fold(0.0, f64::max);
    let lowest = peaks.iter().copied().fold(1.0, f64::min);
    assert!(highest > 0.49 && lowest < 0.1, "{lowest} {highest}");
    assert!(output.iter().any(|[l, r]| (l - r).abs() > 0.1));
}

#[test]
fn stereowide_keeps_the_sum_and_adds_harmonics_at_the_sides() {
    let values = [("width", 200.0), ("harmonics", 100.0)];
    let mut machine = load("stereowide", FS, &values);
    let output = play(&mut machine, |t| {
        [
            0.2 * sine(440.0, t) + 0.3 * sine(1000.0, t),
            0.2 * sine(440.0, t) - 0.3 * sine(1000.0, t),
        ]
    });
    let mid = || output.iter().map(|[l, r]| (l + r) / 2.0);
    let side = || output.iter().map(|[l, r]| (l - r) / 2.0);
    assert!((amplitude(mid(), 440.0) - 0.2).abs() < 1e-6);
    assert!(amplitude(mid(), 1000.0) < 1e-9 && amplitude(mid(), 3000.0) < 1e-9);
    assert!(amplitude(side(), 1000.0) > 0.55);
    assert!(amplitude(side(), 3000.0) > 0.01);
}

#[test]
fn vocal_center_cut_removes_only_voices_in_the_centre() {
    let mut machine = load("vocal_center_cut", FS, &[("amount", 100.0)]);
    let mut level = |freq: f64, right: f64| {
        let output = play(&mut machine, |t| {
            [0.5 * sine(freq, t), 0.5 * right * sine(freq, t)]
        });
        20.0 * (amplitude(left(&output), freq) / 0.5).log10()
    };
    assert!(level(1200.0, 1.0) < -25.0);
    assert!(level(40.0, 1.0).abs() < 0.5);
    assert!(level(15_000.0, 1.0).abs() < 1.0);
    assert!(level(1200.0, -1.0).abs() < 1e-6);
}

#[test]
fn the_example_in_the_readme_works() {
    let readme = include_str!("../../../README.md");
    let start = readme.find("desc: Stereo balance").unwrap();
    let source = readme[start..].split("```").next().unwrap();
    let program = Arc::new(Program::compile(source).unwrap_or_else(|e| panic!("{e}")));
    let label = &program.metadata().params[0].label;
    assert_eq!(
        (label.get("en"), label.get("tr")),
        ("Balance (%)", "Denge (%)")
    );
    let mut machine = Machine::new(Arc::clone(&program), FS, &program.defaults()).unwrap();
    assert_eq!(machine.process([0.5, 0.5]), [0.5, 0.5]);
    let values = [("balance".to_owned(), 100.0)].into();
    machine.set_values(&program.values(&values));
    let output = play(&mut machine, |_| [0.5, 0.5]);
    assert!(output[0][0].abs() < 1e-6 && (output[0][1] - 0.5).abs() < 1e-6);
}
