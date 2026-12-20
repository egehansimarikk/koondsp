// SPDX-License-Identifier: GPL-3.0-or-later
//! Sound modes: a ten-band equalizer together with bass enhancement, surround, crystalizer and
//! smart volume, each between 0 and 100 %.
//!
//! The modes themselves are data, with separate values for speakers and headphones. A preset only
//! names one and lists the amounts that the user has changed. Everything else follows the output
//! in use.

use std::sync::LazyLock;

use serde::{Deserialize, Serialize};

use crate::{
    bass::{self, BassBoost},
    biquad::{BUTTERWORTH_Q, Biquad, Filter, FilterKind},
    compressor::{self, Compressor, Detector},
    limiter::db_to_gain,
    stereo,
};

/// Name of the mode without any effect.
pub const OFF: &str = "EffectsOff";
const BANDS: usize = 10;
/// Width of one octave.
const BAND_Q: f64 = 1.41;

/// What the sound is heard through.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputKind {
    #[default]
    Speaker,
    Headphone,
}

#[derive(Debug, Deserialize)]
struct File {
    sound_modes: Vec<Mode>,
}

#[derive(Debug, Deserialize)]
pub struct Mode {
    /// Stored in settings files, so it must not change.
    pub name: String,
    short: String,
    /// Missing if it is the same, as with the titles of games.
    short_tr: Option<String>,
    outputs: Outputs,
}

#[derive(Debug, Deserialize)]
struct Outputs {
    speaker: Tuning,
    headphone: Tuning,
}

/// Values of a mode for one kind of output.
#[derive(Debug, Deserialize)]
pub struct Tuning {
    pub surround: Effect,
    pub crystalizer: Effect,
    pub bass: Bass,
    pub smart_volume: Effect,
    /// Part of the data, but not processed.
    pub dialog_plus: Effect,
    pub graphic_eq: Equalizer,
}

#[derive(Debug, Deserialize)]
pub struct Effect {
    pub enable: bool,
    pub level: f64,
}

#[derive(Debug, Deserialize)]
pub struct Bass {
    pub enable: bool,
    pub level_pct: f64,
    pub crossover_hz: f64,
}

#[derive(Debug, Deserialize)]
pub struct Equalizer {
    pub enable: bool,
    pub preamp_db: f64,
    /// Frequency in Hz and gain in dB
    pub bands: [(f64, f64); BANDS],
}

impl Effect {
    fn amount(&self) -> f64 {
        if self.enable { self.level } else { 0.0 }
    }
}

impl Mode {
    /// Name to show to the user. Languages without a translation get the English one.
    #[must_use]
    pub fn label(&self, language: &str) -> &str {
        match (language, &self.short_tr) {
            ("tr", Some(name)) => name,
            _ => &self.short,
        }
    }

    #[must_use]
    pub const fn tuning(&self, output: OutputKind) -> &Tuning {
        match output {
            OutputKind::Speaker => &self.outputs.speaker,
            OutputKind::Headphone => &self.outputs.headphone,
        }
    }
}

const JSON: &str = include_str!("../../../assets/presets/studio_modes.json");

static MODES: LazyLock<Vec<Mode>> = LazyLock::new(|| {
    let file: File = serde_json::from_str(JSON).expect("the modes are part of the program");
    file.sound_modes
});

/// All modes, in the order in which they should be shown.
#[must_use]
pub fn modes() -> &'static [Mode] {
    &MODES
}

/// Share of each effect, between 0 and 1.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Amounts {
    pub surround: f64,
    pub crystalizer: f64,
    pub bass: f64,
    pub smart_volume: f64,
}

/// The mode of a preset. Amounts that are not set follow the mode and the output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub surround: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crystalizer: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bass: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub smart_volume: Option<f64>,
}

impl Default for Settings {
    fn default() -> Self {
        Self::new(OFF)
    }
}

impl Settings {
    /// A mode as it comes.
    #[must_use]
    pub fn new(mode: &str) -> Self {
        Self {
            mode: mode.to_owned(),
            surround: None,
            crystalizer: None,
            bass: None,
            smart_volume: None,
        }
    }

