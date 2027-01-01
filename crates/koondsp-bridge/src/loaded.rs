// SPDX-License-Identifier: GPL-3.0-or-later
//! Proof that an engine has been loaded for a device. Being registered does not mean that the
//! audio service really uses it.

use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::sound::{read_limited, write};

const MAX_SIZE: u64 = 64 * 1024;

/// Written by the engine when it is about to process sound.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Loaded {
    /// GUID of the device, with braces.
    pub endpoint: String,
    /// Of the engine.
    pub version: String,
    pub process: u32,
    pub sample_rate: u32,
    pub channels: u32,
    /// In seconds since 1970.
    pub time: u64,
}

impl Loaded {
    #[must_use]
    pub fn now(endpoint: &str, sample_rate: u32, channels: u32) -> Self {
        Self {
            endpoint: endpoint.to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            process: std::process::id(),
            sample_rate,
            channels,
            time: seconds(SystemTime::now()),
        }
    }

    /// # Errors
    /// Fails if the file cannot be written or the device has an impossible name.
    pub fn write(&self, dir: &Path) -> io::Result<()> {
        let path = path(dir, &self.endpoint).ok_or(io::ErrorKind::InvalidInput)?;
        write(&path, &serde_json::to_vec(self)?)
    }

    /// What the engine has last reported for this device.
    #[must_use]
    pub fn read(dir: &Path, endpoint: &str) -> Option<Self> {
        let content = read_limited(&path(dir, endpoint)?, MAX_SIZE).ok()?;
        let loaded: Self = serde_json::from_slice(&content).ok()?;
        loaded
            .endpoint
            .eq_ignore_ascii_case(endpoint)
            .then_some(loaded)
    }

    /// Forgets what was reported, so that the next report is a new one.
    ///
    /// # Errors
    /// Fails if there is a report that cannot be removed.
    pub fn forget(dir: &Path, endpoint: &str) -> io::Result<()> {
        match path(dir, endpoint).map(fs::remove_file) {
            Some(Err(e)) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// Whether this was written after that moment, give or take the second that is lost.
    #[must_use]
    pub fn is_since(&self, moment: SystemTime) -> bool {
        self.time >= seconds(moment)
    }
}

fn seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn path(dir: &Path, endpoint: &str) -> Option<PathBuf> {
    let name = endpoint.strip_prefix('{')?.strip_suffix('}')?;
    let is_plain = |c: char| c.is_ascii_hexdigit() || c == '-';
    (!name.is_empty() && name.len() <= 64 && name.chars().all(is_plain))
        .then(|| dir.join(format!("loaded-{}.json", name.to_ascii_lowercase())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const ENDPOINT: &str = "{0A1B2C3D-0000-4000-8000-00000000ABCD}";

    #[test]
    fn the_application_learns_what_was_loaded() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(Loaded::read(dir.path(), ENDPOINT), None);
        let before = SystemTime::now();
        let loaded = Loaded::now(ENDPOINT, 48_000, 2);
        loaded.write(dir.path()).unwrap();
        // Windows does not care about the case of a GUID.
        let read = Loaded::read(dir.path(), &ENDPOINT.to_lowercase()).unwrap();
        assert_eq!(read, loaded);
        assert!(read.is_since(before));
        assert!(!read.is_since(before + Duration::from_secs(60)));
        for _ in 0..2 {
            Loaded::forget(dir.path(), ENDPOINT).unwrap();
            assert_eq!(Loaded::read(dir.path(), ENDPOINT), None);
        }
    }

    #[test]
    fn names_cannot_leave_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        for endpoint in ["", "{}", "{../x}", "{a\\b}", "no braces"] {
            let loaded = Loaded::now(endpoint, 48_000, 2);
            assert!(loaded.write(dir.path()).is_err(), "{endpoint}");
        }
    }
}
