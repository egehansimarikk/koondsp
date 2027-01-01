// SPDX-License-Identifier: GPL-3.0-or-later
//! Settings and profiles as TOML files, impulse responses as WAV files and scripts as EEL files, all
//! of them below `~/.config/koondsp`.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

use koondsp_core::{
    Preset, factory,
    impulse::{Impulse, ImpulseError},
    name,
    player::Library,
    profile::{Document, NewerSchema},
};
use koondsp_liveprog::{ErrorKind, Program, builtin};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use thiserror::Error;

/// Larger files cannot be impulse responses.
const MAX_IMPULSE_SIZE: u64 = 256 * 1024 * 1024;
/// Larger files cannot be scripts.
const MAX_SCRIPT_SIZE: u64 = 1024 * 1024;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("\"{0}\" is not a valid name")]
    InvalidName(String),
    #[error("the name is already taken: \"{0}\"")]
    NameTaken(String),
    #[error("there is nothing named \"{0}\"")]
    NotFound(String),
    #[error("the settings contain invalid filter values")]
    InvalidPreset,
    #[error("the profile \"{name}\" cannot be used: {source}")]
    Newer { name: String, source: NewerSchema },
    #[error(transparent)]
    Impulse(#[from] ImpulseError),
    #[error("the file is not a script")]
    NoScript,
    #[error("{path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("{path}: {source}")]
    Corrupt {
        path: PathBuf,
        source: Box<toml::de::Error>,
    },
    #[error(transparent)]
    Serialize(#[from] toml::ser::Error),
}

/// Everything that must survive a restart, apart from the profiles.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Persistent {
    /// Whether sound is processed. Version 0.1.0 called this `enabled`.
    #[serde(alias = "enabled")]
    pub dsp_enabled: bool,
    /// Whether devices with an assigned profile switch to it. New in 0.1.2.
    pub auto_switch: bool,
    /// Sound for all devices without an assigned profile.
    pub general: General,
    /// Devices with an assigned profile, by [`Device::id`](koondsp_ipc::Device::id).
    pub devices: BTreeMap<String, Assignment>,
    /// Outputs for which the user has turned the calibration of the speakers on or off, by
    /// [`Device::id`](koondsp_ipc::Device::id). All others decide by themselves. New in 0.1.2.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub calibration: BTreeMap<String, bool>,
}

