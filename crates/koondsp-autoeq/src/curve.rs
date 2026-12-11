// SPDX-License-Identifier: GPL-3.0-or-later
//! Frequency response curves: parsing, interpolation, alignment and smoothing.

use thiserror::Error;

/// Level-versus-frequency curve with strictly increasing, positive frequencies.
#[derive(Debug, Clone, PartialEq)]
pub struct Curve {
    points: Vec<(f64, f64)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CurveError {
    #[error("no frequency/level pairs found")]
    NoData,
    #[error("the curve needs at least two different frequencies")]
    TooFewPoints,
    #[error("the curve does not overlap the 20 Hz – 20 kHz band sufficiently")]
    InsufficientRange,
}

/// How a curve is shifted vertically before it is compared with another one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Alignment {
    /// The level at this frequency becomes 0 dB.
    Frequency(f64),
    /// The mean level between these frequencies (evenly weighted per octave) becomes 0 dB.
    Band(f64, f64),
}

impl Default for Alignment {
    fn default() -> Self {
        Self::Frequency(1000.0)
    }
}

impl Curve {
    /// Builds a curve from unordered points. Non-finite and non-positive frequencies are
    /// dropped, and levels that share a frequency are averaged.
    ///
    /// # Errors
    /// Fails if fewer than two distinct frequencies remain, or if they do not cover at least
    /// 200 Hz – 5 kHz. Anything less cannot be equalised meaningfully.
    pub fn new(points: impl IntoIterator<Item = (f64, f64)>) -> Result<Self, CurveError> {
        let mut raw: Vec<(f64, f64)> = points
            .into_iter()
            .filter(|(f, db)| f.is_finite() && *f > 0.0 && db.is_finite())
            .collect();
        if raw.is_empty() {
            return Err(CurveError::NoData);
        }
        raw.sort_by(|a, b| a.0.total_cmp(&b.0));

        let points: Vec<(f64, f64)> = raw
            .chunk_by(|a, b| a.0 == b.0)
            .map(|same| {
                let sum: f64 = same.iter().map(|p| p.1).sum();
                (same[0].0, sum / same.len() as f64)
            })
            .collect();

        match (points.first(), points.last()) {
            _ if points.len() < 2 => Err(CurveError::TooFewPoints),
            (Some(first), Some(last)) if first.0 <= 200.0 && last.0 >= 5000.0 => {
                Ok(Self { points })
            }
            _ => Err(CurveError::InsufficientRange),
        }
    }

    /// Parses two-column text: `frequency level`, separated by whitespace, comma, semicolon or
    /// tab.
    ///
    /// Headers, comments and footers are skipped, and additional columns (phase, weighting) are
    /// ignored. Decimal commas are understood when the columns are not comma-separated.
    ///
    /// # Errors
    /// See [`Curve::new`].
    pub fn parse(text: &str) -> Result<Self, CurveError> {
        Self::new(text.lines().filter_map(parse_line))
    }

    #[must_use]
    pub fn points(&self) -> &[(f64, f64)] {
        &self.points
    }

    /// Level at `freq`, interpolated linearly over log-frequency.
    ///
    /// Outside the measured range the first or last level is held, because extrapolating a slope
    /// would invent data.
    #[must_use]
    pub fn at(&self, freq: f64) -> f64 {
        let next = self.points.partition_point(|p| p.0 < freq);
        if next == 0 {
            return self.points[0].1;
        }
        let Some(&(f1, y1)) = self.points.get(next) else {
            return self.points[next - 1].1;
        };
        let (f0, y0) = self.points[next - 1];
        y0 + (y1 - y0) * (freq / f0).ln() / (f1 / f0).ln()
    }

    #[must_use]
    pub fn resample(&self, freqs: &[f64]) -> Vec<f64> {
        freqs.iter().map(|&f| self.at(f)).collect()
    }

    /// Level that [`Alignment`] maps to 0 dB.
    #[must_use]
    pub fn reference_level(&self, alignment: Alignment) -> f64 {
        match alignment {
            Alignment::Frequency(f) => self.at(f),
            Alignment::Band(a, b) => {
                let (lo, hi) = (a.min(b), a.max(b));
                let n = 200;
                let sum: f64 = (0..=n)
                    .map(|i| self.at(lo * (hi / lo).powf(f64::from(i) / f64::from(n))))
                    .sum();
                sum / f64::from(n + 1)
            }
        }
    }
}

fn parse_line(line: &str) -> Option<(f64, f64)> {
    let line = line.trim().trim_start_matches('\u{feff}');
    // With another delimiter present, a comma must be a decimal mark ("20,5;81,2").
    let fields: Vec<&str> = if line.contains([';', '\t']) {
        line.split([';', '\t']).collect()
    } else if line.contains(", ") || !line.contains(' ') {
        line.split(',').collect()
    } else {
        line.split_whitespace().collect()
    };
    let mut numbers = fields
        .iter()
        .map(|s| s.trim().trim_end_matches(',').trim_matches('"'))
        .filter(|s| !s.is_empty())
        .map(|s| s.replace(',', ".").parse::<f64>().ok());
    Some((numbers.next()??, numbers.next()??))
}

