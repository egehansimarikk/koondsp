// SPDX-License-Identifier: GPL-3.0-or-later
//! Native AutoEQ solver: measured frequency response + target curve → parametric equalizer.
//!
//! ```
//! use koondsp_autoeq::{Curve, Options, Target, solve};
//!
//! let measured = Curve::parse("20 80\n1000 80\n3000 86\n20000 70").unwrap();
//! let solution = solve(&measured, &Target::HarmanIe2019.curve(), &Options::default()).unwrap();
//! assert!(solution.rmse_after < solution.rmse_before);
//! assert!(solution.preset.preamp_db <= 0.0);
//! ```

mod curve;
mod optimizer;
mod solver;
mod targets;

pub use curve::{Alignment, Curve, CurveError};
pub use solver::{Options, OptionsError, Solution, aligned, deviation, solve};
pub use targets::Target;