    /// The tuning in use. `None` for a mode that this version lacks.
    fn tuning(&self, output: OutputKind) -> Option<&'static Tuning> {
        let mode = MODES.iter().find(|m| m.name == self.mode)?;
        Some(mode.tuning(output))
    }

    #[must_use]
    pub fn amounts(&self, output: OutputKind) -> Amounts {
        let defaults = self
            .tuning(output)
            .map_or_else(Amounts::default, |t| Amounts {
                surround: t.surround.amount(),
                crystalizer: t.crystalizer.amount(),
                bass: if t.bass.enable {
                    t.bass.level_pct / 100.0
                } else {
                    0.0
                },
                smart_volume: t.smart_volume.amount(),
            });
        let amount = |own: Option<f64>, default: f64| own.unwrap_or(default).clamp(0.0, 1.0);
        Amounts {
            surround: amount(self.surround, defaults.surround),
            crystalizer: amount(self.crystalizer, defaults.crystalizer),
            bass: amount(self.bass, defaults.bass),
            smart_volume: amount(self.smart_volume, defaults.smart_volume),
        }
    }

    pub(crate) fn is_valid(&self) -> bool {
        [
            self.surround,
            self.crystalizer,
            self.bass,
            self.smart_volume,
        ]
        .iter()
        .flatten()
        .all(|x| x.is_finite())
    }

    /// What has to be calculated for this output. `None` if the sound stays as it is.
    pub(crate) fn resolve(&self, output: OutputKind) -> Option<Sound> {
        let tuning = self.tuning(output);
        let equalizer = tuning.map(|t| &t.graphic_eq).filter(|e| e.enable);
        let flat = Filter::new(FilterKind::Peaking, 1000.0, 0.0, BAND_Q);
        let sound = Sound {
            preamp_db: equalizer.map_or(0.0, |e| e.preamp_db),
            bands: equalizer.map_or([flat; BANDS], |e| {
                e.bands
                    .map(|(freq, gain)| Filter::new(FilterKind::Peaking, freq, gain, BAND_Q))
            }),
            amounts: self.amounts(output),
            crossover: tuning.map_or(80.0, |t| t.bass.crossover_hz),
        };
        let is_silent = sound.preamp_db == 0.0
            && sound.bands.iter().all(|b| b.gain_db == 0.0)
            && sound.amounts == Amounts::default();
        (!is_silent).then_some(sound)
    }
}

/// A mode with all its values. Cloning it does not allocate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Sound {
    preamp_db: f64,
    bands: [Filter; BANDS],
    amounts: Amounts,
    crossover: f64,
}

impl Sound {
    /// The linear part of the bass enhancement.
    fn bass(&self) -> bass::Settings {
        const GAIN_DB: f64 = 9.0;
        bass::Settings {
            enabled: true,
            freq: self.crossover,
            gain_db: GAIN_DB * self.amounts.bass,
            q: BUTTERWORTH_Q,
        }
    }

    /// Compresses gently around -18 dBFS, a usual level of music: louder sound becomes quieter
    /// and quieter sound louder.
    fn smart_volume(&self) -> compressor::Settings {
        const THRESHOLD_DB: f64 = -36.0;
        const UNCHANGED_DB: f64 = -18.0;
        let ratio = 1.0 + 2.0 * self.amounts.smart_volume;
        compressor::Settings {
            enabled: true,
            detector: Detector::Rms,
            threshold_db: THRESHOLD_DB,
            ratio,
            attack_ms: 20.0,
            release_ms: 400.0,
            knee_db: 12.0,
            makeup_db: (UNCHANGED_DB - THRESHOLD_DB) * (1.0 - 1.0 / ratio),
        }
    }
}

/// Adds harmonics of the deep bass, from which the ear infers tones that small speakers cannot
/// play.
#[derive(Debug, Clone, Copy)]
struct Harmonics {
    low: [Biquad; 2],
    /// Removes the offset that even harmonics come with.
    high: [Biquad; 2],
    amount: f64,
}

