// SPDX-License-Identifier: GPL-3.0-or-later
//! Settings and profiles as TOML files below `~/.config/koondsp`.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

use koondsp_core::Preset;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("\"{0}\" is not a valid profile name")]
    InvalidName(String),
    #[error("there already is a profile named \"{0}\"")]
    NameTaken(String),
    #[error("there is no profile named \"{0}\"")]
    NotFound(String),
    #[error("the settings contain invalid filter values")]
    InvalidPreset,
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
        let profiles = dir.join("profiles");
        fs::create_dir_all(&profiles).map_err(io_error(&profiles))?;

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

    /// Profile names in alphabetical order.
    pub fn profiles(&self) -> Result<Vec<String>, StoreError> {
        let dir = self.dir.join("profiles");
        let mut names = Vec::new();
        for entry in fs::read_dir(&dir).map_err(io_error(&dir))? {
            let name = entry.map_err(io_error(&dir))?.file_name();
            if let Some(name) = name.to_str().and_then(|n| n.strip_suffix(".toml"))
                && is_valid_name(name)
            {
                names.push(name.to_owned());
            }
        }
        names.sort_by_key(|n| n.to_lowercase());
        Ok(names)
    }

    pub fn load_profile(&self, name: &str) -> Result<Preset, StoreError> {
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
        let path = self.profile_path(name)?;
        fs::remove_file(&path).map_err(|source| match source.kind() {
            io::ErrorKind::NotFound => StoreError::NotFound(name.to_owned()),
            _ => StoreError::Io { path, source },
        })
    }

    fn profile_path(&self, name: &str) -> Result<PathBuf, StoreError> {
        if is_valid_name(name) {
            Ok(self.dir.join("profiles").join(format!("{name}.toml")))
        } else {
            Err(StoreError::InvalidName(name.to_owned()))
        }
    }
}

/// Names double as file names, so they must not be able to leave the profile directory.
fn is_valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && name.trim() == name
        && !name.starts_with('.')
        && !name.contains(|c: char| c == '/' || c.is_control())
}

pub fn validate(preset: &Preset) -> Result<(), StoreError> {
    let ok = preset.preamp_db.is_finite() && preset.filters.iter().all(|f| f.is_valid());
    if ok {
        Ok(())
    } else {
        Err(StoreError::InvalidPreset)
    }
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
    let text = toml::to_string_pretty(value)?;
    let temporary = path.with_extension("toml.tmp");
    fs::write(&temporary, text).map_err(io_error(&temporary))?;
    fs::rename(&temporary, path).map_err(io_error(path))
}

fn io_error(path: &Path) -> impl FnOnce(io::Error) -> StoreError {
    let path = path.to_owned();
    move |source| StoreError::Io { path, source }
}

#[cfg(test)]
mod tests {
    use super::*;
    use koondsp_core::{Filter, FilterKind};

    fn preset() -> Preset {
        Preset {
            preamp_db: -4.5,
            filters: vec![Filter::new(FilterKind::Peaking, 2500.0, 4.5, 1.4)],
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
