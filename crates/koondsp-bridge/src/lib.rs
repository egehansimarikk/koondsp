// SPDX-License-Identifier: GPL-3.0-or-later
//! Carries the sound from the application to an engine that lives inside another process.
//!
//! On Windows, the audio service loads the engine, so both sides share one directory. So far,
//! only [`live`] exists: numbers that are mapped into both processes. The rest is planned in
//! `docs/superpowers/specs/2027-01-01-windows-native-apo-design.md`.

pub mod live;
