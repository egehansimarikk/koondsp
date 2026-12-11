// SPDX-License-Identifier: GPL-3.0-or-later
//! Sound effects written as small scripts, in the manner of JamesDSP's *Liveprog*.
//!
//! The language is the part of EEL2 that such scripts need: all values are `f64`, variables need
//! no declaration, `x[y]` accesses one large memory, and functions can have instances. A script
//! has up to three sections of code:
//!
//! * `@init` runs once, when the script is loaded or the sample rate changes.
//! * `@slider` runs after it and then after every change of a parameter. If it is missing, the
//!   script starts over with every change, as in JamesDSP.
//! * `@sample` runs for every frame and changes `spl0` and `spl1`.
//!
//! Above the first section, lines such as these describe parameters. The last two are equal:
//!
//! ```text
//! desc: Stereo width
//! width:100<0,200,1>Width (%)
//! // @param width 100 <0, 200, 1> Width (%)
//! ```
//!
//! [`Program::compile`] turns the text into code for a register machine. A [`Machine`] runs it. All
//! memory is allocated when the machine is created. After that it never allocates, locks or makes
//! system calls, and a script that loops forever is stopped instead of the audio thread.
//!
//! ```
//! use std::sync::Arc;
//! use koondsp_liveprog::{Machine, Program};
//!
//! let program = Program::compile("gain:2<0,4>Gain\n@sample\nspl0 *= gain; spl1 *= gain;").unwrap();
//! let values = program.defaults();
//! let mut machine = Machine::new(Arc::new(program), 48_000.0, &values).unwrap();
//! assert_eq!(machine.process([0.25, -0.5]), [0.5, -1.0]);
//! ```

pub mod builtin;
mod compiler;
mod error;
mod header;
mod lexer;
mod machine;
mod parser;
mod program;

pub use error::{Error, ErrorKind};
pub use header::{Metadata, Param};
pub use machine::Machine;
pub use program::{MAX_PARAMS, Program, Values};
