// SPDX-License-Identifier: GPL-3.0-or-later
//! Turns the description of a sound into what the engine needs: prepares impulse responses,
//! scripts and the calibration at the right sample rate and keeps them for as long as they fit.
//!
//! This is the control side of one engine, for whoever hosts it. It takes its time and allocates,
//! so it must never run on the audio thread.

use std::sync::Arc;

use koondsp_liveprog::{Error as ScriptError, ErrorKind, Metadata, Program, Values};

use crate::{
    DEFAULT_SAMPLE_RATE, calibration,
    convolver::Kernel,
    effects,
    engine::{self, Controls, Engine, Peaks},
    impulse::Impulse,
    preset::Preset,
    script::Instance,
    studio::OutputKind,
};

/// Where impulse responses and scripts come from.
pub trait Library {
    /// `None` if there is none of this name, or if it cannot be used.
    fn impulse(&self, name: &str) -> Option<Impulse>;
    /// Source text of a script, which may be a built-in one.
    fn script(&self, name: &str) -> Option<String>;
}

/// Everything that decides what is to be heard.
#[derive(Debug, Clone, Copy)]
pub struct Sound<'a> {
    pub preset: &'a Preset,
    pub enabled: bool,
    /// Whether the original plays instead, for comparison.
    pub compare: bool,
    pub output: OutputKind,
    /// Whether the output gets the calibration of the speakers.
    pub is_calibrated: bool,
}

/// What is known about the script in use.
#[derive(Debug, Clone, PartialEq)]
pub struct ScriptStatus {
    /// Missing if the script could not be compiled.
    pub metadata: Option<Metadata>,
    /// Why the script does not play, if it should.
    pub error: Option<ScriptError>,
}

/// The impulse response of the current preset. Kept, because preparing it takes time.
#[derive(Debug)]
struct Loaded {
    name: String,
    /// `None` if it cannot be read.
    content: Option<(Impulse, Arc<Kernel>)>,
}

/// The script of the current preset.
#[derive(Debug)]
struct Script {
    name: String,
    program: Result<Arc<Program>, ScriptError>,
    /// What plays, or why nothing does. `None` while the script is off.
    attempt: Option<Attempt>,
}

/// A script that has been started with certain values.
#[derive(Debug)]
struct Attempt {
    sample_rate: u32,
    values: Values,
    result: Result<Arc<Instance>, ErrorKind>,
    /// Whether the host knows that the engine has stopped it.
    is_failure_known: bool,
}

impl Attempt {
    fn new(program: &Arc<Program>, sample_rate: u32, values: Values) -> Self {
        let instance = Instance::new(Arc::clone(program), f64::from(sample_rate), &values);
        Self {
            sample_rate,
            values,
            result: instance.map(Arc::new),
            is_failure_known: false,
        }
    }

    fn failure(&self) -> Option<ErrorKind> {
        match &self.result {
            Ok(instance) => instance.failure(),
            Err(kind) => Some(*kind),
        }
    }

    /// Whether this can go on with other values.
    fn takes_values(&self) -> bool {
        let can_change = |i: &Arc<Instance>| i.takes_values() && i.failure().is_none();
        self.result.as_ref().is_ok_and(can_change)
    }
}

impl Script {
    fn load(library: &impl Library, name: &str) -> Self {
        let program = match library.script(name) {
            Some(source) => Program::compile(&source).map(Arc::new),
            None => Err(ScriptError::general(ErrorKind::Missing)),
        };
        Self {
            name: name.to_owned(),
            program,
            attempt: None,
        }
    }
}

/// Control side of one engine.
#[derive(Debug)]
pub struct Player {
    controls: Option<Controls>,
    sample_rate: u32,
    impulse: Option<Loaded>,
    script: Option<Script>,
    /// Calibration of the speakers. Kept, because preparing it takes time.
    calibration: Option<Arc<Kernel>>,
}

impl Default for Player {
    fn default() -> Self {
        Self {
            controls: None,
            sample_rate: DEFAULT_SAMPLE_RATE as u32,
            impulse: None,
            script: None,
            calibration: None,
        }
    }
}

impl Player {
    /// Creates an engine, which replaces any earlier one. It passes sound through until the next
    /// call of [`Self::update`].
    pub fn connect(&mut self) -> Engine {
        let (controls, engine) = engine::create();
        self.controls = Some(controls);
        // What the earlier engine has of it will not come back.
        self.script = None;
        engine
    }

