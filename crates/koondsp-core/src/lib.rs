// SPDX-License-Identifier: GPL-3.0-or-later
//! Filter maths shared by the Kōon DSP daemon, the AutoEQ solver and the GUI.
//!
//! Nothing in this crate performs I/O. Everything is computed in `f64`.

pub mod biquad;
pub mod engine;
pub mod eqapo;
pub mod limiter;
pub mod preset;
pub mod response;

pub use biquad::{Biquad, Coefficients, Filter, FilterKind};
pub use preset::Preset;

/// Sample rate assumed wherever the real device rate is not known yet.
pub const DEFAULT_SAMPLE_RATE: f64 = 48_000.0;
