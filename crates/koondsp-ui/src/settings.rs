// SPDX-License-Identifier: GPL-3.0-or-later
//! Interface preferences, stored in `~/.config/koondsp/ui.toml`, on Windows below `%APPDATA%`.

#[cfg(unix)]
use std::env;
use std::{fs, io, path::PathBuf};

use serde::{Deserialize, Serialize};

use crate::theme::{Accent, Preset};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Language {
    #[serde(rename = "en")]
    English,
    #[serde(rename = "tr")]
    Turkish,
}

impl Language {
    pub const ALL: [Self; 2] = [Self::English, Self::Turkish];

    pub const fn code(self) -> &'static str {
        match self {
            Self::English => "en",
            Self::Turkish => "tr",
        }
    }

    #[cfg(windows)]
    fn from_environment() -> Self {
        if koondsp_windows::is_turkish() {
            Self::Turkish
        } else {
            Self::English
        }
    }

    #[cfg(unix)]
    fn from_environment() -> Self {
        // An empty variable counts as unset in POSIX.
        let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
            .iter()
            .filter_map(|name| env::var(name).ok())
            .find(|value| !value.is_empty());
        match locale {
            Some(locale) if locale.starts_with("tr") => Self::Turkish,
            _ => Self::English,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub theme: Preset,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accent: Option<Accent>,
    pub language: Language,
    /// Whether closing the window leaves the application running in the system tray.
    pub close_to_tray: bool,
    /// Whether the user wants the engine to start on login.
    pub autostart_on_login: bool,
    /// Whether that wish has been put into effect. `Some(false)` on a fresh installation, `None`
    /// in preferences of version 0.1.0, which did not do so by itself.
    #[serde(default)]
    pub autostart_configured: Option<bool>,
    /// Whether the desktop portal was asked to start the engine on login. It cannot be asked
    /// for that later. Only used inside Flatpak.
    pub portal_autostart: bool,
    /// Where the preferences were read from. Without it, nothing is saved.
    #[serde(skip)]
    pub file: Option<PathBuf>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: Preset::default(),
            accent: None,
            language: Language::from_environment(),
            close_to_tray: true,
            autostart_on_login: true,
            autostart_configured: Some(false),
            portal_autostart: false,
            file: None,
        }
    }
}

impl Settings {
    /// Reads the preferences. Missing or damaged files yield the defaults.
    pub fn load() -> Self {
        path().map_or_else(Self::default, Self::load_from)
    }

    fn load_from(file: PathBuf) -> Self {
        let settings = match fs::read_to_string(&file) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(e) => {
                eprintln!("koondsp-ui: cannot read preferences: {e}");
                Self::existing()
            }
            Ok(text) => toml::from_str(&text).unwrap_or_else(|e| {
                eprintln!("koondsp-ui: ignoring damaged preferences: {e}");
                Self::existing()
            }),
        };
        Self {
            file: Some(file),
            ..settings
        }
    }

    /// The defaults for an installation that has preferences, but none that can be read. It is
    /// not a fresh one, so the start on login is left as it is.
    fn existing() -> Self {
        Self {
            autostart_configured: None,
            ..Self::default()
        }
    }

    pub fn save(&self) {
        let Some(path) = &self.file else { return };
        let result = path
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| toml::to_string_pretty(self).map_err(io::Error::other))
            .and_then(|text| fs::write(path, text));
        if let Err(e) = result {
            eprintln!("koondsp-ui: cannot save preferences: {e}");
        }
    }
}

fn path() -> Option<PathBuf> {
    koondsp_ipc::config_home().map(|dir| dir.join("koondsp/ui.toml"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferences_round_trip() {
        let settings = Settings {
            theme: Preset::StudioAmber,
            accent: Accent::parse("#12AB9f"),
            language: Language::Turkish,
            close_to_tray: false,
            autostart_on_login: false,
            autostart_configured: Some(true),
            portal_autostart: true,
            file: None,
        };
        let text = toml::to_string(&settings).unwrap();
        assert!(text.contains("accent = \"#12ab9f\""), "{text}");
        assert_eq!(toml::from_str::<Settings>(&text).unwrap(), settings);
        assert!(toml::from_str::<Settings>("accent = \"red\"").is_err());
        assert_eq!(
            toml::from_str::<Settings>("theme = \"amoled\"")
                .unwrap()
                .theme,
            Preset::Amoled
        );
        // Files of earlier versions do not have this entry.
        assert!(toml::from_str::<Settings>("").unwrap().close_to_tray);
    }

    #[test]
    fn a_fresh_installation_wants_the_engine_on_login() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("koondsp/ui.toml");
        let settings = Settings::load_from(file.clone());
        assert!(settings.autostart_on_login);
        assert_eq!(settings.autostart_configured, Some(false));
        // Saved before this was put into effect, it is still to be done.
        settings.save();
        assert_eq!(Settings::load_from(file), settings);
    }

    #[test]
    fn switching_the_start_on_login_off_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ui.toml");
        let mut settings = Settings::load_from(file.clone());
        settings.autostart_on_login = false;
        settings.autostart_configured = Some(true);
        settings.save();
        let settings = Settings::load_from(file);
        assert!(!settings.autostart_on_login);
        assert_eq!(settings.autostart_configured, Some(true));
    }

    #[test]
    fn existing_preferences_are_not_taken_for_a_fresh_installation() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ui.toml");
        // Of version 0.1.0, and damaged
        for text in ["theme = \"dark\"", "theme = 7"] {
            fs::write(&file, text).unwrap();
            let settings = Settings::load_from(file.clone());
            assert_eq!(settings.autostart_configured, None, "{text}");
        }
    }

    /// Missing entries would silently show up in English.
    #[test]
    fn every_ui_string_has_a_turkish_translation() {
        let catalog = include_str!("../lang/tr/LC_MESSAGES/koondsp-ui.po");
        let ui = [
            include_str!("../ui/app.slint"),
            include_str!("../ui/backend.slint"),
            include_str!("../ui/effects.slint"),
            include_str!("../ui/graphic.slint"),
            include_str!("../ui/liveprog.slint"),
            include_str!("../ui/overview.slint"),
            include_str!("../ui/plot.slint"),
            include_str!("../ui/setup.slint"),
            include_str!("../ui/studio.slint"),
            include_str!("../ui/updates.slint"),
            include_str!("../ui/widgets.slint"),
        ]
        .concat();
        let texts: Vec<&str> = ui
            .split("@tr(\"")
            .skip(1)
            .filter_map(|rest| rest.split('"').next())
            .collect();
        assert!(texts.len() > 150);
        for text in &texts {
            let entry = format!("\nmsgid \"{text}\"\n");
            let Some((_, rest)) = catalog.split_once(&entry) else {
                panic!("not translated: {text}");
            };
            assert!(
                !rest.starts_with("msgstr \"\""),
                "empty translation: {text}"
            );
        }
        for entry in catalog.split("\nmsgid \"").skip(2) {
            let text = entry.split('"').next().unwrap_or_default();
            assert!(texts.contains(&text), "no longer used: {text}");
        }
    }
}