    /// Forgets the engine, which is gone.
    pub fn disconnect(&mut self) {
        self.controls = None;
    }

    /// Takes note of the rate at which the engine runs. If this returns true, it has changed, and
    /// [`Self::update`] is necessary.
    pub const fn set_sample_rate(&mut self, sample_rate: u32) -> bool {
        let has_changed = self.sample_rate != sample_rate;
        self.sample_rate = sample_rate;
        has_changed
    }

    /// Makes the engine play this sound, and prepares what it needs.
    pub fn update(&mut self, sound: &Sound<'_>, library: &impl Library) {
        let effects = &sound.preset.effects;
        self.prepare_impulse(effects.convolver.impulse.as_deref(), library);
        self.prepare_script(&effects.liveprog, sound.enabled, library);
        self.prepare_calibration(sound.is_calibrated);
        let Some(controls) = &mut self.controls else {
            return;
        };
        let content = self.impulse.as_ref().and_then(|l| l.content.as_ref());
        controls.set_kernel(content.map(|(_, kernel)| Arc::clone(kernel)));
        let attempt = self.script.as_ref().and_then(|s| s.attempt.as_ref());
        controls.set_script(attempt.and_then(|attempt| {
            let instance = attempt.result.as_ref().ok()?;
            Some((Arc::clone(instance), attempt.values))
        }));
        controls.set_output(sound.output, self.calibration.clone());
        controls.set(sound.preset, sound.enabled);
        controls.set_compare(sound.compare);
    }

    /// Makes the next update read this impulse response again, if it is the one in use.
    pub fn forget_impulse(&mut self, name: &str) {
        self.impulse.take_if(|loaded| loaded.name == name);
    }

    /// Makes the next update read this script again and start it over, if it is the one in use.
    pub fn forget_script(&mut self, name: &str) {
        self.script.take_if(|script| script.name == name);
    }

    /// The impulse response in use, if it can be read, and what was made of it.
    #[must_use]
    pub fn impulse(&self) -> Option<(&Impulse, &Kernel)> {
        let (impulse, kernel) = self.impulse.as_ref()?.content.as_ref()?;
        Some((impulse, kernel))
    }

    /// The script that the sound refers to, whether it is on or not.
    #[must_use]
    pub fn script(&self) -> Option<ScriptStatus> {
        let script = self.script.as_ref()?;
        let failure = || script.attempt.as_ref().and_then(Attempt::failure);
        Some(ScriptStatus {
            metadata: script.program.as_ref().ok().map(|p| p.metadata().clone()),
            error: match &script.program {
                Ok(_) => failure().map(ScriptError::general),
                Err(error) => Some(error.clone()),
            },
        })
    }

    /// The script as it plays.
    #[must_use]
    pub fn script_instance(&self) -> Option<&Arc<Instance>> {
        let attempt = self.script.as_ref()?.attempt.as_ref()?;
        attempt.result.as_ref().ok()
    }

    /// The calibration, if the output gets it.
    #[must_use]
    pub const fn calibration(&self) -> Option<&Arc<Kernel>> {
        self.calibration.as_ref()
    }

    /// Whether the script has failed since the last call. The engine stops scripts that take too
    /// long.
    pub fn notice_script_failure(&mut self) -> bool {
        let attempt = self.script.as_mut().and_then(|s| s.attempt.as_mut());
        attempt.is_some_and(|attempt| {
            let is_new = !attempt.is_failure_known && attempt.failure().is_some();
            attempt.is_failure_known |= is_new;
            is_new
        })
    }

    /// Returns the peaks since the last call and starts over.
    #[must_use]
    pub fn take_peaks(&self) -> Peaks {
        self.controls
            .as_ref()
            .map(Controls::take_peaks)
            .unwrap_or_default()
    }

    /// See [`Controls::match_gain_db`].
    #[must_use]
    pub fn match_gain_db(&self) -> f32 {
        self.controls
            .as_ref()
            .map(Controls::match_gain_db)
            .unwrap_or_default()
    }

    /// Makes sure that `calibration` is there at the current sample rate if the output needs it.
    fn prepare_calibration(&mut self, is_needed: bool) {
        if !is_needed {
            self.calibration = None;
        } else if self
            .calibration
            .as_ref()
            .is_none_or(|kernel| kernel.sample_rate() != self.sample_rate)
        {
            self.calibration = Some(Arc::new(calibration::kernel(self.sample_rate)));
        }
    }

