// SPDX-License-Identifier: GPL-3.0-or-later
//! Headphone corrections in the format of ViPER-DDC (`.vdc`), as used by ViPER4Android and
//! JamesDSP.
//!
//! Such a file contains nothing but coefficients, once for 44.1 kHz and once for 48 kHz:
//!
//! ```text
//! SR_44100:b0,b1,b2,a1,a2,b0,b1,b2,a1,a2,…
//! SR_48000:b0,b1,b2,a1,a2,b0,b1,b2,a1,a2,…
//! ```
//!
//! The feedback coefficients are stored with the opposite sign of the usual notation, in which
//! [`Settings`] keeps them. They cannot be turned into the parameters of ordinary equalizer bands
//! without loss, so they form an equalizer of their own. At other sample rates, each filter is
//! converted by way of its analogue model, such that its centre frequency stays exact.

use std::f64::consts::PI;

use serde::{Deserialize, Serialize};

use crate::{
    biquad::Coefficients,
    eqapo::{ParseError, Reason, Warning},
};

/// Highest number of filters for one sample rate.
pub const MAX_SECTIONS: usize = 64;
/// How far from the unit circle poles have to stay.
const MARGIN: f64 = 1e-6;

/// One filter: b0, b1, b2, a1 and a2 in the usual notation, with a0 = 1.
pub type Section = [f64; 5];

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub enabled: bool,
    /// Name to show to the user.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sections_44100: Vec<Section>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sections_48000: Vec<Section>,
}

impl Settings {
    /// Whether there is nothing to play.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.sections_44100.is_empty() && self.sections_48000.is_empty()
    }

    /// The filters for a sample rate, whether or not they are turned on.
    pub fn coefficients(&self, sample_rate: f64) -> impl Iterator<Item = Coefficients> + '_ {
        for_rate(&self.sections_44100, &self.sections_48000, sample_rate)
    }

    pub(crate) fn is_valid(&self) -> bool {
        [&self.sections_44100, &self.sections_48000]
            .iter()
            .all(|sections| {
                sections.len() <= MAX_SECTIONS
                    && sections
                        .iter()
                        .all(|s| s.iter().all(|x| x.is_finite()) && coefficients(s).is_stable())
            })
    }
}

/// The same in a fixed size, for the audio thread.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Sections {
    sections: [[Section; MAX_SECTIONS]; 2],
    counts: [usize; 2],
}

impl Sections {
    pub const EMPTY: Self = Self {
        sections: [[[0.0; 5]; MAX_SECTIONS]; 2],
        counts: [0; 2],
    };

    pub fn new(settings: &Settings) -> Self {
        let mut this = Self::EMPTY;
        let lists = [&settings.sections_44100, &settings.sections_48000];
        for ((target, count), list) in this.sections.iter_mut().zip(&mut this.counts).zip(lists) {
            *count = list.len().min(MAX_SECTIONS);
            target[..*count].copy_from_slice(&list[..*count]);
        }
        this
    }

    pub fn coefficients(&self, sample_rate: f64) -> impl Iterator<Item = Coefficients> + '_ {
        let [first, second] = &self.sections;
        let [a, b] = self.counts;
        for_rate(&first[..a], &second[..b], sample_rate)
    }
}

/// Chooses the list that fits best and converts it if necessary.
fn for_rate<'a>(
    at_44100: &'a [Section],
    at_48000: &'a [Section],
    sample_rate: f64,
) -> impl Iterator<Item = Coefficients> + 'a {
    let is_multiple_of_44100 = sample_rate % 11_025.0 == 0.0;
    let use_44100 = at_48000.is_empty() || (is_multiple_of_44100 && !at_44100.is_empty());
    let (sections, rate) = if use_44100 {
        (at_44100, 44_100.0)
    } else {
        (at_48000, 48_000.0)
    };
    sections
        .iter()
        .map(move |s| convert(coefficients(s), rate, sample_rate))
}

const fn coefficients(&[b0, b1, b2, a1, a2]: &Section) -> Coefficients {
    Coefficients { b0, b1, b2, a1, a2 }
}

