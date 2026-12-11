// SPDX-License-Identifier: GPL-3.0-or-later
//! Graphic equalizer with fixed bands at the preferred frequencies of ISO 266.
//!
//! The bands are peaking filters of constant Q: their width, measured between the points of half
//! the gain in dB, does not depend on the gain. As in every equalizer of this kind, neighbouring
//! bands overlap and add up.

use serde::{Deserialize, Serialize};

use crate::biquad::{Filter, FilterKind};

/// Highest number of bands of any layout.
pub const MAX_BANDS: usize = 31;
/// Largest boost or cut of one band, in dB.
pub const MAX_GAIN_DB: f64 = 12.0;

const OCTAVES: [f64; 10] = [
    31.5, 63.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16_000.0,
];
const THIRDS: [f64; MAX_BANDS] = [
    20.0, 25.0, 31.5, 40.0, 50.0, 63.0, 80.0, 100.0, 125.0, 160.0, 200.0, 250.0, 315.0, 400.0,
    500.0, 630.0, 800.0, 1000.0, 1250.0, 1600.0, 2000.0, 2500.0, 3150.0, 4000.0, 5000.0, 6300.0,
    8000.0, 10_000.0, 12_500.0, 16_000.0, 20_000.0,
];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Layout {
    /// 10 bands, one octave apart.
    #[default]
    Octave,
    /// 31 bands, a third of an octave apart.
    ThirdOctave,
}

impl Layout {
    pub const ALL: [Self; 2] = [Self::Octave, Self::ThirdOctave];

    /// Band centres in Hz.
    #[must_use]
    pub const fn frequencies(self) -> &'static [f64] {
        match self {
            Self::Octave => &OCTAVES,
            Self::ThirdOctave => &THIRDS,
        }
    }

    /// Q of a filter as wide as the distance between two bands: √r / (r - 1) for the ratio r.
    #[must_use]
    pub fn q(self) -> f64 {
        let ratio = match self {
            Self::Octave => 2.0f64,
            Self::ThirdOctave => 2f64.cbrt(),
        };
        ratio.sqrt() / (ratio - 1.0)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GraphicEq {
    pub enabled: bool,
    pub layout: Layout,
    /// Gain of each band in dB. Missing ones count as 0.
    pub gains: Vec<f64>,
}

impl GraphicEq {
    #[must_use]
    pub fn gain(&self, band: usize) -> f64 {
        self.gains.get(band).copied().unwrap_or(0.0)
    }

    /// The bands as filters, whether or not the equalizer is turned on.
    pub fn filters(&self) -> impl Iterator<Item = Filter> {
        let q = self.layout.q();
        let frequencies = self.layout.frequencies().iter().enumerate();
        frequencies.map(move |(i, &freq)| {
            let gain = self.gain(i).clamp(-MAX_GAIN_DB, MAX_GAIN_DB);
            Filter::new(FilterKind::Peaking, freq, gain, q)
        })
    }

    /// Changes the number of bands while keeping the shape of the curve. All octave bands also
    /// exist among the third-octave ones, so going there and back changes nothing.
    pub fn set_layout(&mut self, layout: Layout) {
        if layout == self.layout {
            return;
        }
        let old = self.layout.frequencies();
        let gains = layout.frequencies().iter().map(|&freq| {
            let above = old.partition_point(|f| *f < freq);
            if above == 0 {
                return self.gain(0);
            }
            if above == old.len() {
                return self.gain(above - 1);
            }
            let (low, high) = (old[above - 1], old[above]);
            let position = (freq / low).ln() / (high / low).ln();
            let (from, to) = (self.gain(above - 1), self.gain(above));
            from + (to - from) * position
        });
        self.gains = gains.collect();
        self.layout = layout;
    }

    pub(crate) fn is_valid(&self) -> bool {
        self.gains.len() <= self.layout.frequencies().len()
            && self.gains.iter().all(|g| g.is_finite())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::response::chain_response_db;

    const FS: f64 = 48_000.0;

    fn single(layout: Layout, band: usize, gain: f64) -> Vec<Filter> {
        let mut gains = vec![0.0; layout.frequencies().len()];
        gains[band] = gain;
        let graphic = GraphicEq {
            enabled: true,
            layout,
            gains,
        };
        graphic.filters().collect()
    }

    #[test]
    fn layouts_follow_iso_266() {
        for (layout, count, ratio) in [
            (Layout::Octave, 10, 2.0f64),
            (Layout::ThirdOctave, 31, 2f64.cbrt()),
        ] {
            let f = layout.frequencies();
            assert_eq!(f.len(), count);
            for w in f.windows(2) {
                // Preferred numbers are rounded by up to about 2 %.
                assert!((w[1] / w[0] / ratio - 1.0).abs() < 0.03, "{w:?}");
            }
        }
        assert!((Layout::Octave.q() - f64::sqrt(2.0)).abs() < 1e-4);
        assert!((Layout::ThirdOctave.q() - 4.3185).abs() < 1e-4);
        assert!(OCTAVES.iter().all(|f| THIRDS.contains(f)));
    }

    #[test]
    fn each_of_the_31_bands_acts_at_its_own_frequency() {
        for (band, &freq) in THIRDS.iter().enumerate() {
            for gain in [-12.0, 6.0] {
                let filters = single(Layout::ThirdOctave, band, gain);
                let at = |f: f64| chain_response_db(&filters, &[f], FS)[0];
                assert!((at(freq) - gain).abs() < 1e-6, "{freq}");
                // An octave away hardly anything is left.
                assert!((at(freq / 2.0) / gain).abs() < 0.1, "{freq}");
            }
        }
    }

    #[test]
    fn the_width_of_a_band_does_not_depend_on_its_gain() {
        // Low in frequency, where the digital filter equals its analogue model.
        for (layout, band, width) in [
            (Layout::Octave, 3, 1.0),
            (Layout::ThirdOctave, 9, 1.0 / 3.0),
        ] {
            let centre = layout.frequencies()[band];
            for gain in [-12.0, -3.0, 1.0, 12.0] {
                let filters = single(layout, band, gain);
                for side in [-0.5, 0.5] {
                    let edge = centre * f64::exp2(side * width);
                    let level = chain_response_db(&filters, &[edge], FS)[0];
                    assert!(
                        (level - gain / 2.0).abs() < 0.03 * gain.abs(),
                        "{level} {gain}"
                    );
                }
            }
        }
    }

    #[test]
    fn changing_the_layout_keeps_the_curve() {
        let original = GraphicEq {
            enabled: true,
            layout: Layout::Octave,
            gains: vec![6.0, 4.0, 2.0, 0.0, -2.0, -4.0, 0.0, 3.0, 3.0, 5.0],
        };
        let mut graphic = original.clone();
        graphic.set_layout(Layout::ThirdOctave);
        assert_eq!(graphic.gains.len(), 31);
        assert_eq!((graphic.gain(0), graphic.gain(30)), (6.0, 5.0));
        assert!(graphic.gain(3) < 6.0 && graphic.gain(3) > graphic.gain(4));
        graphic.set_layout(Layout::Octave);
        assert_eq!(graphic, original);
    }
}
