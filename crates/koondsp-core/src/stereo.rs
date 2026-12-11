// SPDX-License-Identifier: GPL-3.0-or-later
//! Stereo width through a mid-side matrix.
//!
//! Only the difference between the channels is scaled. Their sum stays exactly as it was, so the
//! result can be mixed down to mono at any width without anything cancelling out. There are no
//! delays or phase shifts either.

use serde::{Deserialize, Serialize};

/// From mono to twice the difference between the channels.
pub const WIDTH_RANGE: (f64, f64) = (0.0, 2.0);

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub enabled: bool,
    /// 1.0 leaves the sound as it is.
    pub width: f64,
}

impl Settings {
    pub(crate) fn is_valid(&self) -> bool {
        self.width.is_finite()
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            width: 1.0,
        }
    }
}

#[inline]
#[must_use]
pub fn widen([left, right]: [f64; 2], width: f64) -> [f64; 2] {
    let mid = 0.5 * (left + right);
    let side = 0.5 * (left - right) * width;
    [mid + side, mid - side]
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAMES: [[f64; 2]; 5] = [
        [0.5, 0.5],
        [0.8, -0.2],
        [1.0, 0.0],
        [-0.3, 0.3],
        [0.25, -0.75],
    ];

    #[track_caller]
    fn close(a: [f64; 2], b: [f64; 2]) {
        assert!(
            (a[0] - b[0]).abs() < 1e-12 && (a[1] - b[1]).abs() < 1e-12,
            "{a:?} {b:?}"
        );
    }

    #[test]
    fn the_ends_and_the_middle_of_the_range() {
        for frame in FRAMES {
            let [l, r] = frame;
            close(widen(frame, 1.0), frame);
            close(widen(frame, 0.0), [(l + r) / 2.0; 2]);
            close(widen(frame, 2.0), [1.5 * l - 0.5 * r, 1.5 * r - 0.5 * l]);
        }
    }

    #[test]
    fn the_mono_sum_never_changes_and_the_difference_scales() {
        for frame in FRAMES {
            for step in 0..=20 {
                let width = f64::from(step) / 10.0;
                let [l, r] = widen(frame, width);
                assert!((l + r - frame[0] - frame[1]).abs() < 1e-12);
                assert!((l - r - width * (frame[0] - frame[1])).abs() < 1e-12);
            }
        }
    }

    #[test]
    fn centred_sound_is_untouched() {
        for width in [0.0, 0.7, 2.0] {
            assert_eq!(widen([0.4, 0.4], width), [0.4, 0.4]);
        }
    }
}