impl Harmonics {
    const DRIVE: f64 = 2.0;
    /// Moves the working point of the curve, which adds even harmonics to the odd ones.
    const BIAS: f64 = 0.4;
    const LEVEL: f64 = 0.5;

    fn new(crossover: f64, amount: f64, sample_rate: f64) -> Self {
        let filter = |kind| {
            let filter = Filter::new(kind, crossover, 0.0, BUTTERWORTH_Q);
            [Biquad::new(filter.coefficients(sample_rate)); 2]
        };
        Self {
            low: filter(FilterKind::LowPass),
            high: filter(FilterKind::HighPass),
            amount: amount * Self::LEVEL / Self::DRIVE,
        }
    }

    #[inline]
    fn process(&mut self, frame: [f64; 2]) -> [f64; 2] {
        let rest = Self::BIAS.tanh();
        let slope = 1.0 - rest * rest;
        [0, 1].map(|i| {
            let driven = self.low[i].process(frame[i]) * Self::DRIVE;
            // Only what the soft clipping changes. Quiet bass stays clean.
            let added = (driven + Self::BIAS).tanh() - rest - slope * driven;
            self.high[i].process(added) * self.amount
        })
    }
}

/// Brightens the upper range, above all where a sound sets in.
#[derive(Debug, Clone, Copy)]
struct Crystalizer {
    shelves: [Biquad; 2],
    amount: f64,
    fast: f64,
    slow: f64,
    /// Mean level of the added treble over a short and a long time.
    levels: [f64; 2],
}

impl Crystalizer {
    const FREQ: f64 = 4000.0;
    const GAIN_DB: f64 = 6.0;
    /// Share of the boost that steady treble receives as well.
    const STEADY: f64 = 0.4;
    const FAST_SECONDS: f64 = 0.003;
    const SLOW_SECONDS: f64 = 0.08;

    fn new(amount: f64, sample_rate: f64) -> Self {
        let shelf = Filter::new(
            FilterKind::HighShelf,
            Self::FREQ,
            Self::GAIN_DB,
            BUTTERWORTH_Q,
        );
        let speed = |seconds: f64| 1.0 - (-1.0 / (sample_rate * seconds)).exp();
        Self {
            shelves: [Biquad::new(shelf.coefficients(sample_rate)); 2],
            amount,
            fast: speed(Self::FAST_SECONDS),
            slow: speed(Self::SLOW_SECONDS),
            levels: [0.0; 2],
        }
    }

    #[inline]
    fn process(&mut self, frame: [f64; 2]) -> [f64; 2] {
        let extra = [0, 1].map(|i| self.shelves[i].process(frame[i]) - frame[i]);
        let level = extra[0].abs().max(extra[1].abs());
        let [fast, slow] = &mut self.levels;
        *fast += (level - *fast) * self.fast;
        *slow += (level - *slow) * self.slow;
        let onset = if *slow > 1e-9 {
            (*fast / *slow - 1.0).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let share = self.amount * (Self::STEADY + (1.0 - Self::STEADY) * onset);
        [frame[0] + extra[0] * share, frame[1] + extra[1] * share]
    }
}

/// A running mode for one stereo stream.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Studio {
    sound: Sound,
    preamp: f64,
    bands: [[Biquad; 2]; BANDS],
    bass: Option<(BassBoost, Harmonics)>,
    width: f64,
    crystalizer: Option<Crystalizer>,
    volume: Option<Compressor>,
}

impl Studio {
    pub(crate) fn new(sound: &Sound, sample_rate: f64) -> Self {
        let amounts = &sound.amounts;
        let is_on = |amount: f64| amount > 0.0;
        Self {
            sound: *sound,
            preamp: db_to_gain(sound.preamp_db),
            bands: sound
                .bands
                .map(|b| [Biquad::new(b.coefficients(sample_rate)); 2]),
            bass: is_on(amounts.bass).then(|| {
                (
                    BassBoost::new(&sound.bass(), sample_rate),
                    Harmonics::new(sound.crossover, amounts.bass, sample_rate),
                )
            }),
            width: 1.0 + amounts.surround * (stereo::WIDTH_RANGE.1 - 1.0),
            crystalizer: is_on(amounts.crystalizer)
                .then(|| Crystalizer::new(amounts.crystalizer, sample_rate)),
            volume: is_on(amounts.smart_volume)
                .then(|| Compressor::new(&sound.smart_volume(), sample_rate)),
        }
    }

