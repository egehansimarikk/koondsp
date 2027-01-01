// SPDX-License-Identifier: GPL-3.0-or-later

use std::{env, path::PathBuf};

/// The directory for the settings of all applications of this user: `$XDG_CONFIG_HOME` or
/// `~/.config`, and `%APPDATA%` on Windows.
#[must_use]
pub fn config_home() -> Option<PathBuf> {
    let variable = if cfg!(windows) {
        "APPDATA"
    } else {
        "XDG_CONFIG_HOME"
    };
    let fallback = if cfg!(windows) {
        "AppData/Roaming"
    } else {
        ".config"
    };
    env::var_os(variable)
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| env::home_dir().map(|home| home.join(fallback)))
}
