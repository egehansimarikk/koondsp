// SPDX-License-Identifier: GPL-3.0-or-later
//! Carries the sound from the application to an engine that lives inside another process.
//!
//! On Windows, the audio service loads the engine, so both sides share one directory:
//!
//! * The application describes the sound in a file ([`sound`]), which stays when it is closed, and
//!   raises a counter ([`publisher`]).
//! * The engine follows that counter ([`processor`]), and leaves a note when it was loaded
//!   ([`loaded`]).
//! * Counters and measurements are numbers that are mapped into both processes ([`live`]).
//!
//! The decisions behind this are in
//! `docs/superpowers/specs/2027-01-01-windows-native-apo-design.md`.

mod failure;
pub mod live;
pub mod loaded;
pub mod processor;
pub mod publisher;
pub mod sound;

use std::{env, path::PathBuf};

/// Identifies the engine among the audio effects of Windows.
pub const CLSID: u128 = 0x899a9df0_6804_4bbc_81f7_f66abc9a670e;
pub const NAME: &str = "Kōon DSP";
pub const COPYRIGHT: &str = "The Kōon DSP contributors, GPL-3.0-or-later";

/// Where both sides meet: `%ProgramData%\KoonDSP`. The installer creates it, so that everybody can
/// write to it, whichever user the engine runs as.
#[must_use]
pub fn directory() -> PathBuf {
    env::var_os("ProgramData")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .unwrap_or_else(|| r"C:\ProgramData".into())
        .join("KoonDSP")
}