/// Recreates a filter at another sample rate.
///
/// With s = (1 - z⁻¹) / (1 + z⁻¹), a digital filter becomes an analogue one. Its centre frequency is
/// the tangent of half the digital one. Scaling s such that the tangent fits the new rate and
/// going back gives exactly the filter that the usual formulas yield for that rate.
fn convert(c: Coefficients, from: f64, to: f64) -> Coefficients {
    if from == to {
        return c;
    }
    // Coefficients of 1, s and s².
    let analogue = |c0: f64, c1: f64, c2: f64| [c0 + c1 + c2, 2.0 * (c0 - c2), c0 - c1 + c2];
    let numerator = analogue(c.b0, c.b1, c.b2);
    let denominator = analogue(1.0, c.a1, c.a2);
    let natural = |[p0, _, p2]: [f64; 3]| (p0 / p2).sqrt();
    // Positive for all stable filters. The poles and zeros of a shelf lie on either side of its
    // centre, at the same distance. Pass filters have no such zeros.
    let poles = natural(denominator);
    let zeros = Some(natural(numerator)).filter(|z| (0.1..10.0).contains(&(z / poles)));
    let natural = (poles * zeros.unwrap_or(poles)).sqrt();
    let freq = natural.atan() / PI * from;
    let target = (PI * freq.min(to * 0.499) / to).tan();
    let scale = natural / target;
    let digital = |[p0, p1, p2]: [f64; 3]| {
        let (p1, p2) = (p1 * scale, p2 * scale * scale);
        [p0 + p1 + p2, 2.0 * (p0 - p2), p0 - p1 + p2]
    };
    let [b0, b1, b2] = digital(numerator);
    let [a0, a1, a2] = digital(denominator);
    Coefficients {
        b0: b0 / a0,
        b1: b1 / a0,
        b2: b2 / a0,
        a1: a1 / a0,
        a2: a2 / a0,
    }
}

/// Whether a text looks like a `.vdc` file.
#[must_use]
pub fn is_ddc(text: &str) -> bool {
    blocks(text).next().is_some()
}

/// Reads a `.vdc` file. The result is turned on and has no name yet.
///
/// # Errors
/// Fails if the text contains no complete filter, or filters that would not be stable.
pub fn parse(text: &str) -> Result<(Settings, Vec<Warning>), ParseError> {
    let mut settings = Settings {
        enabled: true,
        ..Settings::default()
    };
    let mut warnings = Vec::new();
    for (rate, line, content) in blocks(text) {
        let warning = |reason| Warning { line, reason };
        let target = match rate {
            44_100 => &mut settings.sections_44100,
            48_000 => &mut settings.sections_48000,
            _ => {
                let name = format!("SR_{rate}");
                warnings.push(warning(Reason::UnsupportedCommand(name)));
                continue;
            }
        };
        let mut numbers = Vec::new();
        let separators = |c: char| c == ',' || c == ';' || c.is_whitespace();
        for word in content.split(separators).filter(|w| !w.is_empty()) {
            match word.parse::<f64>() {
                Ok(number) if number.is_finite() => numbers.push(number),
                // A missing number would shift all others into the wrong place.
                _ => return Err(ParseError::Damaged(format!("line {line}: \"{word}\""))),
            }
        }
        let (sections, rest) = numbers.as_chunks::<5>();
        if !rest.is_empty() {
            warnings.push(warning(Reason::MissingParameter("coefficients")));
        }
        if sections.len() > MAX_SECTIONS {
            let reason = format!("more than {MAX_SECTIONS} filters");
            return Err(ParseError::Damaged(reason));
        }
        *target = usual_notation(sections)
            .ok_or_else(|| ParseError::Damaged(format!("line {line}: unstable filter")))?;
    }
    if settings.is_empty() {
        return Err(ParseError::NothingFound);
    }
    Ok((settings, warnings))
}