    /// Makes sure that `script` is what the preset asks for and, if it is to be heard, that it is
    /// ready for the current sample rate and values.
    fn prepare_script(
        &mut self,
        settings: &effects::Liveprog,
        is_enabled: bool,
        library: &impl Library,
    ) {
        let Some(name) = &settings.script else {
            self.script = None;
            return;
        };
        if self.script.as_ref().is_none_or(|s| s.name != *name) {
            self.script = Some(Script::load(library, name));
        }
        let Some(script) = &mut self.script else {
            return;
        };
        let is_heard = settings.enabled && is_enabled && self.controls.is_some();
        let Some(program) = script.program.as_ref().ok().filter(|_| is_heard) else {
            // When it is turned on again, it starts over instead of playing old echoes.
            script.attempt = None;
            return;
        };
        let values = program.values(&settings.values);
        match &mut script.attempt {
            Some(attempt)
                if attempt.sample_rate == self.sample_rate
                    && (attempt.values == values || attempt.takes_values()) =>
            {
                attempt.values = values;
            }
            attempt => *attempt = Some(Attempt::new(program, self.sample_rate, values)),
        }
    }

    /// Makes sure that `impulse` is what the preset asks for, at the current sample rate.
    fn prepare_impulse(&mut self, name: Option<&str>, library: &impl Library) {
        let Some(name) = name else {
            self.impulse = None;
            return;
        };
        match &mut self.impulse {
            Some(loaded) if loaded.name == name => {
                if let Some((impulse, kernel)) = &mut loaded.content
                    && kernel.sample_rate() != self.sample_rate
                {
                    *kernel = Arc::new(Kernel::new(impulse, self.sample_rate));
                }
            }
            _ => {
                let content = library.impulse(name).map(|impulse| {
                    let kernel = Arc::new(Kernel::new(&impulse, self.sample_rate));
                    (impulse, kernel)
                });
                self.impulse = Some(Loaded {
                    name: name.to_owned(),
                    content,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Has an impulse response and a script, both called "Half", which halve the level.
    struct Memory;

    impl Library for Memory {
        fn impulse(&self, name: &str) -> Option<Impulse> {
            (name == "Half").then(|| Impulse::new(48_000, vec![vec![0.5]]).unwrap())
        }

        fn script(&self, name: &str) -> Option<String> {
            (name == "Half").then(|| "@sample\nspl0 *= 0.5; spl1 *= 0.5;".into())
        }
    }

    fn play(player: &mut Player, engine: &mut Engine, rate: u32, preset: &Preset) -> f32 {
        player.set_sample_rate(rate);
        let sound = Sound {
            preset,
            enabled: true,
            compare: false,
            output: OutputKind::default(),
            is_calibrated: false,
        };
        player.update(&sound, &Memory);
        let mut last = 0.0;
        for _ in 0..20 {
            engine.process(f64::from(rate), 4800, |_| [0.5; 2], |_, [l, _]| last = l);
        }
        last
    }

    #[test]
    fn a_host_without_files_gets_every_sound_at_every_rate() {
        let mut player = Player::default();
        let mut engine = player.connect();
        let mut preset = Preset::default();
        preset.effects.convolver.enabled = true;
        preset.effects.convolver.impulse = Some("Half".into());
        preset.effects.liveprog.enabled = true;
        preset.effects.liveprog.script = Some("Half".into());
        for rate in [48_000, 96_000, 44_100] {
            let level = play(&mut player, &mut engine, rate, &preset);
            assert!((level - 0.125).abs() < 1e-4, "{level} at {rate} Hz");
            assert_eq!(player.impulse().unwrap().1.sample_rate(), rate);
            assert_eq!(player.script().unwrap().error, None);
        }
    }

    #[test]
    fn what_is_missing_does_not_affect_the_rest() {
        let mut player = Player::default();
        let mut engine = player.connect();
        let mut preset = Preset {
            preamp_db: -6.0,
            ..Preset::default()
        };
        preset.effects.convolver.enabled = true;
        preset.effects.convolver.impulse = Some("Gone".into());
        preset.effects.liveprog.enabled = true;
        preset.effects.liveprog.script = Some("Gone".into());
        let level = play(&mut player, &mut engine, 48_000, &preset);
        assert!((level - 0.2506).abs() < 1e-3, "{level}");
        assert!(player.impulse().is_none());
        let error = player.script().unwrap().error.unwrap();
        assert_eq!(error.kind, ErrorKind::Missing);
        assert!(!player.notice_script_failure());
    }
}
