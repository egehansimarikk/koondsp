// SPDX-License-Identifier: GPL-3.0-or-later
//! Fits a measurement to a bundled target and prints an Equalizer APO preset:
//!
//! `cargo run --release -p koondsp-autoeq --example autoeq -- measurement.csv 10`

use std::time::Instant;

use koondsp_autoeq::{Curve, Options, Target, solve};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let path = args.next().ok_or("usage: autoeq MEASUREMENT [BANDS]")?;
    let bands = args.next().map_or(Ok(10), |n| n.parse())?;
    let measured = Curve::parse(&std::fs::read_to_string(path)?)?;
    let options = Options {
        bands,
        ..Options::default()
    };

    for target in Target::ALL {
        let start = Instant::now();
        let s = solve(&measured, &target.curve(), &options)?;
        println!(
            "# {}: RMSE {:.2} dB -> {:.2} dB in {:.0?}",
            target.name(),
            s.rmse_before,
            s.rmse_after,
            start.elapsed()
        );
        println!("{}", koondsp_core::eqapo::write(&s.preset));
    }
    Ok(())
}
