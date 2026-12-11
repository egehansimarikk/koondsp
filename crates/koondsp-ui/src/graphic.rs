// SPDX-License-Identifier: GPL-3.0-or-later
//! Editing the graphic equalizer with the pointer.

use koondsp_core::graphic::{Layout, MAX_GAIN_DB};

use crate::plot::Axes;

/// Distance, in octaves, at which a linked band follows with 61 % of the movement.
const LINK_WIDTH: f64 = 0.75;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Mode {
    /// Moves one band.
    #[default]
    Single,
    /// Neighbouring bands follow, so that the curve stays smooth.
    Linked,
    /// Every band that the pointer passes jumps to it.
    Draw,
}

impl Mode {
    pub const ALL: [Self; 3] = [Self::Single, Self::Linked, Self::Draw];
}

/// Axes on which the bands of a layout are evenly spread over the whole width.
pub fn axes(layout: Layout, width: f64, height: f64) -> Axes {
    let frequencies = layout.frequencies();
    let (first, last) = (frequencies[0], frequencies[frequencies.len() - 1]);
    let half_step = (last / first).powf(0.5 / (frequencies.len() - 1) as f64);
    Axes {
        width,
        height,
        min_freq: first / half_step,
        max_freq: last * half_step,
        min_db: -15.0,
        max_db: 15.0,
    }
}

/// Band closest to a horizontal position.
pub fn band_at(layout: Layout, axes: &Axes, x: f64) -> usize {
    let distance = |f: &f64| (axes.x(*f) - x).abs();
    let bands = layout.frequencies().iter().map(distance).enumerate();
    bands.min_by(|a, b| a.1.total_cmp(&b.1)).map_or(0, |b| b.0)
}

/// A movement of the pointer, from pressing to releasing the button.
#[derive(Debug)]
pub struct Drag {
    mode: Mode,
    layout: Layout,
    /// Band that was grabbed.
    band: usize,
    /// Gains before the movement.
    initial: Vec<f64>,
    /// Where the pointer was last, for drawing.
    last: (usize, f64),
}

impl Drag {
    pub fn new(mode: Mode, layout: Layout, gains: &[f64], band: usize, gain: f64) -> Self {
        let mut initial = gains.to_vec();
        initial.resize(layout.frequencies().len(), 0.0);
        Self {
            mode,
            layout,
            band,
            initial,
            last: (band, gain),
        }
    }

    /// The band that the pointer controls now.
    pub const fn band(&self) -> usize {
        self.last.0
    }

    /// Moves to another position and changes the gains accordingly.
    pub fn move_to(&mut self, band: usize, gain: f64, gains: &mut Vec<f64>) {
        gains.resize(self.initial.len(), 0.0);
        match self.mode {
            Mode::Single => gains[self.band] = rounded(gain),
            Mode::Linked => {
                let frequencies = self.layout.frequencies();
                let change = gain - self.initial[self.band];
                for (i, (to, from)) in gains.iter_mut().zip(&self.initial).enumerate() {
                    let distance = (frequencies[i] / frequencies[self.band]).log2() / LINK_WIDTH;
                    *to = rounded(from + change * (-distance * distance / 2.0).exp());
                }
            }
            Mode::Draw => {
                // A fast movement skips bands, which then lie on a line.
                let (from, from_gain) = self.last;
                let range = band.min(from)..=band.max(from);
                for (i, value) in range.clone().zip(&mut gains[range]) {
                    let progress = if band == from {
                        1.0
                    } else {
                        (i as f64 - from as f64) / (band as f64 - from as f64)
                    };
                    *value = rounded(from_gain + (gain - from_gain) * progress);
                }
                self.last = (band, gain);
            }
        }
    }
}

fn rounded(gain: f64) -> f64 {
    let gain = gain.clamp(-MAX_GAIN_DB, MAX_GAIN_DB);
    // Adding 0.0 turns a possible -0.0 into 0.0.
    (gain * 10.0).round() / 10.0 + 0.0
}

/// Short name of a band, such as "31.5" or "12.5k".
pub fn label(freq: f64) -> String {
    if freq >= 1000.0 {
        format!("{}k", freq / 1000.0)
    } else {
        format!("{freq}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const THIRDS: Layout = Layout::ThirdOctave;

    fn drag(mode: Mode, layout: Layout, start: &[f64], path: &[(usize, f64)]) -> Vec<f64> {
        let mut gains = start.to_vec();
        let mut drag = Drag::new(mode, layout, start, path[0].0, path[0].1);
        for &(band, gain) in path {
            drag.move_to(band, gain, &mut gains);
        }
        assert_eq!(gains.len(), layout.frequencies().len());
        gains
    }

    #[test]
    fn a_single_band_moves_alone_even_if_the_pointer_wanders() {
        let gains = drag(Mode::Single, Layout::Octave, &[], &[(4, 1.0), (7, 33.0)]);
        let mut expected = [0.0; 10];
        expected[4] = 12.0;
        assert_eq!(gains, expected);
    }

    #[test]
    fn linked_bands_follow_smoothly_and_return() {
        let start: Vec<f64> = (0..31).map(|i| f64::from(i % 3)).collect();
        let gains = drag(Mode::Linked, THIRDS, &start, &[(15, 9.0)]);
        assert_eq!(gains[15], 9.0);
        let changes: Vec<f64> = gains.iter().zip(&start).map(|(a, b)| a - b).collect();
        for i in 0..15 {
            assert!(changes[i] <= changes[i + 1] && changes[30 - i] <= changes[29 - i]);
        }
        assert!(changes[14] > 8.0 && changes[12] > 3.0 && changes[5] < 0.1);
        // The shape depends on where the pointer is, not on how it got there.
        let path = [(15, 9.0), (15, -12.0), (15, 4.0), (15, 0.0)];
        assert_eq!(drag(Mode::Linked, THIRDS, &start, &path), start);
    }

    #[test]
    fn drawing_connects_the_positions_of_the_pointer() {
        let gains = drag(Mode::Draw, THIRDS, &[], &[(3, 0.0), (7, 8.0), (5, 2.0)]);
        assert_eq!(gains[2..9], [0.0, 0.0, 2.0, 2.0, 5.0, 8.0, 0.0]);
    }

    #[test]
    fn bands_are_evenly_spread_and_found_by_position() {
        for layout in Layout::ALL {
            let frequencies = layout.frequencies();
            let axes = axes(layout, 800.0, 200.0);
            let step = 800.0 / frequencies.len() as f64;
            for (i, freq) in frequencies.iter().enumerate() {
                let x = axes.x(*freq);
                assert!((x - (i as f64 + 0.5) * step).abs() < 0.15 * step, "{freq}");
                assert_eq!(band_at(layout, &axes, x), i);
            }
            assert_eq!(band_at(layout, &axes, -50.0), 0);
            assert_eq!(band_at(layout, &axes, 900.0), frequencies.len() - 1);
        }
        assert_eq!(label(31.5), "31.5");
        assert_eq!(label(12_500.0), "12.5k");
    }
}
