// SPDX-License-Identifier: GPL-3.0-or-later
//! Correction of the built-in speakers of one laptop: a linear-phase filter for each of the two
//! drivers behind a Realtek ALC255.
//!
//! It only suits these speakers. Whoever uses it has to make sure that the sound goes there; see
//! [`HARDWARE_ID`].

use std::sync::LazyLock;

use crate::{convolver::Kernel, impulse::Impulse, limiter::db_to_gain};

/// Codec and subsystem, as in the `alsa.components` property of the sound card.
pub const HARDWARE_ID: &str = "HDA:10ec0255,15582566";

/// Headroom for the filter, whose highest boost is 5.3 dB.
pub const PREAMP_DB: f64 = -6.0;

static IMPULSE: LazyLock<Impulse> = LazyLock::new(|| {
    let wav = include_bytes!("../../../assets/tuning/t7_speakereq_linphase_48000.wav");
    Impulse::read(wav.as_slice()).expect("the calibration is part of the program")
});

/// Preamp and filter in one, for this sample rate.
///
/// The preamp has to be in there already: a kernel that makes any frequency louder is turned down
/// as a whole, which would come on top of a separate preamp.
#[must_use]
pub fn kernel(sample_rate: u32) -> Kernel {
    Kernel::new(&IMPULSE.scaled(db_to_gain(PREAMP_DB)), sample_rate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convolver::Convolver;
    use std::{f64::consts::PI, sync::Arc};

    /// Gain of both sides in dB for a steady sine.
    fn gains(sample_rate: u32, freq: f64) -> [f64; 2] {
        let mut convolver = Convolver::new();
        convolver.restart(Some(Arc::new(kernel(sample_rate))));
        let mut peaks = [0.0f64; 2];
        for i in 0..sample_rate {
            let x = 0.5 * (2.0 * PI * freq * f64::from(i) / f64::from(sample_rate)).sin();
            let (frame, _) = convolver.process([x; 2]);
            if i > sample_rate / 2 {
                for (peak, y) in peaks.iter_mut().zip(frame) {
                    *peak = peak.max(y.abs());
                }
            }
        }
        peaks.map(|p| 20.0 * (p / 0.5).log10())
    }

    /// The expected values are the Fourier transform of the file.
    #[test]
    fn each_side_gets_its_own_curve_below_the_headroom() {
        for rate in [44_100, 48_000, 96_000] {
            for (freq, left, right) in [
                (100.0, 2.33, 1.43),
                (250.0, 2.85, 1.95),
                (1000.0, -4.27, -3.37),
                (2500.0, -0.58, -5.29),
                (4000.0, -7.82, -6.53),
            ] {
                let [l, r] = gains(rate, freq);
                for (gain, expected) in [(l, left), (r, right)] {
                    let expected = expected + PREAMP_DB;
                    assert!(
                        (gain - expected).abs() < 0.05,
                        "{rate} Hz, {freq} Hz: {gain} {expected}"
                    );
                }
            }
        }
    }

    #[test]
    fn nothing_is_louder_than_before() {
        for step in 0..80 {
            let freq = 40.0 * f64::exp2(f64::from(step) / 9.0);
            let [l, r] = gains(48_000, freq);
            assert!(l.max(r) < -0.5, "{freq}: {l} {r}");
        }
    }
}