    /// Takes over the filter memory, so that the output continues close to where the other one
    /// was.
    pub(crate) fn continue_from(&mut self, other: &Self, sample_rate: f64) {
        self.bands = other.bands;
        for (sections, filter) in self.bands.iter_mut().zip(&self.sound.bands) {
            for section in sections {
                section.set_coefficients(filter.coefficients(sample_rate));
            }
        }
        if let (Some((bass, harmonics)), Some((old_bass, old_harmonics))) =
            (&mut self.bass, &other.bass)
        {
            bass.continue_from(old_bass, sample_rate, &self.sound.bass());
            // The same filters in every mode, unless the data should ever disagree.
            if self.sound.crossover == other.sound.crossover {
                harmonics.low = old_harmonics.low;
                harmonics.high = old_harmonics.high;
            }
        }
        if let (Some(new), Some(old)) = (&mut self.crystalizer, &other.crystalizer) {
            new.shelves = old.shelves;
            new.levels = old.levels;
        }
        if let (Some(new), Some(old)) = (&mut self.volume, &other.volume) {
            new.continue_from(old);
        }
    }

    #[inline]
    pub(crate) fn process(&mut self, frame: [f64; 2]) -> [f64; 2] {
        let [mut left, mut right] = frame.map(|x| x * self.preamp);
        for [l, r] in &mut self.bands {
            left = l.process(left);
            right = r.process(right);
        }
        let mut frame = [left, right];
        if let Some((bass, harmonics)) = &mut self.bass {
            let added = harmonics.process(frame);
            let [l, r] = bass.process(frame);
            frame = [l + added[0], r + added[1]];
        }
        frame = stereo::widen(frame, self.width);
        if let Some(crystalizer) = &mut self.crystalizer {
            frame = crystalizer.process(frame);
        }
        match &mut self.volume {
            Some(volume) => volume.process(frame),
            None => frame,
        }
    }

