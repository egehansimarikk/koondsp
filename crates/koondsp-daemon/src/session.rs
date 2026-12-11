// SPDX-License-Identifier: GPL-3.0-or-later
//! Decides which sound applies: keeps the state, reacts to clients and device changes, and
//! passes the result on to the audio engine.
//!
//! There is one *general* sound and, for every device with an assigned profile, a separate one.
//! Whenever the output changes, the sound belonging to it takes effect. Because they are kept
//! apart, going back to another device brings back exactly what was set there.

use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use koondsp_core::{
    DEFAULT_SAMPLE_RATE, Preset,
    convolver::Kernel,
    engine::{self, Controls, Engine},
    impulse::Impulse,
};
use koondsp_ipc::{AudioStatus, Device, Meters, Request, Response, State};

use crate::store::{Assignment, Persistent, Store, StoreError, validate};

/// Polls within this time share one reading, so that several clients all see every peak.
const METER_INTERVAL: Duration = Duration::from_millis(25);

/// An output as reported by the audio backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    pub id: String,
    pub label: String,
}

/// The impulse response of the current preset. Kept, because preparing it takes time.
#[derive(Debug)]
struct Loaded {
    name: String,
    /// `None` if it cannot be read.
    content: Option<(Impulse, Arc<Kernel>)>,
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
    meters: Meters,
    meters_read: Option<Instant>,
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
            meters: Meters::default(),
            meters_read: None,
        };
        session.apply_sound_for_output();
        session
    }

    /// Creates an engine for a new connection to the audio server. It starts with the current
    /// sound and replaces any earlier one.
    pub fn connect_engine(&mut self) -> Engine {
        let (controls, engine) = engine::create();
        self.controls = Some(controls);
        self.update_engine();
        engine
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
        }
    }

    pub fn respond(&mut self, request: Request) -> Result<Response, StoreError> {
        match request {
            Request::Poll => {
                return Ok(Response::Live {
                    revision: self.revision,
                    meters: self.read_meters(),
                });
            }
            Request::GetState => {}
            Request::SetEnabled { enabled } => {
                self.persistent.enabled = enabled;
                self.changed();
            }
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
            enabled: self.persistent.enabled,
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
        })
    }

    /// Assignment of the device in use.
    fn active_assignment(&mut self) -> Option<&mut Assignment> {
        self.persistent.devices.get_mut(self.active.as_ref()?)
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
        let is_active = self.active.as_deref() == Some(device);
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
        if let Some(controls) = &mut self.controls {
            let content = self.impulse.as_ref().and_then(|l| l.content.as_ref());
            controls.set_kernel(content.map(|(_, kernel)| Arc::clone(kernel)));
            controls.set(&self.preset, self.persistent.enabled);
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
            self.meters = Meters {
                input: peaks.input,
                output: peaks.output,
            };
            self.meters_read = Some(Instant::now());
        }
        self.meters
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use koondsp_core::{Filter, FilterKind, factory};
    use tempfile::TempDir;

    const JACK: &str = "alsa#headphones";
    const BUDS: &str = "bluez_output.AA_BB";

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
