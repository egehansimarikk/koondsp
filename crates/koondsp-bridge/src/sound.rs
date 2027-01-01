// SPDX-License-Identifier: GPL-3.0-or-later
//! Snapshot of everything that decides what is to be heard. It stays on disk, so that the sound
//! is the same while the application is closed.

use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

use koondsp_core::{Preset, impulse::Impulse, player, studio::OutputKind};
use serde::{Deserialize, Serialize};

const FILE: &str = "sound.json";
/// Rises with changes that an older engine would misread.
const SCHEMA: u32 = 1;
/// Larger files are not ours.
const MAX_SNAPSHOT_SIZE: u64 = 8 * 1024 * 1024;
const MAX_IMPULSE_SIZE: u64 = 64 * 1024 * 1024;

const IMPULSE_PREFIX: &str = "impulse-";
const IMPULSE_EXTENSION: &str = "bin";
const IMPULSE_MAGIC: [u8; 4] = *b"KNIR";
/// Magic, sample rate, number of channels, frames per channel.
const IMPULSE_HEADER: usize = 16;

/// What the engine reads.
///
/// In the preset, the names of the impulse response and of the script contain a hash of their
/// content. Whoever keeps them by name therefore loads them again exactly when they change.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub schema: u32,
    /// Of [`Live`](crate::live::Live), once this has been announced.
    pub revision: u32,
    pub preset: Preset,
    pub enabled: bool,
    /// Only valid for as long as the application runs.
    #[serde(default)]
    pub compare: bool,
    #[serde(default)]
    pub output: OutputKind,
    #[serde(default)]
    pub is_calibrated: bool,
    /// Source text of the script in use.
    #[serde(default)]
    pub script: Option<String>,
}

impl Snapshot {
    /// Describes a sound. `impulse` is what [`store_impulse`] has returned. The script comes with a
    /// number that makes it start over when it changes.
    #[must_use]
    pub fn new(
        revision: u32,
        sound: &player::Sound<'_>,
        impulse: Option<&str>,
        script: Option<(u32, &str)>,
    ) -> Self {
        let mut preset = sound.preset.clone();
        // Without content, the name stays, and the engine finds nothing under it either.
        if let Some(impulse) = impulse {
            preset.effects.convolver.impulse = Some(impulse.to_owned());
        }
        if let (Some(name), Some((number, source))) = (&mut preset.effects.liveprog.script, script)
        {
            *name = format!("{name}-{:016x}-{number}", hash(source.as_bytes()));
        }
        Self {
            schema: SCHEMA,
            revision,
            preset,
            enabled: sound.enabled,
            compare: sound.compare,
            output: sound.output,
            is_calibrated: sound.is_calibrated,
            script: script.map(|(_, source)| source.to_owned()),
        }
    }

    /// # Errors
    /// Fails if there is none, or if it is damaged or too new.
    pub fn read(dir: &Path) -> io::Result<Self> {
        let content = read_limited(&dir.join(FILE), MAX_SNAPSHOT_SIZE)?;
        let snapshot: Self = serde_json::from_slice(&content)?;
        if snapshot.schema > SCHEMA || !snapshot.preset.is_valid() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(snapshot)
    }

    /// Replaces the snapshot in this directory.
    ///
    /// # Errors
    /// Fails if it cannot be written. The old one stays then.
    pub fn write(&self, dir: &Path) -> io::Result<()> {
        write(&dir.join(FILE), &serde_json::to_vec(self)?)
    }

    /// Removes the impulse responses that this snapshot does not refer to.
    pub fn clean_up(&self, dir: &Path) {
        let used = self.preset.effects.convolver.impulse.as_deref();
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            let is_impulse = path.extension().is_some_and(|e| e == IMPULSE_EXTENSION);
            if let Some(name) = path.file_stem().and_then(|n| n.to_str())
                && is_impulse
                && is_impulse_name(name)
                && used != Some(name)
            {
                // Somebody may still be reading it. Then it goes next time.
                let _ = fs::remove_file(&path);
            }
        }
    }

    #[must_use]
    pub const fn sound(&self) -> player::Sound<'_> {
        player::Sound {
            preset: &self.preset,
            enabled: self.enabled,
            compare: self.compare,
            output: self.output,
            is_calibrated: self.is_calibrated,
        }
    }
}

