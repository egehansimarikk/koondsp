// SPDX-License-Identifier: GPL-3.0-or-later
//! Scripts that come with the application.
//!
//! Like factory presets, they have ids with a slash, which the name of a user's script cannot
//! contain.

/// What every id starts with.
const PREFIX: &str = "builtin/";

/// A script that is part of the program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Script {
    /// Stored in profiles, so it must not change.
    pub id: &'static str,
    pub source: &'static str,
}

impl Script {
    /// File name without the extension.
    #[must_use]
    pub fn name(&self) -> &'static str {
        self.id.strip_prefix(PREFIX).unwrap_or(self.id)
    }
}

macro_rules! scripts {
    ($($name:literal),* $(,)?) => {
        [$(Script {
            id: concat!("builtin/", $name),
            source: include_str!(concat!("../scripts/", $name, ".eel")),
        }),*]
    };
}

static SCRIPTS: [Script; 6] = scripts![
    "hadamVerb",
    "autopeakfilter",
    "dc_remove",
    "phaseshifter",
    "stereowide",
    "vocal_center_cut",
];

/// All of them, in the order in which they should be shown.
#[must_use]
pub fn scripts() -> &'static [Script] {
    &SCRIPTS
}

#[must_use]
pub fn find(id: &str) -> Option<&'static Script> {
    SCRIPTS.iter().find(|s| s.id == id)
}

/// Whether an id refers to such a script, even to one that this version lacks.
#[must_use]
pub fn is_builtin(id: &str) -> bool {
    id.starts_with(PREFIX)
}