    pub(crate) fn flush_denormals(&mut self) {
        for section in self.bands.iter_mut().flatten() {
            section.flush_denormals();
        }
        if let Some((bass, harmonics)) = &mut self.bass {
            bass.flush_denormals();
            for section in harmonics.low.iter_mut().chain(&mut harmonics.high) {
                section.flush_denormals();
            }
        }
        if let Some(crystalizer) = &mut self.crystalizer {
            for shelf in &mut crystalizer.shelves {
                shelf.flush_denormals();
            }
            for level in &mut crystalizer.levels {
                if *level < 1e-30 {
                    *level = 0.0;
                }
            }
        }
        if let Some(volume) = &mut self.volume {
            volume.flush_denormals();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::response::chain_response_db;
    use std::f64::consts::PI;

    const FS: f64 = 48_000.0;
    const KINDS: [OutputKind; 2] = [OutputKind::Speaker, OutputKind::Headphone];

    fn gains(mode: &str, output: OutputKind) -> Vec<f64> {
        let mode = modes().iter().find(|m| m.name == mode).unwrap();
        let bands = mode.tuning(output).graphic_eq.bands;
        bands.iter().map(|b| b.1).collect()
    }

    /// A mode without equalizer, with only these amounts.
    fn only(amounts: Amounts) -> Settings {
        Settings {
            surround: Some(amounts.surround),
            crystalizer: Some(amounts.crystalizer),
            bass: Some(amounts.bass),
            smart_volume: Some(amounts.smart_volume),
            ..Settings::default()
        }
    }

    fn running(settings: &Settings) -> Studio {
        Studio::new(&settings.resolve(OutputKind::Speaker).unwrap(), FS)
    }

    /// Plays a tone in both channels and returns the left one once it has settled.
    fn play(studio: &mut Studio, freq: f64, level: f64) -> Vec<f64> {
        (0..96_000)
            .map(|i| {
                let x = level * (2.0 * PI * freq * f64::from(i) / FS).sin();
                studio.process([x; 2])[0]
            })
            .skip(48_000)
            .collect()
    }

    /// Amplitude of one frequency.
    fn amplitude(samples: &[f64], freq: f64) -> f64 {
        let (mut re, mut im) = (0.0, 0.0);
        for (i, x) in samples.iter().enumerate() {
            let phase = 2.0 * PI * freq * i as f64 / FS;
            re += x * phase.cos();
            im += x * phase.sin();
        }
        2.0 * re.hypot(im) / samples.len() as f64
    }

    #[test]
    fn the_data_is_complete_and_usable() {
        let names: Vec<&str> = modes().iter().map(|m| m.label("en")).collect();
        assert_eq!(
            names,
            [
                "Effects Off",
                "Gaming",
                "Music",
                "Movies",
                "FPS",
                "Counter-Strike",
                "Scout Mode",
                "Call of Duty",
                "PUBG",
                "Overwatch 2",
                "DOTA 2",
                "Arena of Valor"
            ]
        );
        assert_eq!(modes()[0].name, OFF);
        for mode in modes() {
            assert!(!mode.label("tr").is_empty());
            for output in KINDS {
                let tuning = mode.tuning(output);
                let bands = tuning.graphic_eq.bands.map(|b| b.0);
                assert_eq!(
                    bands,
                    [
                        31.0, 62.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16_000.0
                    ]
                );
                let levels = [&tuning.surround, &tuning.crystalizer, &tuning.smart_volume];
                assert!(levels.iter().all(|e| (0.0..=1.0).contains(&e.level)));
                assert!((0.0..=100.0).contains(&tuning.bass.level_pct));
                assert_eq!(tuning.bass.crossover_hz, 80.0);
            }
        }
    }

    #[test]
    fn the_data_avoids_the_trademarks_of_others() {
        let json = JSON.to_lowercase();
        for word in [
            "soundblaster",
            "sound blaster",
            "sbstudio",
            "sb studio",
            "sbx",
            "creative",
        ] {
            assert!(!json.contains(word), "{word}");
        }
    }

    #[test]
    fn scout_mode_has_its_curve_on_every_output() {
        let curve = [2.0, 3.0, 3.0, -2.0, -2.0, 0.0, 3.0, 4.0, 3.0, 2.0];
        for output in KINDS {
            assert_eq!(gains("ScoutMode", output), curve);
            let amounts = Settings::new("ScoutMode").amounts(output);
            assert_eq!(amounts, Amounts::default());
            assert!(Settings::new("ScoutMode").resolve(output).is_some());
        }
    }

    #[test]
    fn amounts_follow_the_output_until_they_are_changed() {
        let mut fps = Settings::new("FPS");
        let amounts = fps.amounts(OutputKind::Speaker);
        assert_eq!((amounts.surround, amounts.crystalizer), (0.55, 0.4));
        let amounts = fps.amounts(OutputKind::Headphone);
        assert_eq!((amounts.surround, amounts.crystalizer), (0.25, 0.0));
        fps.surround = Some(0.9);
        for output in KINDS {
            assert_eq!(fps.amounts(output).surround, 0.9);
        }
        assert_eq!(
            Settings::new("Music").amounts(OutputKind::Speaker).bass,
            0.4
        );
    }

    #[test]
    fn without_a_mode_nothing_is_processed() {
        for output in KINDS {
            assert_eq!(Settings::default().resolve(output), None);
            assert_eq!(Settings::new("of the future").resolve(output), None);
        }
    }

    #[test]
    fn the_equalizer_has_the_calculated_response() {
        let scout = Settings::new("ScoutMode");
        let bands = scout.resolve(OutputKind::Speaker).unwrap().bands;
        for freq in [62.0, 500.0, 4000.0] {
            let output = play(&mut running(&scout), freq, 0.1);
            let measured = 20.0 * (amplitude(&output, freq) / 0.1).log10();
            let expected = chain_response_db(&bands, &[freq], FS)[0];
            assert!((measured - expected).abs() < 0.05, "{measured} {expected}");
        }
    }

    #[test]
    fn bass_gets_louder_and_gains_harmonics_with_the_amount() {
        let mut last = (0.0, 0.0);
        for bass in [0.1, 0.5, 1.0] {
            let settings = only(Amounts {
                bass,
                ..Amounts::default()
            });
            let output = play(&mut running(&settings), 50.0, 0.3);
            let louder = amplitude(&output, 50.0) / 0.3;
            let harmonics = amplitude(&output, 100.0) + amplitude(&output, 150.0);
            assert!(
                louder > last.0 && harmonics > last.1,
                "{louder} {harmonics}"
            );
            assert!(harmonics < 0.1 * louder, "must stay subtle: {harmonics}");
            // No offset
            let mean = output.iter().sum::<f64>() / output.len() as f64;
            assert!(mean.abs() < 1e-3, "{mean}");
            last = (louder, harmonics);
            // The rest of the music stays as it is.
            let output = play(&mut running(&settings), 2000.0, 0.3);
            assert!((amplitude(&output, 2000.0) / 0.3 - 1.0).abs() < 0.01);
        }
        assert!(last.0 > 2.0, "{last:?}");
    }

    #[test]
    fn surround_only_changes_the_sides() {
        let mut studio = running(&only(Amounts {
            surround: 0.5,
            ..Amounts::default()
        }));
        let mut last = [0.0; 2];
        for _ in 0..10 {
            last = studio.process([0.3, 0.1]);
        }
        assert!((last[0] - 0.35).abs() < 1e-9 && (last[1] - 0.05).abs() < 1e-9);
        assert!((studio.process([0.2; 2])[0] - 0.2).abs() < 1e-9);
    }

    #[test]
    fn crystalizer_lifts_treble_most_at_its_onset() {
        let mut studio = running(&only(Amounts {
            crystalizer: 1.0,
            ..Amounts::default()
        }));
        let mut onset = 0.0f64;
        let mut steady = 0.0f64;
        for i in 0..96_000 {
            let x = 0.1 * (2.0 * PI * 10_000.0 * f64::from(i) / FS).sin();
            let level = studio.process([x; 2])[0].abs();
            if i < 960 {
                onset = onset.max(level);
            } else if i > 48_000 {
                steady = steady.max(level);
            }
        }
        assert!(steady > 0.115 && steady < 0.16, "{steady}");
        assert!(onset > 1.15 * steady && onset < 0.21, "{onset}");
        let output = play(&mut studio, 200.0, 0.1);
        assert!((amplitude(&output, 200.0) / 0.1 - 1.0).abs() < 0.01);
    }

    #[test]
    fn smart_volume_brings_levels_closer_together() {
        let change = |amount, level_db: f64| {
            let mut studio = running(&only(Amounts {
                smart_volume: amount,
                ..Amounts::default()
            }));
            // The detector sees the mean level, 3 dB below the peak.
            let level = db_to_gain(level_db + 3.0);
            let output = play(&mut studio, 1000.0, level);
            20.0 * (amplitude(&output, 1000.0) / level).log10()
        };
        for amount in [0.2, 0.74, 1.0] {
            assert!(change(amount, -18.0).abs() < 0.3);
            assert!(change(amount, -45.0) > 2.0 * amount);
            assert!(change(amount, -6.0) < -2.0 * amount);
        }
        assert!(change(1.0, -45.0) > change(0.2, -45.0));
    }

    #[test]
    fn settings_files_only_contain_what_was_changed() {
        let settings = Settings {
            bass: Some(0.5),
            ..Settings::new("Music")
        };
        let json = serde_json::to_string(&settings).unwrap();
        assert_eq!(json, r#"{"mode":"Music","bass":0.5}"#);
        assert_eq!(serde_json::from_str::<Settings>(&json).unwrap(), settings);
        assert_eq!(
            serde_json::from_str::<Settings>("{}").unwrap(),
            Settings::default()
        );
    }
}