impl Default for Persistent {
    fn default() -> Self {
        Self {
            dsp_enabled: true,
            auto_switch: true,
            general: General::default(),
            devices: BTreeMap::new(),
            calibration: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct General {
    pub profile: Option<String>,
    pub preset: Preset,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Assignment {
    pub label: String,
    pub profile: String,
    /// Changes made while the device was in use that have not been saved to the profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsaved: Option<Preset>,
}

#[derive(Debug)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    /// Opens the store, creating its directories, and reads the last state. A damaged state file
    /// is set aside as `state.toml.bad`, so that it can neither block the service nor be lost.
    pub fn open(dir: PathBuf) -> Result<(Self, Persistent), StoreError> {
        for name in ["profiles", "impulses", "liveprog"] {
            let dir = dir.join(name);
            fs::create_dir_all(&dir).map_err(io_error(&dir))?;
        }

        let path = dir.join("state.toml");
        let state = match read(&path) {
            Ok(state) => state.unwrap_or_default(),
            Err(e @ StoreError::Corrupt { .. }) => {
                eprintln!("koondsp-daemon: {e}; using defaults");
                let backup = dir.join("state.toml.bad");
                fs::rename(&path, &backup).map_err(io_error(&path))?;
                Persistent::default()
            }
            Err(e) => return Err(e),
        };
        Ok((Self { dir }, state))
    }

    pub fn write_state(&self, state: &Persistent) -> Result<(), StoreError> {
        write(&self.dir.join("state.toml"), state)
    }

    /// Names of the profiles that the user has saved, in alphabetical order.
    pub fn profiles(&self) -> Result<Vec<String>, StoreError> {
        self.names("profiles", ".toml")
    }

    fn names(&self, dir: &str, extension: &str) -> Result<Vec<String>, StoreError> {
        let dir = self.dir.join(dir);
        let mut names = Vec::new();
        for entry in fs::read_dir(&dir).map_err(io_error(&dir))? {
            let name = entry.map_err(io_error(&dir))?.file_name();
            if let Some(name) = name.to_str().and_then(|n| n.strip_suffix(extension))
                && is_valid_name(name)
            {
                names.push(name.to_owned());
            }
        }
        names.sort_by_key(|n| n.to_lowercase());
        Ok(names)
    }

    /// Loads a saved profile or a factory preset. The latter can be neither replaced, renamed nor
    /// deleted, because their names are not valid as file names.
    pub fn load_profile(&self, name: &str) -> Result<Preset, StoreError> {
        if factory::is_factory(name) {
            return factory::find(name)
                .map(|factory| factory.preset.clone())
                .ok_or_else(|| StoreError::NotFound(name.to_owned()));
        }
        let document: Document = read(&self.profile_path(name)?)?
            .ok_or_else(|| StoreError::NotFound(name.to_owned()))?;
        let preset = document.into_preset().map_err(|source| StoreError::Newer {
            name: name.to_owned(),
            source,
        })?;
        validate(&preset)?;
        Ok(preset)
    }

    pub fn save_profile(
        &self,
        name: &str,
        preset: &Preset,
        replace: bool,
    ) -> Result<(), StoreError> {
        validate(preset)?;
        let path = self.profile_path(name)?;
        if !path.exists() {
            check_new_name(name)?;
        } else if !replace {
            return Err(StoreError::NameTaken(name.to_owned()));
        }
        write(&path, &Document::new(preset.clone()))
    }

    pub fn rename_profile(&self, from: &str, to: &str) -> Result<(), StoreError> {
        let (old, new) = (self.profile_path(from)?, self.profile_path(to)?);
        if !old.exists() {
            return Err(StoreError::NotFound(from.to_owned()));
        }
        if from != to {
            check_new_name(to)?;
            if new.exists() {
                return Err(StoreError::NameTaken(to.to_owned()));
            }
        }
        fs::rename(&old, new).map_err(io_error(&old))
    }

    pub fn delete_profile(&self, name: &str) -> Result<(), StoreError> {
        remove(name, self.profile_path(name)?)
    }

    /// Names of the impulse responses in alphabetical order.
    pub fn impulses(&self) -> Result<Vec<String>, StoreError> {
        self.names("impulses", ".wav")
    }

    pub fn load_impulse(&self, name: &str) -> Result<Impulse, StoreError> {
        let path = self.impulse_path(name)?;
        match fs::File::open(&path) {
            Ok(file) => Ok(Impulse::read(io::BufReader::new(file))?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                Err(StoreError::NotFound(name.to_owned()))
            }
            Err(source) => Err(StoreError::Io { path, source }),
        }
    }

    /// Copies a WAV file into the collection and returns its name there.
    pub fn import_impulse(&self, source: &Path) -> Result<String, StoreError> {
        let content = read_limited(source, MAX_IMPULSE_SIZE)?;
        Impulse::read(content.as_slice())?;
        self.import(source, &content, |name| self.impulse_path(name))
    }

    /// Writes content under the name of the file it came from, and returns the name. If that is
    /// taken by something else, a number is added.
    fn import(
        &self,
        source: &Path,
        content: &[u8],
        path: impl Fn(&str) -> Result<PathBuf, StoreError>,
    ) -> Result<String, StoreError> {
        let stem = source.file_stem().unwrap_or_default().to_string_lossy();
        let stem = name::to_portable(&stem);
        for number in 1.. {
            let name = match number {
                1 => stem.clone(),
                _ => format!("{stem} ({number})"),
            };
            let path = path(&name)?;
            if !path.exists() {
                write_bytes(&path, content)?;
                return Ok(name);
            }
            // Importing the same file again must not fill up the collection.
            if fs::read(&path).is_ok_and(|existing| existing == content) {
                return Ok(name);
            }
        }
        unreachable!("there are more numbers than files")
    }

    pub fn delete_impulse(&self, name: &str) -> Result<(), StoreError> {
        remove(name, self.impulse_path(name)?)
    }

    /// Names of the user's scripts in alphabetical order.
    pub fn scripts(&self) -> Result<Vec<String>, StoreError> {
        self.names("liveprog", ".eel")
    }

    /// Reads the text of a script of the user or of a built-in one.
    pub fn load_script(&self, name: &str) -> Result<String, StoreError> {
        if builtin::is_builtin(name) {
            return builtin::find(name)
                .map(|script| script.source.to_owned())
                .ok_or_else(|| StoreError::NotFound(name.to_owned()));
        }
        let content = read_limited(&self.script_path(name)?, MAX_SCRIPT_SIZE)?;
        // Old scripts may have comments in other encodings.
        Ok(String::from_utf8_lossy(&content).into_owned())
    }

    /// Copies a script into the collection and returns its name there. Mistakes in it are no
    /// obstacle, because they can be corrected there as well.
    pub fn import_script(&self, source: &Path) -> Result<String, StoreError> {
        let content = read_limited(source, MAX_SCRIPT_SIZE)?;
        let text = String::from_utf8_lossy(&content);
        if Program::compile(&text).is_err_and(|e| e.kind == ErrorKind::NoSample) {
            return Err(StoreError::NoScript);
        }
        self.import(source, &content, |name| self.script_path(name))
    }

    pub fn delete_script(&self, name: &str) -> Result<(), StoreError> {
        remove(name, self.script_path(name)?)
    }

    fn script_path(&self, name: &str) -> Result<PathBuf, StoreError> {
        self.path("liveprog", name, "eel")
    }

    fn impulse_path(&self, name: &str) -> Result<PathBuf, StoreError> {
        self.path("impulses", name, "wav")
    }

    fn profile_path(&self, name: &str) -> Result<PathBuf, StoreError> {
        self.path("profiles", name, "toml")
    }

    fn path(&self, dir: &str, name: &str, extension: &str) -> Result<PathBuf, StoreError> {
        if is_valid_name(name) {
            Ok(self.dir.join(dir).join(format!("{name}.{extension}")))
        } else {
            Err(StoreError::InvalidName(name.to_owned()))
        }
    }
}

impl Library for Store {
    fn impulse(&self, name: &str) -> Option<Impulse> {
        self.load_impulse(name)
            .inspect_err(|e| eprintln!("koondsp-daemon: cannot use impulse response: {e}"))
            .ok()
    }

    fn script(&self, name: &str) -> Option<String> {
        self.load_script(name)
            .inspect_err(|e| eprintln!("koondsp-daemon: cannot use script: {e}"))
            .ok()
    }
}

fn read_limited(path: &Path, limit: u64) -> Result<Vec<u8>, StoreError> {
    let metadata = fs::metadata(path).map_err(io_error(path))?;
    if !metadata.is_file() || metadata.len() > limit {
        return Err(io_error(path)(io::ErrorKind::InvalidInput.into()));
    }
    fs::read(path).map_err(io_error(path))
}

/// Names double as file names, so they must not be able to leave their directory.
fn is_valid_name(name: &str) -> bool {
    if cfg!(windows) {
        name::is_portable(name)
    } else {
        // Older versions have allowed names that are impossible on Windows.
        name::is_safe(name)
    }
}

/// What is created now has to be possible on every system.
fn check_new_name(name: &str) -> Result<(), StoreError> {
    if name::is_portable(name) {
        Ok(())
    } else {
        Err(StoreError::InvalidName(name.to_owned()))
    }
}

pub fn validate(preset: &Preset) -> Result<(), StoreError> {
    if preset.is_valid() {
        Ok(())
    } else {
        Err(StoreError::InvalidPreset)
    }
}

fn remove(name: &str, path: PathBuf) -> Result<(), StoreError> {
    fs::remove_file(&path).map_err(|source| match source.kind() {
        io::ErrorKind::NotFound => StoreError::NotFound(name.to_owned()),
        _ => StoreError::Io { path, source },
    })
}

fn read<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, StoreError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_error(path)(e)),
    };
    toml::from_str(&text)
        .map(Some)
        .map_err(|source| StoreError::Corrupt {
            path: path.to_owned(),
            source: Box::new(source),
        })
}

