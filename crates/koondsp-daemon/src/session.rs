// SPDX-License-Identifier: GPL-3.0-or-later
//! Decides which sound applies: keeps the state, reacts to clients and device changes, and
//! passes the result on to the audio engine.
//!
//! There is one *general* sound and, for every device with an assigned profile, a separate one.
//! Whenever the output changes, the sound belonging to it takes effect. Because they are kept
//! apart, going back to another device brings back exactly what was set there.

use std::{
    collections::BTreeMap,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use koondsp_core::{
    DEFAULT_SAMPLE_RATE, Preset, calibration,
    convolver::Kernel,
    effects::Liveprog,
    engine::{self, Controls, Engine},
    impulse::Impulse,
    script::Instance,
};
use koondsp_ipc::{
    AudioStatus, Calibration, Device, Health, Meters, OutputKind, Request, Response, ScriptError,
    State,
};
use koondsp_liveprog::{ErrorKind, Program, Values};

use crate::{
    health::{self, Monitor},
    store::{Assignment, Persistent, Store, StoreError, validate},
};

/// Polls within this time share one reading, so that several clients all see every peak.
const METER_INTERVAL: Duration = Duration::from_millis(25);

/// An output as reported by the audio backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    pub id: String,
    pub label: String,
    pub kind: OutputKind,
    /// Whether there is a calibration for the speakers of this sound card.
    pub has_calibration: bool,
    /// Whether this output is these speakers.
    pub is_calibrated: bool,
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
    /// Whether clients know that the engine has stopped it.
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
    fn load(store: &Store, name: &str) -> Self {
        let program = match store.load_script(name) {
            Ok(source) => Program::compile(&source).map(Arc::new),
            Err(e) => {
                eprintln!("koondsp-daemon: cannot use script: {e}");
                Err(ScriptError::general(ErrorKind::Missing))
            }
        };
        Self {
            name: name.to_owned(),
            program,
            attempt: None,
        }
    }

    fn describe(&self) -> koondsp_ipc::Script {
        let failure = || self.attempt.as_ref().and_then(Attempt::failure);
        koondsp_ipc::Script {
            metadata: self.program.as_ref().ok().map(|p| p.metadata().clone()),
            error: match &self.program {
                Ok(_) => failure().map(ScriptError::general),
                Err(error) => Some(error.clone()),
            },
        }
    }
}

#[derive(Debug)]
pub struct Session {
    store: Store,
    persistent: Persistent,
    /// Whether `persistent` differs from the file.
    unsaved: bool,
    revision: u64,

    preset: Preset,
    /// Profile in use together with its saved content.
    profile: Option<(String, Preset)>,

    outputs: Vec<Output>,
    active: Option<String>,

    audio: AudioStatus,
    controls: Option<Controls>,
    sample_rate: u32,
    impulse: Option<Loaded>,
    script: Option<Script>,
    /// Calibration of the speakers. Kept, because preparing it takes time.
    calibration: Option<Arc<Kernel>>,
    meters: Meters,
    meters_read: Option<Instant>,
    /// Whether the original plays instead, for comparison. Not saved.
    compare: bool,
    monitor: Arc<Monitor>,
    health: health::Reader,
}

impl Session {
    pub fn new(store: Store, persistent: Persistent) -> Self {
        let mut session = Self {
            store,
            persistent,
            unsaved: false,
            revision: 1,
            preset: Preset::default(),
            profile: None,
            outputs: Vec::new(),
            active: None,
            audio: AudioStatus::Unavailable,
            controls: None,
            sample_rate: DEFAULT_SAMPLE_RATE as u32,
            impulse: None,
            script: None,
            calibration: None,
            meters: Meters::default(),
            meters_read: None,
            compare: false,
            monitor: Arc::default(),
            health: health::Reader::default(),
        };
        session.apply_sound_for_output();
        session
    }

    /// Creates an engine for a new connection to the audio server. It starts with the current
    /// sound and replaces any earlier one.
    pub fn connect_engine(&mut self) -> Engine {
        let (controls, engine) = engine::create();
        self.controls = Some(controls);
        // What the earlier engine has of it will not come back.
        self.script = None;
        self.update_engine();
        engine
    }

    /// Where the real-time thread reports how it is doing.
    pub fn monitor(&self) -> Arc<Monitor> {
        Arc::clone(&self.monitor)
    }

    pub fn set_audio_status(&mut self, status: AudioStatus) {
        if self.audio != status {
            self.audio = status;
            self.revision += 1;
        }
        if status == AudioStatus::Unavailable {
            self.controls = None;
            self.set_outputs(Vec::new(), None);
        }
    }

