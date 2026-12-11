// SPDX-License-Identifier: GPL-3.0-or-later
//! Interface preferences, stored in `~/.config/koondsp/ui.toml`.

use std::{env, fs, io, path::PathBuf};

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
    /// Whether the desktop portal was asked to start the engine on login. It cannot be asked
    /// for that later. Only used inside Flatpak.
    pub portal_autostart: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: Preset::default(),
            accent: None,
            language: Language::from_environment(),
            close_to_tray: true,
            portal_autostart: false,
        }
    }
}

impl Settings {
    /// Reads the preferences. Missing or damaged files yield the defaults.
    pub fn load() -> Self {
        let Some(text) = path().and_then(|p| fs::read_to_string(p).ok()) else {
            return Self::default();
        };
        toml::from_str(&text).unwrap_or_else(|e| {
            eprintln!("koondsp-ui: ignoring damaged preferences: {e}");
            Self::default()
        })
    }

    pub fn save(&self) {
        let result = path()
            .ok_or_else(|| io::Error::other("no configuration directory"))
            .and_then(|path| {
                if let Some(dir) = path.parent() {
                    fs::create_dir_all(dir)?;
                }
                let text = toml::to_string_pretty(self).map_err(io::Error::other)?;
                fs::write(path, text)
            });
        if let Err(e) = result {
            eprintln!("koondsp-ui: cannot save preferences: {e}");
        }
    }
}

fn path() -> Option<PathBuf> {
    config_dir().map(|dir| dir.join("koondsp/ui.toml"))
}

/// The directory for the settings of all applications.
pub fn config_dir() -> Option<PathBuf> {
    env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| env::home_dir().map(|home| home.join(".config")))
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
            portal_autostart: true,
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
