// SPDX-License-Identifier: GPL-3.0-or-later
//! Everything that Kōon DSP has to do with Windows itself: which devices there are ([`devices`]),
//! making the audio service load the engine for one of them and undoing that ([`setup`]), starting
//! on login ([`startup`]) and running only once ([`instance`]).

#![cfg(windows)]
#![allow(unsafe_code)]

mod backup;
mod check;
pub mod devices;
mod effects;
mod elevate;
pub mod instance;
mod registry;
mod service;
pub mod setup;
pub mod startup;

pub use elevate::{open, run_elevated};

/// Whether Windows speaks Turkish to this user.
#[must_use]
pub fn is_turkish() -> bool {
    const PRIMARY_LANGUAGE: u16 = 0x3ff;
    const TURKISH: u16 = 0x1f;
    // SAFETY: has no requirements.
    let language = unsafe { windows::Win32::Globalization::GetUserDefaultUILanguage() };
    language & PRIMARY_LANGUAGE == TURKISH
}
