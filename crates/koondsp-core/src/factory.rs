// SPDX-License-Identifier: GPL-3.0-or-later
//! Presets that come with the application.
//!
//! They are part of the program and never written to disk. Wherever a profile is named, the
//! [`id`](FactoryPreset::id) of a factory preset may be used instead. It contains a slash, which
//! the name of a user's profile cannot, so the two never conflict.

use std::sync::LazyLock;

use serde::Deserialize;

use crate::{DEFAULT_SAMPLE_RATE, Preset, response::auto_preamp_db};

/// What every id starts with.
const PREFIX: &str = "factory/";
/// Id of the preset that leaves the sound as it is.
pub const FLAT: &str = "factory/flat";

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FactoryPreset {
    /// Stored in settings files, so it must not change.
    pub id: String,
    name: Name,
    /// Its preamp offsets the highest boost of the equalizers exactly.
    pub preset: Preset,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
struct Name {
    en: String,
    tr: String,
}

impl FactoryPreset {
    /// Name to show to the user. Languages without a translation get the English one.
    #[must_use]
    pub fn name(&self, language: &str) -> &str {
        match language {
            "tr" => &self.name.tr,
            _ => &self.name.en,
        }
    }
}

static PRESETS: LazyLock<Vec<FactoryPreset>> = LazyLock::new(|| {
    let mut presets: Vec<FactoryPreset> =
        serde_json::from_str(include_str!("../presets/factory.json"))
            .expect("the factory presets are part of the program");
    for FactoryPreset { preset, .. } in &mut presets {
        preset.preamp_db = auto_preamp_db(&preset.equalizer_filters(), DEFAULT_SAMPLE_RATE);
    }
    presets
});

/// All factory presets, in the order in which they should be shown.
#[must_use]
pub fn presets() -> &'static [FactoryPreset] {
    &PRESETS
}

#[must_use]
pub fn find(id: &str) -> Option<&'static FactoryPreset> {
    PRESETS.iter().find(|p| p.id == id)
}