/// Finds `SR_48000:` and the like. Returns the sample rate, the line and what follows.
fn blocks(text: &str) -> impl Iterator<Item = (u32, usize, &str)> {
    let starts = text.match_indices("SR_").map(|(i, _)| i);
    let ends = starts.clone().skip(1).chain([text.len()]);
    starts.zip(ends).filter_map(|(start, end)| {
        let (rate, content) = text[start + 3..end].split_once(':')?;
        let line = text[..start].lines().count().max(1);
        let is_start = start == 0 || text[..start].ends_with('\n');
        let line = if is_start && start > 0 {
            line + 1
        } else {
            line
        };
        Some((rate.trim().parse().ok()?, line, content))
    })
}

/// Converts the feedback coefficients. Should all filters of a file only be stable without that,
/// its author followed the usual notation.
fn usual_notation(sections: &[Section]) -> Option<Vec<Section>> {
    let with_sign = |sign: f64| -> Option<Vec<Section>> {
        let sections = sections.iter();
        sections
            .map(|&[b0, b1, b2, a1, a2]| stabilized([b0, b1, b2, sign * a1, sign * a2]))
            .collect()
    };
    with_sign(-1.0).or_else(|| with_sign(1.0))
}

/// Accepts stable filters, and those that only rounding separates from being stable. Some tools
/// write filters whose poles lie on the unit circle, cancelled by zeros at the same place. Such
/// poles and zeros are moved inwards together, which changes next to nothing.
fn stabilized(section: Section) -> Option<Section> {
    let [b0, b1, b2, a1, a2] = section;
    let discriminant = a1 * a1 / 4.0 - a2;
    let radius = if discriminant < 0.0 {
        a2.sqrt()
    } else {
        a1.abs() / 2.0 + discriminant.sqrt()
    };
    if radius <= 1.0 - MARGIN {
        return Some(section);
    }
    let r = (1.0 - MARGIN) / radius;
    (radius <= 1.0 + MARGIN).then_some([b0, b1 * r, b2 * r * r, a1 * r, a2 * r * r])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        biquad::{Biquad, Filter, FilterKind},
        response::{chain_response_db, sections_response_db, standard_grid},
    };
    use std::fmt::Write as _;

    const FILTERS: [Filter; 5] = [
        Filter::new(FilterKind::Peaking, 60.0, 4.0, 0.7),
        Filter::new(FilterKind::Peaking, 2800.0, -5.0, 2.5),
        Filter::new(FilterKind::Peaking, 9000.0, 6.0, 4.0),
        Filter::new(FilterKind::LowShelf, 105.0, 3.0, 0.7),
        Filter::new(FilterKind::HighShelf, 10_000.0, -4.0, 0.7),
    ];

    /// Writes a file the way ViPER DDC Toolbox does.
    fn write(filters: &[Filter], sign: f64) -> String {
        let mut text = String::new();
        for rate in [44_100.0, 48_000.0] {
            let numbers: Vec<String> = filters
                .iter()
                .map(|f| f.coefficients(rate))
                .flat_map(|c| [c.b0, c.b1, c.b2, sign * c.a1, sign * c.a2])
                .map(|x| x.to_string())
                .collect();
            let _ = writeln!(text, "SR_{rate}:{}", numbers.join(","));
        }
        text
    }

    #[track_caller]
    fn same_response(settings: &Settings, rate: f64) {
        let grid: Vec<f64> = standard_grid()
            .into_iter()
            .filter(|f| *f < rate * 0.45)
            .collect();
        let chain: Vec<_> = settings.coefficients(rate).collect();
        let actual = sections_response_db(&chain, &grid, rate);
        let expected = chain_response_db(&FILTERS, &grid, rate);
        for ((a, b), f) in actual.iter().zip(&expected).zip(&grid) {
            assert!((a - b).abs() < 1e-6, "{a} {b} at {f} Hz, {rate}");
        }
    }

    #[test]
    fn coefficients_are_read_exactly_for_both_rates() {
        for sign in [-1.0, 1.0] {
            let (settings, warnings) = parse(&write(&FILTERS, sign)).unwrap();
            assert_eq!(warnings, []);
            assert!(settings.enabled && settings.is_valid());
            assert_eq!(settings.sections_44100.len(), FILTERS.len());
            for rate in [44_100.0, 48_000.0] {
                let read: Vec<_> = settings.coefficients(rate).collect();
                let expected = FILTERS.map(|f| f.coefficients(rate));
                assert_eq!(read, expected);
            }
        }
    }

    #[test]
    fn other_rates_get_the_filters_they_would_have_been_made_with() {
        let (settings, _) = parse(&write(&FILTERS, -1.0)).unwrap();
        for rate in [
            32_000.0, 88_200.0, 96_000.0, 176_400.0, 192_000.0, 384_000.0,
        ] {
            same_response(&settings, rate);
            assert!(settings.coefficients(rate).all(|c| c.is_stable()));
        }
        // One list is enough.
        let text = write(&FILTERS, -1.0);
        let (only_48000, _) = parse(text.lines().nth(1).unwrap()).unwrap();
        assert!(only_48000.sections_44100.is_empty());
        same_response(&only_48000, 44_100.0);
    }

    #[test]
    fn real_files_have_filters_at_the_edge_of_stability() {
        // From "Beyerdynamic DT770-80", made with ViPER DDC Toolbox
        let text = "SR_44100:0.998734355950096,-1.99282366314795,0.994268042195585,\
                    1.99282366314795,-0.993002398145681,1.0839269140212,-5.21122022243679E-14,\
                    -1.08392691402115,5.21122022243679E-14,0.999999999999948\r\n";
        let (settings, warnings) = parse(text).unwrap();
        assert_eq!(warnings, []);
        assert!(settings.is_valid());
        let mut filter = Biquad::new(settings.coefficients(44_100.0).nth(1).unwrap());
        let mut peak = 0.0f64;
        for i in 0..441_000 {
            let y = filter.process((f64::from(i) * 0.1).sin());
            if i > 400_000 {
                peak = peak.max(y.abs());
            }
        }
        // It amounts to a plain gain.
        assert!((peak - 1.0839).abs() < 0.01, "{peak}");
    }

    #[test]
    fn spacing_and_order_do_not_matter() {
        let text =
            "\u{feff}; made by hand\nSR_48000 : 1, 0 ,0,\n 0.5, 0\n\nSR_44100:\t1 0 0 0.25 0,\n";
        let (settings, warnings) = parse(text).unwrap();
        assert_eq!(warnings, []);
        assert_eq!(settings.sections_48000, [[1.0, 0.0, 0.0, -0.5, 0.0]]);
        assert_eq!(settings.sections_44100, [[1.0, 0.0, 0.0, -0.25, 0.0]]);
    }

    #[test]
    fn damaged_files_are_refused_or_reported() {
        let incomplete = "SR_44100:1,0,0,0,0,1,0\nSR_96000:1,0,0,0,0\n";
        let (settings, warnings) = parse(incomplete).unwrap();
        assert_eq!(settings.sections_44100.len(), 1);
        let reasons = [
            (1, Reason::MissingParameter("coefficients")),
            (2, Reason::UnsupportedCommand("SR_96000".into())),
        ];
        assert_eq!(
            warnings,
            reasons.map(|(line, reason)| Warning { line, reason })
        );

        for text in [
            "",
            "SR_44100",
            "SR_44100:",
            "SR_x:1,2,3,4,5",
            "SR_48000:1,2\n",
        ] {
            assert_eq!(parse(text), Err(ParseError::NothingFound), "{text}");
        }
        let many = format!("SR_44100:{}", "1,0,0,0,0,".repeat(MAX_SECTIONS + 1));
        for text in [
            "SR_44100:1,0,x,0,0",
            "SR_44100:1,0,NaN,0,0",
            // Unstable with either sign
            "SR_44100:1,0,0,3,0",
            &many,
        ] {
            assert!(matches!(parse(text), Err(ParseError::Damaged(_))), "{text}");
        }
    }
}
