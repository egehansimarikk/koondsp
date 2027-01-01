// SPDX-License-Identifier: GPL-3.0-or-later
//! What a profile file contains: a preset that means the same on every computer.
//!
//! Impulse responses and scripts are referred to by their name in the collection, never by a path.

use koondsp_liveprog::builtin;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{name, preset::Preset};

/// Version of the format. It only rises with changes that older programs would misunderstand. New
/// fields that they can ignore are no reason.
pub const SCHEMA_VERSION: u32 = 1;

/// Up to 0.1.2, files did not tell. Their format is that of version 1.
const fn unversioned() -> u32 {
    1
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("it was made by a newer version of Kōon DSP (format {0}, this one knows {SCHEMA_VERSION})")]
pub struct NewerSchema(pub u32);

/// A profile as it is stored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Document {
    #[serde(default = "unversioned")]
    schema_version: u32,
    #[serde(flatten)]
    preset: Preset,
}

impl Document {
    #[must_use]
    pub fn new(mut preset: Preset) -> Self {
        make_portable(&mut preset);
        Self {
            schema_version: SCHEMA_VERSION,
            preset,
        }
    }

    /// # Errors
    /// Fails if only a newer version would know what the preset means.
    pub fn into_preset(self) -> Result<Preset, NewerSchema> {
        if self.schema_version > SCHEMA_VERSION {
            return Err(NewerSchema(self.schema_version));
        }
        let mut preset = self.preset;
        make_portable(&mut preset);
        Ok(preset)
    }
}

/// Replaces paths with the names that the files have, or would have, in the collection.
fn make_portable(preset: &mut Preset) {
    let effects = &mut preset.effects;
    if let Some(impulse) = &mut effects.convolver.impulse
        && let Some(name) = name::from_path(impulse, "wav")
    {
        *impulse = name::to_portable(&name);
    }
    if let Some(script) = &mut effects.liveprog.script
        && !builtin::is_builtin(script)
        && let Some(name) = name::from_path(script, "eel")
    {
        *script = name::to_portable(&name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, from_value, json, to_value};

    fn preset(impulse: &str, script: &str) -> Preset {
        let mut preset = Preset {
            preamp_db: -3.0,
            ..Preset::default()
        };
        preset.effects.convolver.impulse = Some(impulse.into());
        preset.effects.liveprog.script = Some(script.into());
        preset
    }

    fn read(json: Value) -> Result<Preset, NewerSchema> {
        from_value::<Document>(json).unwrap().into_preset()
    }

    #[test]
    fn documents_have_a_version_and_survive_a_round_trip() {
        let preset = preset("Room", "builtin/stereowide");
        let json = to_value(Document::new(preset.clone())).unwrap();
        assert_eq!(json["schema_version"], SCHEMA_VERSION);
        assert_eq!(json["preamp_db"], -3.0, "the preset is not nested");
        assert_eq!(read(json), Ok(preset));
    }

    #[test]
    fn documents_without_a_version_are_read_and_newer_ones_refused() {
        let old = read(json!({ "preamp_db": -3, "filters": [] })).unwrap();
        assert_eq!(old.preamp_db, -3.0);
        let new = json!({ "schema_version": 2, "preamp_db": -3.0 });
        assert_eq!(read(new), Err(NewerSchema(2)));
    }

    #[test]
    fn paths_become_names_in_both_directions() {
        let expected = preset("Room", "Wide");
        for (impulse, script) in [
            ("/home/a/Room.wav", "/home/a/Wide.eel"),
            ("C:\\Users\\a\\Room.wav", "C:\\Users\\a\\Wide.eel"),
        ] {
            let absolute = preset(impulse, script);
            let written = to_value(Document::new(absolute.clone())).unwrap();
            assert!(!written.to_string().contains("home"), "{written}");
            assert!(!written.to_string().contains("Users"), "{written}");
            let stored = to_value(&absolute).unwrap();
            assert_eq!(read(stored).as_ref(), Ok(&expected));
            assert_eq!(read(written).as_ref(), Ok(&expected));
        }
    }
}