/// Replaces the file in one step, so that a crash cannot leave a half-written one behind.
fn write<T: Serialize>(path: &Path, value: &T) -> Result<(), StoreError> {
    write_bytes(path, toml::to_string_pretty(value)?.as_bytes())
}

fn write_bytes(path: &Path, content: &[u8]) -> Result<(), StoreError> {
    let temporary = path.with_added_extension("tmp");
    fs::write(&temporary, content).map_err(io_error(&temporary))?;
    fs::rename(&temporary, path).map_err(io_error(path))
}

fn io_error(path: &Path) -> impl FnOnce(io::Error) -> StoreError {
    let path = path.to_owned();
    move |source| StoreError::Io { path, source }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use koondsp_core::{Filter, FilterKind};

    fn preset() -> Preset {
        Preset {
            preamp_db: -4.5,
            filters: vec![Filter::new(FilterKind::Peaking, 2500.0, 4.5, 1.4)],
            ..Preset::default()
        }
    }

    #[test]
    fn state_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let (store, state) = Store::open(dir.path().into()).unwrap();
        assert_eq!(state, Persistent::default());
        let mut everything = preset();
        let effects = &mut everything.effects;
        effects.reverb.enabled = true;
        effects.compressor.enabled = true;
        effects.tube.drive = 0.1 + 0.2;
        effects.ddc.sections_44100 = vec![[1.0, 0.0, 0.0, -1.0 / 3.0, 0.0]; 3];
        effects.liveprog.script = Some("builtin/hadamVerb".into());
        effects.liveprog.values = BTreeMap::from([("mix".into(), 12.5)]);
        effects.studio.mode = "Music".into();
        effects.studio.surround = Some(0.35);
        let state = Persistent {
            dsp_enabled: false,
            auto_switch: false,
            general: General {
                profile: Some("A".into()),
                preset: everything,
            },
            devices: BTreeMap::from([(
                "alsa_output.pci-0000_00_1f.3.analog-stereo#headphones".into(),
                Assignment {
                    label: "Kulaklık".into(),
                    profile: "B".into(),
                    unsaved: Some(preset()),
                },
            )]),
            calibration: BTreeMap::from([("card#speaker".into(), false)]),
        };
        store.write_state(&state).unwrap();
        assert_eq!(Store::open(dir.path().into()).unwrap().1, state);
    }

    #[test]
    fn a_fresh_installation_processes_sound() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Store::open(dir.path().into()).unwrap().1.dsp_enabled);
    }

    #[test]
    fn sound_switched_off_in_version_0_1_0_stays_off() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("state.toml"), "enabled = false").unwrap();
        assert!(!Store::open(dir.path().into()).unwrap().1.dsp_enabled);
    }

    #[test]
    fn state_of_version_0_1_1_keeps_its_devices_and_switches_by_itself() {
        let dir = tempfile::tempdir().unwrap();
        let text = "dsp_enabled = true\n\n[general]\n\n[general.preset]\npreamp_db = -3.0\n\
                    filters = []\n\n[devices.\"bluez_output.AA\"]\nlabel = \"Buds\"\n\
                    profile = \"B\"\n";
        fs::write(dir.path().join("state.toml"), text).unwrap();
        let state = Store::open(dir.path().into()).unwrap().1;
        assert!(state.auto_switch);
        assert_eq!(state.general.preset.preamp_db, -3.0);
        assert_eq!(state.devices["bluez_output.AA"].profile, "B");
    }

    #[test]
    fn profiles_can_be_saved_listed_loaded_and_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = Store::open(dir.path().into()).unwrap();
        store
            .save_profile("Kulaklık v1.2", &preset(), false)
            .unwrap();
        store.save_profile("blessing", &preset(), false).unwrap();
        assert_eq!(store.profiles().unwrap(), ["blessing", "Kulaklık v1.2"]);
        assert_eq!(store.load_profile("Kulaklık v1.2").unwrap(), preset());

        // Neither saving nor renaming may overwrite another profile by accident.
        for result in [
            store.save_profile("blessing", &Preset::default(), false),
            store.rename_profile("Kulaklık v1.2", "blessing"),
        ] {
            assert!(matches!(result, Err(StoreError::NameTaken(_))));
        }
        assert_eq!(store.load_profile("blessing").unwrap(), preset());
        store
            .save_profile("blessing", &Preset::default(), true)
            .unwrap();
        assert_eq!(store.load_profile("blessing").unwrap(), Preset::default());
        store.rename_profile("Kulaklık v1.2", "Kulaklık").unwrap();
        assert_eq!(store.profiles().unwrap(), ["blessing", "Kulaklık"]);
        assert!(matches!(
            store.rename_profile("gone", "x"),
            Err(StoreError::NotFound(_))
        ));

        store.delete_profile("blessing").unwrap();
        assert!(matches!(
            store.load_profile("blessing"),
            Err(StoreError::NotFound(_))
        ));
        assert!(matches!(
            store.delete_profile("blessing"),
            Err(StoreError::NotFound(_))
        ));
    }

    #[test]
    fn factory_presets_are_available_without_files_and_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = Store::open(dir.path().into()).unwrap();
        // A profile of the user may have the same name as the one shown for a factory preset.
        store.save_profile("Bass Boost", &preset(), false).unwrap();
        for factory in factory::presets() {
            let id = &factory.id;
            assert_eq!(store.load_profile(id).unwrap(), factory.preset);
            for result in [
                store.save_profile(id, &preset(), true),
                store.rename_profile(id, "x"),
                store.rename_profile("Bass Boost", id),
                store.delete_profile(id),
            ] {
                assert!(matches!(result, Err(StoreError::InvalidName(_))), "{id}");
            }
        }
        assert_eq!(store.load_profile("Bass Boost").unwrap(), preset());
        assert_eq!(store.profiles().unwrap(), ["Bass Boost"]);
        assert!(matches!(
            store.load_profile("factory/gone"),
            Err(StoreError::NotFound(_))
        ));
    }

    #[test]
    fn names_cannot_escape_the_profile_directory() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = Store::open(dir.path().into()).unwrap();
        for name in [
            "",
            "../state",
            "/etc/passwd",
            "a/b",
            ".hidden",
            "a\nb",
            " a",
        ] {
            assert!(
                matches!(
                    store.save_profile(name, &preset(), true),
                    Err(StoreError::InvalidName(_))
                ),
                "{name:?}"
            );
        }
    }

    #[test]
    fn profile_files_are_portable() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = Store::open(dir.path().into()).unwrap();
        let file = |name: &str| dir.path().join(format!("profiles/{name}.toml"));
        let mut sound = preset();
        sound.effects.convolver.impulse = Some("C:\\Users\\a\\Room.wav".into());
        store.save_profile("New", &sound, false).unwrap();
        let text = fs::read_to_string(file("New")).unwrap();
        assert!(text.starts_with("schema_version = 1\n"), "{text}");
        assert!(!text.contains("Users"), "{text}");
        sound.effects.convolver.impulse = Some("Room".into());
        assert_eq!(store.load_profile("New").unwrap(), sound);

        // As version 0.1.2 has written it, with an integer where a person has edited it
        let text = "preamp_db = -3\n\n[[filters]]\nkind = \"peaking\"\nfreq = 1000.0\n\
                    gain_db = 2.0\nq = 1.0\n\n[effects.bass]\nenabled = true\n";
        fs::write(file("Old"), text).unwrap();
        let old = store.load_profile("Old").unwrap();
        assert_eq!((old.preamp_db, old.filters.len()), (-3.0, 1));
        assert!(old.effects.bass.enabled);

        let newer = "schema_version = 2\npreamp_db = -3.0\n";
        fs::write(file("Newer"), newer).unwrap();
        let result = store.load_profile("Newer");
        assert!(matches!(result, Err(StoreError::Newer { .. })));
        assert_eq!(fs::read_to_string(file("Newer")).unwrap(), newer);
    }

    #[test]
    fn new_names_are_portable_and_old_ones_stay_usable() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = Store::open(dir.path().join("config")).unwrap();
        for name in ["Room: large", "..\\state", "CON", "COM1.old", "End."] {
            let result = store.save_profile(name, &preset(), true);
            assert!(matches!(result, Err(StoreError::InvalidName(_))), "{name}");
        }
        store.save_profile("A", &preset(), false).unwrap();
        let result = store.rename_profile("A", "A?");
        assert!(matches!(result, Err(StoreError::InvalidName(_))));
        let source = dir.path().join("Genis.wav");
        fs::write(&source, wav(8192)).unwrap();
        assert_eq!(store.import_impulse(&source).unwrap(), "Genis");

        // Windows cannot have such files in the first place.
        #[cfg(unix)]
        {
            let old = dir.path().join("config/profiles/Room: large.toml");
            fs::write(&old, "preamp_db = -1.0").unwrap();
            assert_eq!(store.load_profile("Room: large").unwrap().preamp_db, -1.0);
            store.save_profile("Room: large", &preset(), true).unwrap();
            assert_eq!(store.load_profile("Room: large").unwrap(), preset());
            store.rename_profile("Room: large", "Room").unwrap();
            assert!(!old.exists());

            let source = dir.path().join("Hall: big.wav");
            fs::write(&source, wav(4096)).unwrap();
            assert_eq!(store.import_impulse(&source).unwrap(), "Hall_ big");
            assert_eq!(store.import_impulse(&source).unwrap(), "Hall_ big");
        }
    }

    /// Mono, 16 bit, with one sample that is not zero.
    pub fn wav(sample: i16) -> Vec<u8> {
        let mut wav = b"RIFF\x26\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0".to_vec();
        wav.extend(48_000_u32.to_le_bytes());
        wav.extend(96_000_u32.to_le_bytes());
        wav.extend(b"\x02\0\x10\0data\x02\0\0\0");
        wav.extend(sample.to_le_bytes());
        wav
    }

    #[test]
    fn impulse_responses_are_copied_listed_and_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = Store::open(dir.path().join("config")).unwrap();
        let source = dir.path().join("Büyük oda.wav");
        fs::write(&source, wav(16_384)).unwrap();
        assert_eq!(store.import_impulse(&source).unwrap(), "Büyük oda");
        assert_eq!(store.import_impulse(&source).unwrap(), "Büyük oda");
        // Another file of the same name must not replace the first one.
        fs::write(&source, wav(8192)).unwrap();
        assert_eq!(store.import_impulse(&source).unwrap(), "Büyük oda (2)");
        fs::remove_file(&source).unwrap();
        assert_eq!(store.impulses().unwrap(), ["Büyük oda", "Büyük oda (2)"]);
        let impulse = store.load_impulse("Büyük oda").unwrap();
        assert_eq!(impulse.channels(), [[0.5]]);

        store.delete_impulse("Büyük oda").unwrap();
        for result in [
            store.delete_impulse("Büyük oda"),
            store.load_impulse("Büyük oda").map(|_| ()),
        ] {
            assert!(matches!(result, Err(StoreError::NotFound(_))));
        }
        fs::write(&source, "no sound").unwrap();
        assert!(matches!(
            store.import_impulse(&source),
            Err(StoreError::Impulse(_))
        ));
        assert!(matches!(
            store.import_impulse(dir.path()),
            Err(StoreError::Io { .. })
        ));
        assert!(matches!(
            store.load_impulse("../config"),
            Err(StoreError::InvalidName(_))
        ));
    }

    #[test]
    fn scripts_are_copied_listed_and_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = Store::open(dir.path().join("config")).unwrap();
        let source = dir.path().join("Genişlik.eel");
        fs::write(&source, "@sample\nspl0 = spl1;").unwrap();
        assert_eq!(store.import_script(&source).unwrap(), "Genişlik");
        assert_eq!(store.import_script(&source).unwrap(), "Genişlik");
        // With a mistake and an old encoding, but still a script
        fs::write(&source, b"// \xfe\n@sample\nspl0 = ;").unwrap();
        assert_eq!(store.import_script(&source).unwrap(), "Genişlik (2)");
        assert_eq!(store.scripts().unwrap(), ["Genişlik", "Genişlik (2)"]);
        assert!(store.load_script("Genişlik").unwrap().contains("spl1"));

        fs::write(&source, "Dear diary").unwrap();
        let result = store.import_script(&source);
        assert!(matches!(result, Err(StoreError::NoScript)));
        store.delete_script("Genişlik").unwrap();
        assert!(store.load_script("Genişlik").is_err());
        assert!(matches!(
            store.load_script("../state"),
            Err(StoreError::InvalidName(_))
        ));

        // Those that come with the application have no files.
        for script in builtin::scripts() {
            assert_eq!(store.load_script(script.id).unwrap(), script.source);
            assert!(matches!(
                store.delete_script(script.id),
                Err(StoreError::InvalidName(_))
            ));
        }
        assert!(matches!(
            store.load_script("builtin/gone"),
            Err(StoreError::NotFound(_))
        ));
    }

    #[test]
    fn invalid_filters_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = Store::open(dir.path().into()).unwrap();
        let mut bad = preset();
        bad.filters[0].q = 0.0;
        assert!(matches!(
            store.save_profile("bad", &bad, true),
            Err(StoreError::InvalidPreset)
        ));
    }

    #[test]
    fn a_damaged_state_file_is_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("state.toml"), "dsp_enabled = maybe").unwrap();
        let (_, state) = Store::open(dir.path().into()).unwrap();
        assert_eq!(state, Persistent::default());
        assert!(dir.path().join("state.toml.bad").exists());
    }
}
