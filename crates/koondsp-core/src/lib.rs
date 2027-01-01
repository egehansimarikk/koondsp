// SPDX-License-Identifier: GPL-3.0-or-later
//! Signal processing and presets shared by the Kōon DSP daemon, the AutoEQ solver and the GUI.
//!
//! Nothing in this crate opens files or devices. Everything is computed in `f64`, except for the
//! convolution, which uses `f32`.

pub mod bass;
pub mod biquad;
pub mod calibration;
pub mod compressor;
pub mod convolver;
pub mod crossfeed;
pub mod ddc;
pub mod effects;
pub mod engine;
pub mod eqapo;
pub mod factory;
pub mod graphic;
pub mod import;
pub mod impulse;
pub mod limiter;
mod loudness;
mod memory;
pub mod name;
pub mod player;
pub mod preset;
pub mod profile;
pub mod response;
pub mod reverb;
pub mod script;
pub mod stereo;
pub mod studio;
pub mod tube;

pub use biquad::{Biquad, Coefficients, Filter, FilterKind};
pub use effects::Effects;
pub use preset::Preset;

/// Sample rate assumed wherever the real device rate is not known yet.
pub const DEFAULT_SAMPLE_RATE: f64 = 48_000.0;
