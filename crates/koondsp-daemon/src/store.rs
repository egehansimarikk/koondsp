// SPDX-License-Identifier: GPL-3.0-or-later
//! Settings and profiles as TOML files below `~/.config/koondsp`.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use koondsp_core::Preset;
use koondsp_ipc::DspState;
use serde::{Serialize, de::DeserializeOwned};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("\"{0}\" is not a valid profile name")]
    InvalidName(String),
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

#[derive(Debug)]
pub struct Store {
    dir: PathBuf,
    state: DspState,
}

impl Store {
    /// Opens the store, creating its directories. A damaged state file is set aside as
    /// `state.toml.bad`, so that it can neither block the service nor be lost.
    pub fn open(dir: PathBuf) -> Result<Self, StoreError> {
        let profiles = dir.join("profiles");
        fs::create_dir_all(&profiles).map_err(io_error(&profiles))?;

        let path = dir.join("state.toml");
        let state = match read(&path) {
            Ok(state) => state.unwrap_or_default(),
            Err(e @ StoreError::Corrupt { .. }) => {
                eprintln!("koondsp-daemon: {e}; using defaults");
                let backup = dir.join("state.toml.bad");
                fs::rename(&path, &backup).map_err(io_error(&path))?;
                DspState::default()
            }
            Err(e) => return Err(e),
        };
        Ok(Self { dir, state })
    }

    pub const fn state(&self) -> &DspState {
        &self.state
    }

    pub fn set_state(&mut self, state: DspState) -> Result<(), StoreError> {
        validate(&state.preset)?;
        if state != self.state {
            write(&self.dir.join("state.toml"), &state)?;
            self.state = state;
        }
        Ok(())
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

    pub fn save_profile(&self, name: &str, preset: &Preset) -> Result<(), StoreError> {
        validate(preset)?;
        write(&self.profile_path(name)?, preset)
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

fn validate(preset: &Preset) -> Result<(), StoreError> {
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
        let mut store = Store::open(dir.path().into()).unwrap();
        assert_eq!(store.state(), &DspState::default());
        let state = DspState {
            enabled: false,
            preset: preset(),
        };
        store.set_state(state.clone()).unwrap();
        assert_eq!(Store::open(dir.path().into()).unwrap().state(), &state);
    }

    #[test]
    fn profiles_can_be_saved_listed_loaded_and_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().into()).unwrap();
        store.save_profile("Kulaklık v1.2", &preset()).unwrap();
        store.save_profile("blessing", &preset()).unwrap();
        assert_eq!(store.profiles().unwrap(), ["blessing", "Kulaklık v1.2"]);
        assert_eq!(store.load_profile("Kulaklık v1.2").unwrap(), preset());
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
        let store = Store::open(dir.path().into()).unwrap();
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
                    store.save_profile(name, &preset()),
                    Err(StoreError::InvalidName(_))
                ),
                "{name:?}"
            );
        }
    }

    #[test]
    fn invalid_filters_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().into()).unwrap();
        let mut bad = preset();
        bad.filters[0].q = 0.0;
        assert!(matches!(
            store.save_profile("bad", &bad),
            Err(StoreError::InvalidPreset)
        ));
    }

    #[test]
    fn a_damaged_state_file_is_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("state.toml"), "enabled = maybe").unwrap();
        let store = Store::open(dir.path().into()).unwrap();
        assert_eq!(store.state(), &DspState::default());
        assert!(dir.path().join("state.toml.bad").exists());
    }
}
