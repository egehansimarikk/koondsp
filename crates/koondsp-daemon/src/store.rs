// SPDX-License-Identifier: GPL-3.0-or-later
//! Settings and profiles as TOML files, and impulse responses as WAV files, all of them below
//! `~/.config/koondsp`.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

use koondsp_core::{
    Preset, factory,
    impulse::{Impulse, ImpulseError},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use thiserror::Error;

/// Larger files cannot be impulse responses.
const MAX_IMPULSE_SIZE: u64 = 256 * 1024 * 1024;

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
    #[error(transparent)]
    Impulse(#[from] ImpulseError),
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
    pub enabled: bool,
    /// Sound for all devices without an assigned profile.
    pub general: General,
    /// Devices with an assigned profile, by [`Device::id`](koondsp_ipc::Device::id).
    pub devices: BTreeMap<String, Assignment>,
}

impl Default for Persistent {
    fn default() -> Self {
        Self {
            enabled: true,
            general: General::default(),
            devices: BTreeMap::new(),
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
        for name in ["profiles", "impulses"] {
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
        let preset = read(&self.profile_path(name)?)?
            .ok_or_else(|| StoreError::NotFound(name.to_owned()))?;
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
        if !replace && path.exists() {
            return Err(StoreError::NameTaken(name.to_owned()));
        }
        write(&path, preset)
    }

    pub fn rename_profile(&self, from: &str, to: &str) -> Result<(), StoreError> {
        let (old, new) = (self.profile_path(from)?, self.profile_path(to)?);
        if !old.exists() {
            return Err(StoreError::NotFound(from.to_owned()));
        }
        if new.exists() && from != to {
            return Err(StoreError::NameTaken(to.to_owned()));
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
        let metadata = fs::metadata(source).map_err(io_error(source))?;
        if !metadata.is_file() || metadata.len() > MAX_IMPULSE_SIZE {
            return Err(io_error(source)(io::ErrorKind::InvalidInput.into()));
        }
        let content = fs::read(source).map_err(io_error(source))?;
        Impulse::read(content.as_slice())?;

        let stem = source.file_stem().unwrap_or_default().to_string_lossy();
        let stem = stem.trim().trim_start_matches('.');
        for number in 1.. {
            let name = match number {
                1 => stem.to_owned(),
                _ => format!("{stem} ({number})"),
            };
            let path = self.impulse_path(&name)?;
            if !path.exists() {
                write_bytes(&path, &content)?;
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

/// Names double as file names, so they must not be able to leave their directory.
fn is_valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && name.trim() == name
        && !name.starts_with('.')
        && !name.contains(|c: char| c == '/' || c.is_control())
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
        let state = Persistent {
            enabled: false,
            general: General {
                profile: Some("A".into()),
                preset: preset(),
            },
            devices: BTreeMap::from([(
                "alsa_output.pci-0000_00_1f.3.analog-stereo#headphones".into(),
                Assignment {
                    label: "Kulaklık".into(),
                    profile: "B".into(),
                    unsaved: Some(preset()),
                },
            )]),
        };
        store.write_state(&state).unwrap();
        assert_eq!(Store::open(dir.path().into()).unwrap().1, state);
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
        fs::write(dir.path().join("state.toml"), "enabled = maybe").unwrap();
        let (_, state) = Store::open(dir.path().into()).unwrap();
        assert_eq!(state, Persistent::default());
        assert!(dir.path().join("state.toml.bad").exists());
    }
}
