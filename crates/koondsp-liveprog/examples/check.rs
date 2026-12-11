// SPDX-License-Identifier: GPL-3.0-or-later
//! Checks scripts and measures how much of the available time they need:
//!
//! `cargo run --release -p koondsp-liveprog --example check -- script.eel …`

use std::{env, fs, sync::Arc, time::Instant};

use koondsp_liveprog::{Error, Machine, Program};

const FS: f64 = 48_000.0;
const SECONDS: f64 = 5.0;

fn main() {
    for path in env::args().skip(1) {
        match fs::read(&path) {
            Ok(source) => match check(&String::from_utf8_lossy(&source)) {
                Ok(result) => println!("{path}: {result}"),
                Err(e) => println!("{path}: {e}"),
            },
            Err(e) => println!("{path}: {e}"),
        }
    }
}

fn check(source: &str) -> Result<String, Error> {
    let program = Arc::new(Program::compile(source)?);
    let count = program.metadata().params.len();
    let values = program.defaults();
    let mut machine = Machine::new(program, FS, &values).map_err(Error::general)?;
    let mut peak = 0.0f64;
    let start = Instant::now();
    for i in 0..(FS * SECONDS) as u32 {
        let x = 0.5 * (f64::from(i) * 0.05).sin();
        let [left, right] = machine.process([x, -x]);
        peak = peak.max(left.abs()).max(right.abs());
    }
    let load = start.elapsed().as_secs_f64() / SECONDS * 100.0;
    if let Some(failure) = machine.failure() {
        return Err(Error::general(failure));
    }
    Ok(format!(
        "{count} parameters, peak {peak:.2}, {load:.2} % of one core at 48 kHz"
    ))
}