    /// Takes note of the rate at which the engine runs.
    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        if self.sample_rate != sample_rate {
            self.sample_rate = sample_rate;
            self.revision += 1;
            self.update_engine();
        }
    }

    /// Takes note of the connected outputs and of the one in use.
    pub fn set_outputs(&mut self, outputs: Vec<Output>, active: Option<String>) {
        if self.outputs == outputs && self.active == active {
            return;
        }
        self.outputs = outputs;
        self.revision += 1;
        if self.active != active {
            self.active = active;
            self.apply_sound_for_output();
        } else {
            // What is known about it may have changed.
            self.update_engine();
        }
    }

    fn active_output(&self) -> Option<&Output> {
        self.outputs
            .iter()
            .find(|o| self.active.as_ref() == Some(&o.id))
    }

    /// Whether the output in use gets the calibration of the speakers: what the user has chosen
    /// for it, or else only if it was made for it. `None` if this computer has no such speakers,
    /// whatever was chosen before.
    fn active_calibration(&self) -> Option<Calibration> {
        if !self.outputs.iter().any(|o| o.has_calibration) {
            return None;
        }
        let output = self.active_output()?;
        let chosen = self.persistent.calibration.get(&output.id);
        Some(Calibration {
            enabled: chosen.copied().unwrap_or(output.is_calibrated),
            is_suitable: output.is_calibrated,
        })
    }

    fn output_kind(&self) -> OutputKind {
        self.active_output().map(|o| o.kind).unwrap_or_default()
    }

    fn set_calibration(&mut self, enabled: bool) {
        if self.active_calibration().is_none() {
            return;
        }
        let Some(output) = self.active_output() else {
            return;
        };
        let (id, is_automatic) = (output.id.clone(), output.is_calibrated == enabled);
        if is_automatic {
            self.persistent.calibration.remove(&id);
        } else {
            self.persistent.calibration.insert(id, enabled);
        }
        self.changed();
    }

    pub fn respond(&mut self, request: Request) -> Result<Response, StoreError> {
        match request {
            Request::Poll => {
                self.notice_script_failure();
                return Ok(Response::Live {
                    revision: self.revision,
                    meters: self.read_meters(),
                    health: self.read_health(),
                });
            }
            Request::GetState => {}
            Request::SetEnabled { enabled } => {
                self.persistent.dsp_enabled = enabled;
                self.changed();
            }
            Request::SetAutoSwitch { enabled } => {
                if self.persistent.auto_switch != enabled {
                    self.persistent.auto_switch = enabled;
                    self.apply_sound_for_output();
                }
            }
            Request::SetCompare { enabled } => {
                if self.compare != enabled {
                    self.compare = enabled;
                    self.revision += 1;
                    self.update_engine();
                }
            }
            Request::SetCalibration { enabled } => self.set_calibration(enabled),
            Request::SetPreset { preset } => {
                validate(&preset)?;
                self.set_preset(preset);
            }
            Request::SelectProfile { name } => self.select_profile(name)?,
            Request::SaveProfile {
                name,
                preset,
                replace,
            } => {
                self.store.save_profile(&name, &preset, replace)?;
                self.select_profile(name)?;
            }
            Request::RenameProfile { from, to } => self.rename_profile(&from, &to)?,
            Request::DeleteProfile { name } => self.delete_profile(&name)?,
            Request::AssignProfile { device, profile } => self.assign(&device, profile)?,
            Request::ImportImpulse { path } => {
                let name = self.store.import_impulse(Path::new(&path))?;
                // It may have been missing until now.
                self.impulse = None;
                let mut preset = self.preset.clone();
                preset.effects.convolver.enabled = true;
                preset.effects.convolver.impulse = Some(name);
                self.set_preset(preset);
            }
            Request::DeleteImpulse { name } => {
                self.store.delete_impulse(&name)?;
                self.impulse.take_if(|loaded| loaded.name == name);
                self.revision += 1;
                self.update_engine();
            }
            Request::ImportScript { path } => {
                let name = self.store.import_script(Path::new(&path))?;
                let mut preset = self.preset.clone();
                preset.effects.liveprog = Liveprog {
                    enabled: true,
                    script: Some(name),
                    values: BTreeMap::new(),
                };
                self.script = None;
                self.set_preset(preset);
            }
            Request::DeleteScript { name } => {
                self.store.delete_script(&name)?;
                self.script.take_if(|script| script.name == name);
                self.revision += 1;
                self.update_engine();
            }
            Request::ReloadScript => {
                self.script = None;
                self.revision += 1;
                self.update_engine();
            }
        }
        Ok(Response::State {
            state: Box::new(self.snapshot()?),
        })
    }

    /// Writes pending changes to disk.
    pub fn save(&mut self) -> Result<(), StoreError> {
        if self.unsaved {
            self.store.write_state(&self.persistent)?;
            self.unsaved = false;
        }
        Ok(())
    }

    fn snapshot(&self) -> Result<State, StoreError> {
        let connected = self.outputs.iter().map(|output| Device {
            id: output.id.clone(),
            label: output.label.clone(),
            connected: true,
            active: self.active.as_ref() == Some(&output.id),
            profile: self
                .persistent
                .devices
                .get(&output.id)
                .map(|a| a.profile.clone()),
        });
        let absent = self
            .persistent
            .devices
            .iter()
            .filter(|(id, _)| self.outputs.iter().all(|o| o.id != **id))
            .map(|(id, assignment)| Device {
                id: id.clone(),
                label: assignment.label.clone(),
                connected: false,
                active: false,
                profile: Some(assignment.profile.clone()),
            });
        Ok(State {
            revision: self.revision,
            version: env!("CARGO_PKG_VERSION").to_owned(),
            audio: self.audio,
            enabled: self.persistent.dsp_enabled,
            auto_switch: self.persistent.auto_switch,
            compare: self.compare,
            preset: self.preset.clone(),
            profile: self.profile.as_ref().map(|(name, _)| name.clone()),
            modified: self
                .profile
                .as_ref()
                .is_some_and(|(_, saved)| *saved != self.preset),
            profiles: self.store.profiles()?,
            devices: connected.chain(absent).collect(),
            impulses: self.store.impulses()?,
            impulse: self.impulse.as_ref().and_then(|loaded| {
                let (impulse, kernel) = loaded.content.as_ref()?;
                Some(koondsp_ipc::Impulse {
                    channels: impulse.channels().len(),
                    sample_rate: impulse.sample_rate(),
                    seconds: impulse.seconds(),
                    is_shortened: kernel.is_shortened(),
                })
            }),
            scripts: self.store.scripts()?,
            script: self.script.as_ref().map(Script::describe),
            output_kind: self.output_kind(),
            calibration: self.active_calibration(),
        })
    }

    /// The device in use, if its own assignment decides about the sound.
    fn switching_device(&self) -> Option<&str> {
        self.active
            .as_deref()
            .filter(|_| self.persistent.auto_switch)
    }

    /// Assignment that applies now.
    fn active_assignment(&mut self) -> Option<&mut Assignment> {
        let device = self
            .active
            .as_ref()
            .filter(|_| self.persistent.auto_switch)?;
        self.persistent.devices.get_mut(device)
    }

    /// Loads what belongs to the current output: its own sound, or else the general one.
    fn apply_sound_for_output(&mut self) {
        if let Some(assignment) = self.active_assignment() {
            let Assignment {
                profile, unsaved, ..
            } = assignment.clone();
            match self.store.load_profile(&profile) {
                Ok(saved) => {
                    self.preset = unsaved.unwrap_or_else(|| saved.clone());
                    self.profile = Some((profile, saved));
                    self.changed();
                    return;
                }
                Err(e) => eprintln!("koondsp-daemon: cannot use assigned profile: {e}"),
            }
        }
        let general = &self.persistent.general;
        self.preset = general.preset.clone();
        self.profile = general.profile.clone().and_then(|name| {
            let saved = self.store.load_profile(&name).ok()?;
            Some((name, saved))
        });
        self.changed();
    }

    fn set_preset(&mut self, preset: Preset) {
        self.preset = preset.clone();
        let differs = self.profile.as_ref().is_none_or(|(_, p)| *p != preset);
        match self.active_assignment() {
            Some(assignment) => assignment.unsaved = differs.then_some(preset),
            None => self.persistent.general.preset = preset,
        }
        self.changed();
    }

    fn select_profile(&mut self, name: String) -> Result<(), StoreError> {
        let saved = self.store.load_profile(&name)?;
        if let Some(assignment) = self.active_assignment() {
            assignment.profile = name;
            assignment.unsaved = None;
        } else {
            self.persistent.general.profile = Some(name);
            self.persistent.general.preset = saved;
        }
        self.apply_sound_for_output();
        Ok(())
    }

    fn rename_profile(&mut self, from: &str, to: &str) -> Result<(), StoreError> {
        self.store.rename_profile(from, to)?;
        let general = self.persistent.general.profile.iter_mut();
        let assigned = self.persistent.devices.values_mut().map(|a| &mut a.profile);
        for name in general.chain(assigned).filter(|name| *name == from) {
            to.clone_into(name);
        }
        self.apply_sound_for_output();
        Ok(())
    }

    /// Deletes a profile and all references to it. What is playing right now keeps playing,
    /// unless it belonged to the current device; then the general sound returns.
    fn delete_profile(&mut self, name: &str) -> Result<(), StoreError> {
        self.store.delete_profile(name)?;
        self.persistent.general.profile.take_if(|p| p == name);
        self.persistent.devices.retain(|_, a| a.profile != name);
        self.apply_sound_for_output();
        Ok(())
    }

    fn assign(&mut self, device: &str, profile: Option<String>) -> Result<(), StoreError> {
        let is_active = self.switching_device() == Some(device);
        let Some(profile) = profile else {
            self.persistent.devices.remove(device);
            self.unsaved = true;
            self.revision += 1;
            if is_active {
                self.apply_sound_for_output();
            }
            return Ok(());
        };

        self.store.load_profile(&profile)?;
        let label = self
            .outputs
            .iter()
            .find(|o| o.id == device)
            .map(|o| o.label.clone())
            .or_else(|| self.persistent.devices.get(device).map(|a| a.label.clone()))
            .ok_or_else(|| StoreError::NotFound(device.to_owned()))?;
        // Assigning the profile that is playing must not discard unsaved changes to it.
        let unsaved = match &self.profile {
            Some((name, saved)) if is_active && *name == profile && *saved != self.preset => {
                Some(self.preset.clone())
            }
            _ => None,
        };
        self.persistent.devices.insert(
            device.to_owned(),
            Assignment {
                label,
                profile,
                unsaved,
            },
        );
        self.unsaved = true;
        self.revision += 1;
        if is_active {
            self.apply_sound_for_output();
        }
        Ok(())
    }

    fn changed(&mut self) {
        self.unsaved = true;
        self.revision += 1;
        self.update_engine();
    }

    fn update_engine(&mut self) {
        self.prepare_impulse();
        self.prepare_script();
        self.prepare_calibration();
        let output = self.output_kind();
        if let Some(controls) = &mut self.controls {
            let content = self.impulse.as_ref().and_then(|l| l.content.as_ref());
            controls.set_kernel(content.map(|(_, kernel)| Arc::clone(kernel)));
            let attempt = self.script.as_ref().and_then(|s| s.attempt.as_ref());
            controls.set_script(attempt.and_then(|attempt| {
                let instance = attempt.result.as_ref().ok()?;
                Some((Arc::clone(instance), attempt.values))
            }));
            controls.set_output(output, self.calibration.clone());
            controls.set(&self.preset, self.persistent.dsp_enabled);
            controls.set_compare(self.compare);
        }
    }

    /// Makes sure that `calibration` is there at the current sample rate if the output needs it.
    fn prepare_calibration(&mut self) {
        if !self.active_calibration().is_some_and(|c| c.enabled) {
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
    fn prepare_script(&mut self) {
        let settings = &self.preset.effects.liveprog;
        let Some(name) = &settings.script else {
            self.script = None;
            return;
        };
        if self.script.as_ref().is_none_or(|s| s.name != *name) {
            self.script = Some(Script::load(&self.store, name));
        }
        let Some(script) = &mut self.script else {
            return;
        };
        let is_heard = settings.enabled && self.persistent.dsp_enabled && self.controls.is_some();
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

    /// The engine stops scripts that take too long. Clients learn of it as of any other change.
    fn notice_script_failure(&mut self) {
        let attempt = self.script.as_mut().and_then(|s| s.attempt.as_mut());
        if let Some(attempt) = attempt
            && !attempt.is_failure_known
            && attempt.failure().is_some()
        {
            attempt.is_failure_known = true;
            self.revision += 1;
        }
    }

    /// Makes sure that `impulse` is what the preset asks for, at the current sample rate.
    fn prepare_impulse(&mut self) {
        let Some(name) = &self.preset.effects.convolver.impulse else {
            self.impulse = None;
            return;
        };
        match &mut self.impulse {
            Some(loaded) if loaded.name == *name => {
                if let Some((impulse, kernel)) = &mut loaded.content
                    && kernel.sample_rate() != self.sample_rate
                {
                    *kernel = Arc::new(Kernel::new(impulse, self.sample_rate));
                }
            }
            _ => {
                let content = match self.store.load_impulse(name) {
                    Ok(impulse) => {
                        let kernel = Arc::new(Kernel::new(&impulse, self.sample_rate));
                        Some((impulse, kernel))
                    }
                    Err(e) => {
                        eprintln!("koondsp-daemon: cannot use impulse response: {e}");
                        None
                    }
                };
                self.impulse = Some(Loaded {
                    name: name.clone(),
                    content,
                });
            }
        }
    }

    fn read_meters(&mut self) -> Meters {
        let is_recent = |read: Instant| read.elapsed() < METER_INTERVAL;
        if !self.meters_read.is_some_and(is_recent) {
            let peaks = self.controls.as_ref().map(Controls::take_peaks);
            let peaks = peaks.unwrap_or_default();
            let gain = self.controls.as_ref().map(Controls::match_gain_db);
            self.meters = Meters {
                input: peaks.input,
                output: peaks.output,
                match_gain_db: gain.unwrap_or_default(),
            };
            self.meters_read = Some(Instant::now());
        }
        self.meters
    }

    fn read_health(&mut self) -> Health {
        self.health.read(&self.monitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use koondsp_core::{Filter, FilterKind, factory};
    use tempfile::TempDir;

    const JACK: &str = "alsa#headphones";
    const BUDS: &str = "bluez_output.AA_BB";
    const SPEAKERS: &str = "alsa#speaker";

    fn sound(gain: f64) -> Preset {
        Preset {
            preamp_db: -gain,
            filters: vec![Filter::new(FilterKind::Peaking, 1000.0, gain, 1.0)],
            ..Preset::default()
        }
    }

    fn open(dir: &TempDir) -> Session {
        let (store, persistent) = Store::open(dir.path().into()).unwrap();
        Session::new(store, persistent)
    }

    /// Profiles "A" (1 dB) and "B" (2 dB), general sound 9 dB, jack in use.
    fn prepared() -> (TempDir, Session) {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(&dir);
        for (name, gain) in [("A", 1.0), ("B", 2.0)] {
            s.store.save_profile(name, &sound(gain), false).unwrap();
        }
        ask(&mut s, Request::SetPreset { preset: sound(9.0) });
        plug(&mut s, &[JACK], Some(JACK));
        (dir, s)
    }

    fn ask(s: &mut Session, request: Request) -> State {
        match s.respond(request).unwrap() {
            Response::State { state } => *state,
            other => panic!("{other:?}"),
        }
    }

    fn state(s: &mut Session) -> State {
        ask(s, Request::GetState)
    }

    fn plug(s: &mut Session, ids: &[&str], active: Option<&str>) {
        let outputs = ids
            .iter()
            .map(|id| Output {
                id: (*id).into(),
                label: format!("Label of {id}"),
                kind: if *id == SPEAKERS {
                    OutputKind::Speaker
                } else {
                    OutputKind::Headphone
                },
                has_calibration: *id == SPEAKERS,
                is_calibrated: *id == SPEAKERS,
            })
            .collect();
        s.set_outputs(outputs, active.map(Into::into));
    }

    fn assign(s: &mut Session, device: &str, profile: Option<&str>) -> State {
        ask(
            s,
            Request::AssignProfile {
                device: device.into(),
                profile: profile.map(Into::into),
            },
        )
    }

    fn select(name: &str) -> Request {
        Request::SelectProfile { name: name.into() }
    }

    #[test]
    fn the_calibration_follows_the_output_and_the_wish_of_the_user() {
        let (dir, mut s) = prepared();
        let all = [JACK, BUDS, SPEAKERS];
        let calibration = |s: &mut Session, active| {
            plug(s, &all, Some(active));
            let state = state(s);
            let calibration = state.calibration.unwrap();
            assert_eq!(calibration.is_suitable, active == SPEAKERS);
            // What clients are told is what the engine gets.
            assert_eq!(s.calibration.is_some(), calibration.enabled);
            calibration.enabled
        };
        assert!(!calibration(&mut s, JACK));
        assert!(calibration(&mut s, SPEAKERS));
        assert!(!calibration(&mut s, BUDS));

        // Independent of whether profiles are switched
        ask(&mut s, Request::SetAutoSwitch { enabled: false });
        assert!(calibration(&mut s, SPEAKERS));
        assert!(!calibration(&mut s, JACK));

        // Each choice only concerns the output it was made for.
        ask(&mut s, Request::SetCalibration { enabled: true });
        assert!(calibration(&mut s, JACK));
        assert!(!calibration(&mut s, BUDS));
        assert!(calibration(&mut s, SPEAKERS));
        ask(&mut s, Request::SetCalibration { enabled: false });
        assert!(!calibration(&mut s, SPEAKERS));
        s.save().unwrap();
        let mut s = open(&dir);
        assert!(!calibration(&mut s, SPEAKERS));
        assert!(calibration(&mut s, JACK));

        // Back to what would happen by itself, which is not worth remembering.
        ask(&mut s, Request::SetCalibration { enabled: false });
        calibration(&mut s, SPEAKERS);
        ask(&mut s, Request::SetCalibration { enabled: true });
        assert!(s.persistent.calibration.is_empty());

        // The kernel has to suit the sample rate.
        s.set_sample_rate(44_100);
        assert_eq!(s.calibration.as_ref().unwrap().sample_rate(), 44_100);

        plug(&mut s, &[], None);
        let revision = state(&mut s).revision;
        let after = ask(&mut s, Request::SetCalibration { enabled: true });
        assert_eq!((after.calibration, after.revision), (None, revision));
    }

    #[test]
    fn other_hardware_never_gets_the_calibration() {
        let (_dir, mut s) = prepared();
        // Settings that were copied from the laptop
        s.persistent.calibration.insert(JACK.into(), true);
        plug(&mut s, &[JACK, BUDS], Some(BUDS));
        plug(&mut s, &[JACK, BUDS], Some(JACK));
        let before = state(&mut s);
        assert_eq!(before.calibration, None);
        let after = ask(&mut s, Request::SetCalibration { enabled: true });
        assert_eq!(after, before);
        assert!(s.calibration.is_none());
    }

    #[test]
    fn modes_are_part_of_the_sound_and_follow_the_kind_of_output() {
        let (dir, mut s) = prepared();
        let mut preset = sound(9.0);
        preset.effects.studio = koondsp_core::studio::Settings::new("FPS");
        ask(
            &mut s,
            Request::SetPreset {
                preset: preset.clone(),
            },
        );
        plug(&mut s, &[JACK, SPEAKERS], Some(SPEAKERS));
        let st = state(&mut s);
        assert_eq!(
            (st.preset, st.output_kind),
            (preset.clone(), OutputKind::Speaker)
        );
        plug(&mut s, &[JACK, SPEAKERS], Some(JACK));
        assert_eq!(state(&mut s).output_kind, OutputKind::Headphone);
        s.save().unwrap();
        assert_eq!(state(&mut open(&dir)).preset, preset);
    }

    #[test]
    fn connecting_a_device_loads_its_profile_and_disconnecting_reverts() {
        let (_dir, mut s) = prepared();
        plug(&mut s, &[JACK, BUDS], Some(JACK));
        let st = assign(&mut s, BUDS, Some("B"));
        assert_eq!(
            st.preset,
            sound(9.0),
            "assigning to another device is silent"
        );

        plug(&mut s, &[JACK, BUDS], Some(BUDS));
        let st = state(&mut s);
        assert_eq!((st.preset, st.profile.as_deref()), (sound(2.0), Some("B")));
        assert!(!st.modified);
        assert!(st.devices[1].active && st.devices[1].profile.as_deref() == Some("B"));

        // There may be no output at all for a moment before the next one takes over.
        plug(&mut s, &[JACK], None);
        plug(&mut s, &[JACK], Some(JACK));
        let st = state(&mut s);
        assert_eq!((st.preset, st.profile), (sound(9.0), None));
        // The absent device stays listed, so that its assignment can be changed.
        assert_eq!(st.devices.len(), 2);
        assert!(!st.devices[1].connected);
        assert_eq!(st.devices[1].label, format!("Label of {BUDS}"));
    }

    #[test]
    fn routes_of_one_sound_card_have_separate_profiles() {
        let (_dir, mut s) = prepared();
        assign(&mut s, JACK, Some("A"));
        plug(&mut s, &["alsa#speaker"], Some("alsa#speaker"));
        assert_eq!(state(&mut s).preset, sound(9.0));
        plug(&mut s, &[JACK], Some(JACK));
        assert_eq!(state(&mut s).preset, sound(1.0));
    }

    #[test]
    fn unsaved_changes_stay_with_their_device() {
        let (dir, mut s) = prepared();
        assign(&mut s, JACK, Some("A"));
        let st = ask(&mut s, Request::SetPreset { preset: sound(5.0) });
        assert!(st.modified);
        plug(&mut s, &[BUDS], Some(BUDS));
        assert_eq!(state(&mut s).preset, sound(9.0));
        s.save().unwrap();

        let mut s = open(&dir);
        assert_eq!(state(&mut s).preset, sound(9.0));
        plug(&mut s, &[JACK], Some(JACK));
        let st = state(&mut s);
        assert_eq!(st.preset, sound(5.0));
        assert!(st.modified);
        // Going back to the saved values by hand counts as unmodified.
        let st = ask(&mut s, Request::SetPreset { preset: sound(1.0) });
        assert!(!st.modified);
    }

    #[test]
    fn assigning_the_playing_profile_keeps_unsaved_changes() {
        let (_dir, mut s) = prepared();
        ask(&mut s, select("A"));
        ask(&mut s, Request::SetPreset { preset: sound(4.0) });
        let st = assign(&mut s, JACK, Some("A"));
        assert_eq!(st.preset, sound(4.0));
        assert!(st.modified);
        assert_eq!(assign(&mut s, JACK, None).preset, sound(4.0));
    }

    #[test]
    fn selecting_changes_only_the_sound_in_use() {
        let (_dir, mut s) = prepared();
        assign(&mut s, JACK, Some("A"));
        let st = ask(&mut s, select("B"));
        assert_eq!(st.preset, sound(2.0));
        assert_eq!(st.devices[0].profile.as_deref(), Some("B"));
        plug(&mut s, &[BUDS], Some(BUDS));
        assert_eq!(state(&mut s).preset, sound(9.0));
        assert_eq!(ask(&mut s, select("A")).preset, sound(1.0));
        plug(&mut s, &[JACK], Some(JACK));
        assert_eq!(state(&mut s).preset, sound(2.0));
    }

    #[test]
    fn renaming_and_deleting_follow_all_references() {
        let (_dir, mut s) = prepared();
        ask(&mut s, select("A"));
        plug(&mut s, &[JACK, BUDS], Some(JACK));
        assign(&mut s, BUDS, Some("A"));
        let st = ask(
            &mut s,
            Request::RenameProfile {
                from: "A".into(),
                to: "C".into(),
            },
        );
        assert_eq!(st.profile.as_deref(), Some("C"));
        assert_eq!(st.devices[1].profile.as_deref(), Some("C"));
        assert_eq!(st.profiles, ["B", "C"]);

        let st = ask(&mut s, Request::DeleteProfile { name: "C".into() });
        assert_eq!((st.preset, st.profile), (sound(1.0), None));
        assert_eq!(st.devices[1].profile, None);
    }

    #[test]
    fn saving_selects_the_profile_and_protects_others() {
        let (_dir, mut s) = prepared();
        let save = |name: &str, gain, replace| Request::SaveProfile {
            name: name.into(),
            preset: sound(gain),
            replace,
        };
        let st = ask(&mut s, save("New", 7.0, false));
        assert_eq!(st.profile.as_deref(), Some("New"));
        assert!(!st.modified);
        assert!(matches!(
            s.respond(save("A", 7.0, false)),
            Err(StoreError::NameTaken(_))
        ));
        assert_eq!(state(&mut s).profile.as_deref(), Some("New"));
        assert_eq!(ask(&mut s, save("A", 7.0, true)).preset, sound(7.0));
    }

    #[test]
    fn a_vanished_profile_file_falls_back_to_the_general_sound() {
        let (dir, mut s) = prepared();
        assign(&mut s, JACK, Some("A"));
        std::fs::remove_file(dir.path().join("profiles/A.toml")).unwrap();
        plug(&mut s, &[BUDS], Some(BUDS));
        plug(&mut s, &[JACK], Some(JACK));
        assert_eq!(state(&mut s).preset, sound(9.0));
    }

    #[test]
    fn the_engine_receives_every_relevant_change() {
        let (_dir, mut s) = prepared();
        let mut engine = s.connect_engine();
        // Steady output level for a constant input, long after any crossfade. The filters leave
        // such a signal alone, so only the preamp shows.
        let mut level_db = || {
            let mut last = 0.0;
            for _ in 0..20 {
                engine.process(48_000.0, 4800, |_| [0.5; 2], |_, [l, _]| last = l);
            }
            (f64::from(last) / 0.5).log10() * 20.0
        };
        assert!((level_db() + 9.0).abs() < 0.01);
        plug(&mut s, &[JACK, BUDS], Some(JACK));
        assign(&mut s, BUDS, Some("B"));
        assert!((level_db() + 9.0).abs() < 0.01);
        plug(&mut s, &[JACK, BUDS], Some(BUDS));
        assert!((level_db() + 2.0).abs() < 0.01);
        ask(&mut s, Request::SetEnabled { enabled: false });
        assert!(level_db().abs() < 1e-6);
        ask(&mut s, Request::SetEnabled { enabled: true });
        plug(&mut s, &[JACK], Some(JACK));
        assert!((level_db() + 9.0).abs() < 0.01);

        let Ok(Response::Live { meters, .. }) = s.respond(Request::Poll) else {
            panic!("no meters");
        };
        assert_eq!(meters.input, [0.5; 2]);
    }

    #[test]
    fn impulse_responses_reach_the_engine_at_every_rate() {
        let (dir, mut s) = prepared();
        ask(&mut s, Request::SetPreset { preset: sound(0.0) });
        let mut engine = s.connect_engine();
        let mut level = |rate: f64| {
            let mut last = 0.0;
            for _ in 0..20 {
                engine.process(rate, 4800, |_| [0.5; 2], |_, [l, _]| last = l);
            }
            last
        };
        let file = dir.path().join("Half.wav");
        std::fs::write(&file, crate::store::tests::wav(16_384)).unwrap();
        let import = |path: &Path| Request::ImportImpulse {
            path: path.to_str().unwrap().into(),
        };
        let st = ask(&mut s, import(&file));
        assert_eq!(st.impulses, ["Half"]);
        assert_eq!(st.preset.effects.convolver.impulse.as_deref(), Some("Half"));
        assert_eq!(st.impulse.unwrap().channels, 1);
        assert_eq!(level(48_000.0), 0.25);

        // The engine changes its rate by itself, the session follows.
        assert_eq!(level(96_000.0), 0.5);
        s.set_sample_rate(96_000);
        assert!((level(96_000.0) - 0.25).abs() < 1e-4);

        let revision = state(&mut s).revision;
        let delete = Request::DeleteImpulse {
            name: "Half".into(),
        };
        let st = ask(&mut s, delete.clone());
        assert!(st.revision > revision);
        assert!(st.impulses.is_empty() && st.impulse.is_none());
        assert_eq!(level(96_000.0), 0.5);
        assert!(matches!(s.respond(delete), Err(StoreError::NotFound(_))));

        // A copy under the same name is found again.
        assert!(ask(&mut s, import(&file)).impulse.is_some());
        assert!((level(96_000.0) - 0.25).abs() < 1e-4);
    }

    #[test]
    fn scripts_play_with_the_values_of_the_preset() {
        let (dir, mut s) = prepared();
        ask(&mut s, Request::SetPreset { preset: sound(0.0) });
        let mut engine = s.connect_engine();
        let mut level = |rate: f64| {
            let mut last = 0.0;
            for _ in 0..20 {
                engine.process(rate, 4800, |_| [0.5; 2], |_, [l, _]| last = l);
            }
            last
        };
        // Without @slider, so every new value starts it over.
        let file = dir.path().join("Gain.eel");
        let script = "desc: Gain\ngain:0.5<0,2>Gain\n@init\ng = gain;\n@sample\nspl0 *= g;";
        std::fs::write(&file, script).unwrap();
        let import = Request::ImportScript {
            path: file.to_str().unwrap().into(),
        };
        let st = ask(&mut s, import);
        assert_eq!(st.scripts, ["Gain"]);
        let liveprog = &st.preset.effects.liveprog;
        assert!(liveprog.enabled && liveprog.script.as_deref() == Some("Gain"));
        let info = st.script.unwrap();
        assert_eq!(info.error, None);
        assert_eq!(info.metadata.unwrap().params[0].name, "gain");
        assert_eq!(level(48_000.0), 0.25);

        let mut preset = st.preset;
        let values = &mut preset.effects.liveprog.values;
        values.insert("gain".into(), 1.5);
        ask(&mut s, Request::SetPreset { preset });
        assert_eq!(level(48_000.0), 0.75);

        // The engine changes its rate by itself, the session follows.
        assert_eq!(level(96_000.0), 0.5);
        s.set_sample_rate(96_000);
        assert_eq!(level(96_000.0), 0.75);

        // The copy can be edited and read again.
        let copy = dir.path().join("liveprog/Gain.eel");
        std::fs::write(&copy, script.replace("g = gain", "g = gain / 3")).unwrap();
        ask(&mut s, Request::ReloadScript);
        assert_eq!(level(96_000.0), 0.25);
        std::fs::write(&copy, "@sample\nspl0 = ;").unwrap();
        let info = ask(&mut s, Request::ReloadScript).script.unwrap();
        assert_eq!(info.error.unwrap().line, Some(2));
        assert_eq!(info.metadata, None);
        assert_eq!(level(96_000.0), 0.5);

        let name = "Gain".into();
        let st = ask(&mut s, Request::DeleteScript { name });
        assert!(st.scripts.is_empty());
        let error = st.script.unwrap().error.unwrap();
        assert_eq!(error.kind, ErrorKind::Missing);
    }

    #[test]
    fn built_in_scripts_take_values_without_starting_over() {
        let (_dir, mut s) = prepared();
        let _engine = s.connect_engine();
        let mut preset = sound(0.0);
        preset.effects.liveprog.enabled = true;
        preset.effects.liveprog.script = Some("builtin/stereowide".into());
        let request = |preset: &Preset| Request::SetPreset {
            preset: preset.clone(),
        };
        let instance = |s: &Session| {
            let attempt = s.script.as_ref()?.attempt.as_ref()?;
            attempt.result.as_ref().ok().map(Arc::clone)
        };
        ask(&mut s, request(&preset));
        let first = instance(&s).unwrap();
        let values = &mut preset.effects.liveprog.values;
        values.insert("width".into(), 200.0);
        ask(&mut s, request(&preset));
        assert!(Arc::ptr_eq(&first, &instance(&s).unwrap()));

        // After a break, nothing of the old state is left.
        ask(&mut s, Request::SetEnabled { enabled: false });
        assert!(instance(&s).is_none());
        let st = ask(&mut s, Request::SetEnabled { enabled: true });
        assert!(!Arc::ptr_eq(&first, &instance(&s).unwrap()));
        assert!(st.scripts.is_empty() && st.script.unwrap().metadata.is_some());
    }

    #[test]
    fn clients_learn_that_the_engine_has_stopped_a_script() {
        let (dir, mut s) = prepared();
        let mut engine = s.connect_engine();
        for (code, at_once) in [
            ("@init\nwhile(1);\n@sample\n1;", true),
            ("@sample\nwhile(1);", false),
        ] {
            let file = dir.path().join("Slow.eel");
            std::fs::write(&file, code).unwrap();
            let import = Request::ImportScript {
                path: file.to_str().unwrap().into(),
            };
            let st = ask(&mut s, import);
            assert_eq!(st.script.unwrap().error.is_some(), at_once);
            engine.process(48_000.0, 9600, |_| [0.5; 2], |_, _| {});
            s.respond(Request::Poll).unwrap();
            let after = state(&mut s);
            assert!(after.revision > st.revision);
            let error = after.script.clone().unwrap().error.unwrap();
            assert_eq!(error.kind, ErrorKind::TooSlow);
            // Only once.
            s.respond(Request::Poll).unwrap();
            assert_eq!(state(&mut s), after);
        }
    }

    #[test]
    fn effects_belong_to_profiles() {
        let (dir, mut s) = prepared();
        let mut preset = sound(3.0);
        preset.effects.crossfeed.enabled = true;
        preset.effects.graphic.gains = vec![1.5; 10];
        let save = Request::SaveProfile {
            name: "Fx".into(),
            preset: preset.clone(),
            replace: false,
        };
        assert_eq!(ask(&mut s, save).preset, preset);
        assert_eq!(ask(&mut s, select("A")).preset, sound(1.0));
        assert_eq!(ask(&mut s, select("Fx")).preset, preset);
        // Profiles without effects stay as they were in earlier versions.
        let text = std::fs::read_to_string(dir.path().join("profiles/A.toml")).unwrap();
        assert!(!text.contains("effects"), "{text}");
    }

    #[test]
    fn factory_presets_are_selected_changed_and_copied_like_profiles() {
        const BASS: &str = "factory/bass-boost";
        let bass = &factory::find(BASS).unwrap().preset;
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(&dir);
        plug(&mut s, &[JACK, BUDS], Some(JACK));
        // Nothing has been saved yet.
        let st = ask(&mut s, select(BASS));
        assert_eq!((&st.preset, st.profile.as_deref()), (bass, Some(BASS)));
        assert!(!st.modified && st.profiles.is_empty());
        assert!(ask(&mut s, Request::SetPreset { preset: sound(3.0) }).modified);
        assign(&mut s, BUDS, Some("factory/vocal"));
        s.save().unwrap();

        // Both survive a restart, and the original is still there.
        let mut s = open(&dir);
        let st = state(&mut s);
        assert_eq!(
            (&st.preset, st.profile.as_deref()),
            (&sound(3.0), Some(BASS))
        );
        assert!(st.modified);
        let copy = Request::SaveProfile {
            name: "My bass".into(),
            preset: st.preset,
            replace: false,
        };
        let st = ask(&mut s, copy);
        assert_eq!(st.profile.as_deref(), Some("My bass"));
        assert_eq!(st.profiles, ["My bass"]);
        assert_eq!(&ask(&mut s, select(BASS)).preset, bass);
        plug(&mut s, &[BUDS], Some(BUDS));
        assert_eq!(state(&mut s).profile.as_deref(), Some("factory/vocal"));
    }

    #[test]
    fn without_automatic_switching_all_devices_share_one_sound() {
        let (dir, mut s) = prepared();
        plug(&mut s, &[JACK, BUDS], Some(JACK));
        assign(&mut s, BUDS, Some("B"));
        let auto = |enabled| Request::SetAutoSwitch { enabled };
        let st = ask(&mut s, auto(false));
        assert!(!st.auto_switch);

        plug(&mut s, &[JACK, BUDS], Some(BUDS));
        let st = state(&mut s);
        assert_eq!((st.preset, st.profile), (sound(9.0), None));
        // Assignments are kept and can still be changed, silently.
        assert_eq!(st.devices[1].profile.as_deref(), Some("B"));
        assert_eq!(assign(&mut s, BUDS, Some("A")).preset, sound(9.0));
        assert_eq!(ask(&mut s, select("B")).preset, sound(2.0));
        s.save().unwrap();

        // It stays off after a restart, and turning it on takes effect at once.
        let mut s = open(&dir);
        plug(&mut s, &[BUDS], Some(BUDS));
        assert_eq!(state(&mut s).preset, sound(2.0));
        assert_eq!(ask(&mut s, auto(true)).preset, sound(1.0));
    }

    #[test]
    fn comparing_reaches_the_engine_and_the_clients() {
        let (_dir, mut s) = prepared();
        let mut engine = s.connect_engine();
        let mut level = || {
            let mut last = 0.0;
            for _ in 0..20 {
                engine.process(48_000.0, 4800, |_| [0.5; 2], |_, [l, _]| last = l);
            }
            last
        };
        let processed = level();
        let revision = state(&mut s).revision;
        let st = ask(&mut s, Request::SetCompare { enabled: true });
        assert!(st.compare && st.revision > revision);
        // A constant has no loudness, so the original stays at its own level.
        assert!(level() > processed);
        assert!(!ask(&mut s, Request::SetCompare { enabled: false }).compare);
        assert_eq!(level(), processed);
    }

    #[test]
    fn revision_changes_exactly_when_the_state_does() {
        let (_dir, mut s) = prepared();
        let before = state(&mut s);
        plug(&mut s, &[JACK], Some(JACK));
        s.respond(Request::Poll).unwrap();
        assert_eq!(state(&mut s), before);
        plug(&mut s, &[JACK, BUDS], Some(JACK));
        assert!(state(&mut s).revision > before.revision);
    }
}