/// Where an engine finds what a snapshot refers to.
#[derive(Debug, Clone, Copy)]
pub struct Library<'a> {
    pub dir: &'a Path,
    pub snapshot: &'a Snapshot,
}

impl player::Library for Library<'_> {
    fn impulse(&self, name: &str) -> Option<Impulse> {
        // The name comes from a file that everybody can write to.
        let path = is_impulse_name(name).then(|| impulse_path(self.dir, name))?;
        decode_impulse(&read_limited(&path, MAX_IMPULSE_SIZE).ok()?)
    }

    fn script(&self, _name: &str) -> Option<String> {
        self.snapshot.script.clone()
    }
}

fn is_impulse_name(name: &str) -> bool {
    name.strip_prefix(IMPULSE_PREFIX)
        .is_some_and(|hash| hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn impulse_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(name).with_extension(IMPULSE_EXTENSION)
}

/// Puts an impulse response into a file of its own, and returns the name for the preset.
///
/// # Errors
/// Fails if the file cannot be written.
pub fn store_impulse(dir: &Path, impulse: &Impulse) -> io::Result<String> {
    let content = encode_impulse(impulse);
    let name = format!("{IMPULSE_PREFIX}{:016x}", hash(&content));
    let path = impulse_path(dir, &name);
    if fs::metadata(&path).is_ok_and(|m| m.len() == content.len() as u64) {
        return Ok(name);
    }
    write(&path, &content)?;
    Ok(name)
}

fn encode_impulse(impulse: &Impulse) -> Vec<u8> {
    let channels = impulse.channels();
    let frames = channels[0].len();
    let mut content = Vec::with_capacity(IMPULSE_HEADER + channels.len() * frames * 4);
    content.extend(IMPULSE_MAGIC);
    for number in [impulse.sample_rate(), channels.len() as u32, frames as u32] {
        content.extend(number.to_le_bytes());
    }
    for sample in channels.iter().flatten() {
        content.extend(sample.to_le_bytes());
    }
    content
}

fn decode_impulse(content: &[u8]) -> Option<Impulse> {
    let (header, samples) = content.split_at_checked(IMPULSE_HEADER)?;
    let number = |i: usize| Some(u32::from_le_bytes(header[i..i + 4].try_into().ok()?));
    let (rate, channels, frames) = (number(4)?, number(8)? as usize, number(12)? as usize);
    let size = channels.checked_mul(frames)?.checked_mul(4)?;
    if header[..4] != IMPULSE_MAGIC || frames == 0 || samples.len() != size {
        return None;
    }
    let channels = samples
        .chunks_exact(frames * 4)
        .map(|channel| {
            let (samples, _) = channel.as_chunks::<4>();
            samples.iter().map(|s| f32::from_le_bytes(*s)).collect()
        })
        .collect();
    Impulse::new(rate, channels).ok()
}

/// FNV-1a. Only has to notice changes, and must be the same in every build.
fn hash(content: &[u8]) -> u64 {
    content.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

pub(crate) fn read_limited(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let mut content = Vec::new();
    let file = fs::File::open(path)?;
    file.take(limit + 1).read_to_end(&mut content)?;
    if content.len() as u64 > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(content)
}

/// Replaces the file in one step, so that nobody ever reads half of it.
pub(crate) fn write(path: &Path, content: &[u8]) -> io::Result<()> {
    let temporary = path.with_added_extension("tmp");
    fs::write(&temporary, content)?;
    fs::rename(&temporary, path).inspect_err(|_| {
        let _ = fs::remove_file(&temporary);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use koondsp_core::{Filter, FilterKind, player::Library as _};

    fn preset() -> Preset {
        let mut preset = Preset {
            preamp_db: -std::f64::consts::PI,
            ..Preset::default()
        };
        preset.effects.convolver.enabled = true;
        preset.effects.convolver.impulse = Some("Büyük oda".into());
        preset.effects.liveprog.enabled = true;
        preset.effects.liveprog.script = Some("Gain".into());
        preset
    }

    fn sound(preset: &Preset) -> player::Sound<'_> {
        player::Sound {
            preset,
            enabled: true,
            compare: false,
            output: OutputKind::Headphone,
            is_calibrated: true,
        }
    }

    fn impulse(level: f32) -> Impulse {
        Impulse::new(44_100, vec![vec![level, 0.1], vec![0.0, -0.2]]).unwrap()
    }

    #[test]
    fn a_sound_survives_the_way_through_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        let preset = preset();
        let script = "@sample\nspl0 *= 0.5;".to_owned();
        let stored = store_impulse(dir.path(), &impulse(0.5)).unwrap();
        let written = Snapshot::new(7, &sound(&preset), Some(&stored), Some((0, &script)));
        written.write(dir.path()).unwrap();
        let read = Snapshot::read(dir.path()).unwrap();
        assert_eq!(read, written);
        assert_eq!(read.preset.preamp_db, preset.preamp_db);

        let library = Library {
            dir: dir.path(),
            snapshot: &read,
        };
        let name = read.preset.effects.convolver.impulse.as_deref().unwrap();
        assert_eq!(library.impulse(name), Some(impulse(0.5)));
        let name = read.preset.effects.liveprog.script.as_deref().unwrap();
        assert_eq!(library.script(name), Some(script));
    }

    #[test]
    fn new_content_gets_a_new_name_and_old_files_go() {
        let dir = tempfile::tempdir().unwrap();
        let preset = preset();
        let snapshot = |level, script: &str| {
            let impulse = store_impulse(dir.path(), &impulse(level)).unwrap();
            Snapshot::new(1, &sound(&preset), Some(&impulse), Some((0, script)))
        };
        let names = |s: &Snapshot| {
            let effects = &s.preset.effects;
            (
                effects.convolver.impulse.clone().unwrap(),
                effects.liveprog.script.clone().unwrap(),
            )
        };
        let (a, b) = (snapshot(0.5, "a"), snapshot(0.6, "b"));
        assert_eq!(names(&a), names(&snapshot(0.5, "a")));
        assert_ne!(names(&a).0, names(&b).0);
        assert_ne!(names(&a).1, names(&b).1);

        fs::write(dir.path().join("live.bin"), "").unwrap();
        b.clean_up(dir.path());
        assert!(!impulse_path(dir.path(), &names(&a).0).exists());
        assert!(impulse_path(dir.path(), &names(&b).0).exists());
        assert!(dir.path().join("live.bin").exists());
    }

    #[test]
    fn files_of_others_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Snapshot::read(dir.path()).is_err());
        let mut snapshot = Snapshot::new(1, &sound(&Preset::default()), None, None);
        for (schema, q, is_fine) in [(1, 1.0, true), (2, 1.0, false), (1, 0.0, false)] {
            snapshot.schema = schema;
            snapshot.preset.filters = vec![Filter::new(FilterKind::Peaking, 1000.0, 3.0, q)];
            snapshot.write(dir.path()).unwrap();
            assert_eq!(Snapshot::read(dir.path()).is_ok(), is_fine, "{snapshot:?}");
        }
        fs::write(dir.path().join(FILE), "{").unwrap();
        assert!(Snapshot::read(dir.path()).is_err());

        let library = Library {
            dir: dir.path(),
            snapshot: &snapshot,
        };
        fs::write(dir.path().join("secret.bin"), encode_impulse(&impulse(0.5))).unwrap();
        assert_eq!(library.impulse("secret"), None);
        assert_eq!(library.impulse("../secret"), None);

        let good = encode_impulse(&impulse(0.5));
        assert!(decode_impulse(&good).is_some());
        assert!(decode_impulse(&good[..good.len() - 1]).is_none());
        assert!(decode_impulse(&good[..10]).is_none());
        let mut huge = good.clone();
        huge[8..16].fill(0xff);
        assert!(decode_impulse(&huge).is_none());
    }
}