/// Moving average `1/fraction` octaves wide on a logarithmic grid.
///
/// The window shrinks symmetrically near the ends, so slopes there are preserved.
#[must_use]
pub fn smooth(values: &[f64], points_per_octave: usize, fraction: f64) -> Vec<f64> {
    if fraction <= 0.0 || !fraction.is_finite() {
        return values.to_vec();
    }
    let half = (points_per_octave as f64 / fraction / 2.0).round() as usize;
    (0..values.len())
        .map(|i| {
            let h = half.min(i).min(values.len() - 1 - i);
            let window = &values[i - h..=i + h];
            window.iter().sum::<f64>() / window.len() as f64
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXPECTED: [(f64, f64); 3] = [(20.5, 81.25), (1000.0, 80.0), (20_000.0, -3.5)];

    #[test]
    fn parses_common_column_formats() {
        for text in [
            "20.5 81.25\n1000 80\n20000 -3.5",
            "frequency,raw\n20.5,81.25\n1000,80\n20000,-3.5\n",
            "\u{feff}20.5, 81.25\r\n1000.0, 80.0\r\n2e4, -3.5\r\n",
            "Frequency\tdB\tUnweighted\n20.5\t81.25\t0\n1000\t80\t0\n20000\t-3.5\t1\nsaved\t--\n",
            "20,5;81,25\n1000;80,0\n20000;-3,5",
            "20.5,\t81.25\n1000,\t80\n20000,\t-3.5",
            "20,5 81,25\n1000 80,0\n20000 -3,5",
            "\"20.5\",\"81.25\"\n\"1000\",\"80\"\n\"20000\",\"-3.5\"",
            "* REW V5.20\n* Freq(Hz) SPL(dB) Phase(degrees)\n20.5 81.25 12.0\n1000 80 3\n20000 -3.5 0",
            "frequency,raw,error\n20.5,81.25,1\n1000,80,2\n20000,-3.5,3",
        ] {
            let c = Curve::parse(text).unwrap_or_else(|e| panic!("{e}: {text}"));
            assert_eq!(c.points(), EXPECTED, "{text}");
        }
    }

    #[test]
    fn sorts_and_merges_points() {
        let c = Curve::new([
            (20_000.0, 1.0),
            (100.0, 2.0),
            (100.0, 4.0),
            (f64::NAN, 1.0),
            (0.0, 9.0),
        ])
        .unwrap();
        assert_eq!(c.points(), [(100.0, 3.0), (20_000.0, 1.0)]);
    }

    #[test]
    fn rejects_unusable_data() {
        assert_eq!(Curve::parse("hello\nworld"), Err(CurveError::NoData));
        assert_eq!(Curve::parse("1000 80"), Err(CurveError::TooFewPoints));
        assert_eq!(
            Curve::parse("1000 80\n2000 81"),
            Err(CurveError::InsufficientRange)
        );
    }

    #[test]
    fn interpolates_over_log_frequency_and_holds_the_ends() {
        let c = Curve::new([(100.0, 0.0), (10_000.0, 10.0)]).unwrap();
        assert!((c.at(1000.0) - 5.0).abs() < 1e-12);
        assert_eq!(c.at(100.0), 0.0);
        assert_eq!(c.at(10_000.0), 10.0);
        assert_eq!(c.at(20.0), 0.0);
        assert_eq!(c.at(20_000.0), 10.0);
    }

    #[test]
    fn alignment_reference_levels() {
        let c = Curve::new([(100.0, 0.0), (10_000.0, 10.0)]).unwrap();
        assert!((c.reference_level(Alignment::Frequency(1000.0)) - 5.0).abs() < 1e-12);
        assert!((c.reference_level(Alignment::Band(100.0, 1000.0)) - 2.5).abs() < 1e-9);
    }

    #[test]
    fn smoothing_preserves_lines_and_flattens_spikes() {
        let line: Vec<f64> = (0..100).map(f64::from).collect();
        for (a, b) in smooth(&line, 48, 12.0).iter().zip(&line) {
            assert!((a - b).abs() < 1e-9);
        }
        let mut spike = vec![0.0; 101];
        spike[50] = 5.0;
        let s = smooth(&spike, 48, 12.0);
        assert!(
            (s[50] - 1.0).abs() < 1e-12,
            "five-point window at 1/12 octave"
        );
        assert_eq!(s[47], 0.0);
        assert_eq!(smooth(&spike, 48, 0.0), spike);
    }
}
