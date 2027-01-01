// SPDX-License-Identifier: GPL-3.0-or-later
//! What AutoEQ was last given: measurement, target and options. Stored in `autoeq.toml` beside the
//! preferences. The filters that it finds belong to the profile.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use koondsp_autoeq::Curve;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Workspace {
    /// Name of a target that comes with the application. Without it, `custom_target` is in use.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<Options>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub measurement: Option<Named>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_target: Option<Named>,
}

/// The options that the interface offers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Options {
    pub bands: usize,
    pub max_gain_db: f64,
    pub min_q: f64,
    pub max_q: f64,
    /// Index into the choices of the interface.
    pub alignment: usize,
    pub smoothing: f64,
    pub treble_damping: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Named {
    pub name: String,
    #[serde(with = "points")]
    pub curve: Curve,
}

/// Curves as lists of frequency and level.
mod points {
    use koondsp_autoeq::Curve;
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};

    pub fn serialize<S: Serializer>(curve: &Curve, serializer: S) -> Result<S::Ok, S::Error> {
        curve.points().serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Curve, D::Error> {
        let points = Vec::<(f64, f64)>::deserialize(deserializer)?;
        Curve::new(points).map_err(D::Error::custom)
    }
}

impl Workspace {
    /// The file that belongs to these preferences.
    pub fn file(preferences: &Path) -> PathBuf {
        preferences.with_file_name("autoeq.toml")
    }

    /// Missing or damaged files yield an empty one.
    pub fn load(file: &Path) -> Self {
        let text = match fs::read_to_string(file) {
            Ok(text) => text,
            Err(e) => {
                if e.kind() != io::ErrorKind::NotFound {
                    eprintln!("koondsp-ui: cannot read the AutoEQ inputs: {e}");
                }
                return Self::default();
            }
        };
        toml::from_str(&text).unwrap_or_else(|e| {
            eprintln!("koondsp-ui: ignoring damaged AutoEQ inputs: {e}");
            Self::default()
        })
    }

    pub fn save(&self, file: &Path) {
        let temporary = file.with_added_extension("tmp");
        let result = file
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| toml::to_string(self).map_err(io::Error::other))
            .and_then(|text| fs::write(&temporary, text))
            .and_then(|()| fs::rename(&temporary, file));
        if let Err(e) = result {
            eprintln!("koondsp-ui: cannot save the AutoEQ inputs: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inputs_survive_and_damaged_files_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let file = Workspace::file(&dir.path().join("koondsp/ui.toml"));
        assert_eq!(Workspace::load(&file), Workspace::default());
        let curve = Curve::new([(20.0, 1.0 / 3.0), (1000.0, 80.0), (20_000.0, -7.5)]).unwrap();
        let workspace = Workspace {
            target: Some("Harman IE 2019".into()),
            options: Some(Options {
                bands: 8,
                max_gain_db: 4.5,
                min_q: 0.5,
                max_q: 6.0,
                alignment: 1,
                smoothing: 6.0,
                treble_damping: false,
            }),
            measurement: Some(Named {
                name: "Kulaklık \"A\".csv".into(),
                curve: curve.clone(),
            }),
            custom_target: Some(Named {
                name: String::new(),
                curve,
            }),
        };
        workspace.save(&file);
        assert_eq!(Workspace::load(&file), workspace);

        // Too short to be a curve
        fs::write(&file, "[measurement]\nname = \"x\"\ncurve = [[20.0, 1.0]]").unwrap();
        assert_eq!(Workspace::load(&file), Workspace::default());
    }
}