/// Whether a profile name refers to a factory preset, even to one that this version lacks.
#[must_use]
pub fn is_factory(profile: &str) -> bool {
    profile.starts_with(PREFIX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        bass, crossfeed, engine,
        graphic::MAX_GAIN_DB,
        limiter::{CEILING_DB, db_to_gain},
        response::{chain_response_db, log_grid, peak_gain_db},
        stereo,
    };

    const FS: f64 = DEFAULT_SAMPLE_RATE;

    fn preset(id: &str) -> &'static Preset {
        &find(id).unwrap_or_else(|| panic!("no preset {id}")).preset
    }

    /// Gain of both equalizers in dB, without the preamp.
    fn equalizer_db(id: &str, freq: f64) -> f64 {
        chain_response_db(&preset(id).equalizer_filters(), &[freq], FS)[0]
    }

    #[test]
    fn every_preset_has_a_unique_id_and_unique_names() {
        assert_eq!(presets().len(), 12);
        assert_eq!(presets()[0].id, FLAT);
        for (i, p) in presets().iter().enumerate() {
            assert!(is_factory(&p.id), "{}", p.id);
            assert_eq!(find(&p.id), Some(p));
            for language in ["en", "tr"] {
                let name = p.name(language);
                assert!(!name.is_empty() && name.trim() == name);
                assert!(presets()[..i].iter().all(|q| q.name(language) != name));
            }
            assert_ne!(p.name("en"), p.name("tr"));
            assert_eq!(p.name(""), p.name("en"));
        }
        assert!(find("flat").is_none() && !is_factory("flat"));
    }

    /// Serde ignores unknown fields of presets, so a typing error would go unnoticed.
    #[test]
    fn every_field_of_the_file_is_used() {
        fn check(file: &serde_json::Value, used: &serde_json::Value, path: &str) {
            use serde_json::Value::{Array, Object};
            match (file, used) {
                (Object(file), Object(used)) => {
                    for (key, value) in file {
                        let path = format!("{path}.{key}");
                        let used = used.get(key).unwrap_or_else(|| panic!("unknown: {path}"));
                        check(value, used, &path);
                    }
                }
                (Array(file), Array(used)) => {
                    assert_eq!(file.len(), used.len(), "{path}");
                    for (file, used) in file.iter().zip(used) {
                        check(file, used, path);
                    }
                }
                _ if file.is_number() => assert_eq!(file.as_f64(), used.as_f64(), "{path}"),
                _ => assert_eq!(file, used, "{path}"),
            }
        }
        let file: serde_json::Value =
            serde_json::from_str(include_str!("../presets/factory.json")).unwrap();
        for (entry, p) in file.as_array().unwrap().iter().zip(presets()) {
            let used = serde_json::to_value(&p.preset).unwrap();
            check(&entry["preset"], &used, &p.id);
        }
    }

    #[test]
    fn all_values_are_within_the_limits_of_the_interface() {
        let within = |value: f64, (low, high): (f64, f64)| (low..=high).contains(&value);
        for FactoryPreset { id, preset, .. } in presets() {
            assert!(preset.is_valid(), "{id}");
            assert!(preset.filters.len() <= 20, "{id}");
            for f in &preset.equalizer_filters() {
                assert!(f.enabled && within(f.freq, (20.0, 20_000.0)), "{id} {f:?}");
                assert!(within(f.gain_db, (-12.0, 12.0)), "{id} {f:?}");
                assert!(within(f.q, (0.1, 20.0)), "{id} {f:?}");
                for rate in [44_100.0, 48_000.0, 96_000.0, 192_000.0] {
                    assert!(f.coefficients(rate).is_stable(), "{id} {f:?} {rate}");
                }
            }
            let effects = &preset.effects;
            let graphic = &effects.graphic;
            assert!(graphic.gains.iter().all(|g| g.abs() <= MAX_GAIN_DB), "{id}");
            if graphic.enabled {
                assert_eq!(graphic.gains.len(), graphic.layout.frequencies().len());
            }
            assert!(within(effects.bass.freq, bass::FREQ_RANGE), "{id}");
            assert!(within(effects.bass.gain_db, bass::GAIN_RANGE), "{id}");
            assert!(within(effects.bass.q, bass::Q_RANGE), "{id}");
            assert!(within(effects.stereo.width, stereo::WIDTH_RANGE), "{id}");
            let crossfeed = effects.crossfeed;
            assert!(within(crossfeed.freq, crossfeed::FREQ_RANGE), "{id}");
            assert!(within(crossfeed.feed_db, crossfeed::FEED_RANGE), "{id}");
            // It would need a file that nobody has.
            assert!(!effects.convolver.enabled && effects.convolver.impulse.is_none());
        }
    }

    #[test]
    fn the_preamp_offsets_the_highest_boost_exactly() {
        for FactoryPreset { id, preset, .. } in presets() {
            let filters = preset.equalizer_filters();
            let peak = peak_gain_db(&filters, FS);
            assert!((preset.preamp_db + peak.max(0.0)).abs() < 1e-9, "{id}");
            // Independently of the function that calculated it, on a much finer grid.
            let levels = chain_response_db(&filters, &log_grid(5.0, 23_990.0, 2000), FS);
            let highest = preset.preamp_db + levels.into_iter().fold(f64::MIN, f64::max);
            assert!(highest < 1e-6, "{id}: {highest}");
            assert!(
                preset.preamp_db == 0.0 || highest > -0.01,
                "{id}: {highest}"
            );
            // Preamps are always calculated for 48 kHz. At other rates the curves differ slightly, and
            // the limiter has to catch no more than that.
            for rate in [44_100.0, 96_000.0, 192_000.0] {
                let highest = preset.preamp_db + peak_gain_db(&filters, rate);
                assert!(highest < 0.3, "{id} at {rate}: {highest}");
            }
        }
    }

    /// Amplitude of the output for a sine on both channels, once everything has settled.
    fn output_level(preset: &Preset, freq: f64, level: f64) -> f64 {
        let (mut controls, mut engine) = engine::create();
        controls.set(preset, true);
        let (mut time, mut peak) = (0.0, 0.0f64);
        for block in 0..100 {
            let sine = |i: usize| {
                let phase = (time + i as f64) * freq / FS;
                [(level * (std::f64::consts::TAU * phase).sin()) as f32; 2]
            };
            engine.process(FS, 480, sine, |_, [l, r]| {
                if block >= 50 {
                    peak = peak.max(l.abs().max(r.abs()).into());
                }
            });
            time += 480.0;
        }
        peak
    }

    #[test]
    fn full_scale_sound_never_clips_in_the_engine() {
        let ceiling = db_to_gain(CEILING_DB);
        for FactoryPreset { id, preset, .. } in presets() {
            // Not divisors of the sample rate, so that the samples also hit the crests.
            for freq in [41.0, 63.0, 101.0, 997.0, 2999.0, 9973.0] {
                let peak = output_level(preset, freq, 1.0);
                assert!(peak <= ceiling, "{id} at {freq}: {peak}");
                // Sound that a decibel of room is left for does not need the limiter at all,
                // unless the dynamic bass boost adds to it.
                if !preset.effects.bass.enabled && !preset.effects.crossfeed.enabled {
                    let expected = preset.preamp_db + equalizer_db(id, freq) - 1.0;
                    let actual = 20.0 * output_level(preset, freq, db_to_gain(-1.0)).log10();
                    assert!((actual - expected).abs() < 0.05, "{id} {freq}: {actual}");
                }
            }
        }
    }

    #[test]
    fn flat_changes_nothing() {
        assert_eq!(preset(FLAT).preamp_db, 0.0);
        assert!(preset(FLAT).effects.is_default());
        for freq in [20.0, 1000.0, 15_000.0] {
            assert_eq!(equalizer_db(FLAT, freq), 0.0);
        }
    }

    #[test]
    fn presets_do_what_their_names_promise() {
        // Compared with the level at 1 kHz
        let at = |id: &str, freq: f64| equalizer_db(id, freq) - equalizer_db(id, 1000.0);
        assert!(at("factory/v-shape", 40.0) > 4.0 && at("factory/v-shape", 14_000.0) > 3.5);
        assert!((at("factory/bass-boost", 30.0) - 5.0).abs() < 0.3);
        assert!(preset("factory/bass-boost").effects.bass.enabled);
        for freq in [35.0, 50.0, 80.0] {
            assert!(at("factory/sub-bass-phonk", freq) > 2.5, "{freq}");
        }
        assert!(at("factory/sub-bass-phonk", 150.0) < 0.0);
        assert!(at("factory/vocal", 2500.0) > 2.0 && at("factory/vocal", 40.0) < -10.0);
        let fps = preset("factory/fps");
        assert!(at("factory/fps", 35.0) < -10.0 && !fps.effects.crossfeed.enabled);
        for freq in [2000.0, 4000.0, 6000.0] {
            assert!(at("factory/fps", freq) > 1.5, "{freq}");
        }
        let stage = &preset("factory/speaker-stage").effects;
        assert!(stage.crossfeed.enabled && stage.stereo.enabled);
        assert_eq!(stage.stereo.width, 1.15);
        let crossfeed = (stage.crossfeed.freq, stage.crossfeed.feed_db);
        let named = crossfeed::Settings::PRESETS.map(|p| (p.freq, p.feed_db));
        assert!(named.contains(&crossfeed));
        assert_eq!(preset("factory/concert-hall").effects.stereo.width, 1.35);
        assert!(at("factory/acoustic-jazz", 250.0) > 1.0);
        assert!(at("factory/acoustic-jazz", 16_000.0) > 2.0);
        assert!(at("factory/rock-metal", 63.0) > 3.5 && at("factory/rock-metal", 300.0) < -1.0);
        assert!(at("factory/electronic", 40.0) > 5.0 && at("factory/electronic", 16_000.0) > 4.0);
        assert!(at("factory/late-night", 40.0) > 3.5 && at("factory/late-night", 14_000.0) > 2.0);
    }
}
