// SPDX-License-Identifier: GPL-3.0-or-later
//! Reading and writing Equalizer APO configuration files.
//!
//! The reader follows Equalizer APO's own `BiQuadFilterFactory`, including the parts that are
//! easy to get wrong:
//!
//! * `LS`/`HS` give the *corner* frequency of the shelf and `LSC`/`HSC` the *centre* frequency.
//!   Kōon DSP stores centre frequencies, so corner frequencies are converted on import.
//! * A decimal comma is accepted, and `1.000` / `1,000` as a frequency means 1000 Hz, because
//!   Room EQ Wizard writes thousands separators.
//! * Several `Preamp` lines add up.
//!
//! Lines that cannot be represented are reported in [`Import::warnings`] and never dropped
//! silently.

use std::fmt::{self, Write as _};

use thiserror::Error;

use crate::{
    biquad::{BUTTERWORTH_Q, Filter, FilterKind},
    effects::Effects,
    preset::Preset,
};

/// Shelf slope Equalizer APO assumes when a shelf has neither Q nor slope.
const DEFAULT_SHELF_SLOPE: f64 = 0.9;
/// Q Equalizer APO assumes for a notch without one.
const DEFAULT_NOTCH_Q: f64 = 30.0;

/// Result of reading a configuration file.
#[derive(Debug, Clone, PartialEq)]
pub struct Import {
    pub preset: Preset,
    /// Lines that were understood only partially or not at all.
    pub warnings: Vec<Warning>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Warning {
    /// One-based line number, or the position in the list of filters for JSON.
    pub line: usize,
    pub reason: Reason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    /// A command other than `Preamp` or `Filter`, for example `GraphicEQ` or `Channel`.
    UnsupportedCommand(String),
    UnsupportedFilterType(String),
    MissingParameter(&'static str),
    InvalidPreamp,
    OutOfRange,
}

impl fmt::Display for Warning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: ", self.line)?;
        match &self.reason {
            Reason::UnsupportedCommand(c) => write!(f, "command \"{c}\" is not supported"),
            Reason::UnsupportedFilterType(t) => write!(f, "filter type \"{t}\" is not supported"),
            Reason::MissingParameter(p) => write!(f, "filter has no valid {p}"),
            Reason::InvalidPreamp => write!(f, "preamp value is not a number"),
            Reason::OutOfRange => write!(f, "filter parameters are out of range"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ParseError {
    #[error("the file contains no preamp and no filters")]
    NothingFound,
    /// A table of levels, such as the `.csv` files in AutoEq's results.
    #[error("the file contains a frequency response instead of filters")]
    FrequencyResponse,
    #[error("the file is damaged: {0}")]
    Damaged(String),
}

/// Parses the text of an Equalizer APO configuration file.
///
/// # Errors
/// Fails if the text contains neither a usable preamp nor a usable filter.
pub fn parse(text: &str) -> Result<Import, ParseError> {
    let mut preamp: Option<f64> = None;
    let mut filters = Vec::new();
    let mut warnings = Vec::new();

    for (index, raw) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        let line = raw.trim();
        // Like Equalizer APO, treat lines without a colon as prose.
        let Some((command, body)) = line.split_once(':') else {
            continue;
        };
        let command = command.trim();
        if line.starts_with('#') || command.is_empty() {
            continue;
        }

        let outcome = if command.eq_ignore_ascii_case("preamp") {
            match take_number(body).and_then(|n| parse_decimal(&n)) {
                Some(db) if db.abs() <= 100.0 => {
                    *preamp.get_or_insert(0.0) += db;
                    Ok(())
                }
                _ => Err(Reason::InvalidPreamp),
            }
        } else if starts_with_ignore_case(command, "filter") {
            parse_filter(body).map(|f| filters.extend(f))
        } else {
            Err(Reason::UnsupportedCommand(command.to_owned()))
        };

        if let Err(reason) = outcome {
            warnings.push(Warning {
                line: index + 1,
                reason,
            });
        }
    }

    if preamp.is_none() && filters.is_empty() {
        return Err(ParseError::NothingFound);
    }
    Ok(Import {
        preset: Preset {
            preamp_db: preamp.unwrap_or(0.0),
            filters,
            effects: Effects::default(),
        },
        warnings,
    })
}

/// Writes a preset in a form that Equalizer APO and [`parse`] read identically.
#[must_use]
pub fn write(preset: &Preset) -> String {
    let mut out = String::new();
    // Rounded down, so that rounding can never reintroduce clipping. The epsilon keeps values
    // that already have two decimals from losing another 0.01 dB to floating-point noise.
    let preamp = (preset.preamp_db * 100.0 + 1e-6).floor() / 100.0;
    // Adding 0.0 turns a possible -0.0 into 0.0.
    let _ = writeln!(out, "Preamp: {:.2} dB", preamp + 0.0);

    for (i, f) in preset.filters.iter().enumerate() {
        let state = if f.enabled { "ON" } else { "OFF" };
        let kind = match f.kind {
            FilterKind::Peaking => "PK",
            FilterKind::LowShelf => "LSC",
            FilterKind::HighShelf => "HSC",
            FilterKind::LowPass => "LPQ",
            FilterKind::HighPass => "HPQ",
            FilterKind::BandPass => "BP",
            FilterKind::Notch => "NO",
        };
        // At most two decimals: exactly three would be read back as a thousands separator.
        let freq = trim_zeros(format!("{:.2}", f.freq));
        let _ = write!(out, "Filter {}: {state} {kind} Fc {freq} Hz", i + 1);
        if f.kind.uses_gain() {
            let _ = write!(out, " Gain {:.2} dB", f.gain_db);
        }
        let _ = writeln!(out, " Q {:.3}", f.q);
    }
    out
}

/// Returns `Ok(None)` for lines that are legitimately empty, such as `Filter 9: ON None`.
fn parse_filter(body: &str) -> Result<Option<Filter>, Reason> {
    let body = body.trim_start();
    let (state, rest) = split_word(body);
    let enabled = match state.to_ascii_uppercase().as_str() {
        "ON" => true,
        "OFF" => false,
        _ => return Err(Reason::MissingParameter("ON/OFF state")),
    };
    let (type_name, params) = split_word(rest);
    let type_upper = type_name.to_ascii_uppercase();
    let (kind, is_corner_type) = match type_upper.as_str() {
        "" | "NONE" => return Ok(None),
        "PK" | "PEQ" | "MODAL" => (FilterKind::Peaking, false),
        "LS" => (FilterKind::LowShelf, true),
        "HS" => (FilterKind::HighShelf, true),
        "LSC" | "LSQ" => (FilterKind::LowShelf, false),
        "HSC" | "HSQ" => (FilterKind::HighShelf, false),
        "LP" | "LPQ" => (FilterKind::LowPass, false),
        "HP" | "HPQ" => (FilterKind::HighPass, false),
        "BP" => (FilterKind::BandPass, false),
        "NO" => (FilterKind::Notch, false),
        _ => return Err(Reason::UnsupportedFilterType(type_name.to_owned())),
    };

    let freq = number_after(params, "fc")
        .and_then(|n| parse_frequency(&n))
        .ok_or(Reason::MissingParameter("frequency"))?;
    let gain_db = if kind.uses_gain() {
        number_after(params, "gain")
            .and_then(|n| parse_decimal(&n))
            .ok_or(Reason::MissingParameter("gain"))?
    } else {
        0.0
    };
    let explicit_q = number_after(params, "q").and_then(|n| parse_decimal(&n));
    let bandwidth = number_after(params, "bw oct").and_then(|n| parse_decimal(&n));

    let mut filter = Filter {
        enabled,
        kind,
        freq,
        gain_db,
        q: BUTTERWORTH_Q,
    };

    if matches!(kind, FilterKind::LowShelf | FilterKind::HighShelf) {
        // "LS 6 dB Fc ..." states the slope right after the type; 12 dB is the steepest (S = 1).
        let slope = take_number(params)
            .and_then(|n| parse_decimal(&n))
            .map(|db| db / 12.0);
        let a = 10f64.powf(gain_db / 40.0);
        let spread = a + 1.0 / a;
        let is_explicit = slope.is_some() || explicit_q.is_some();
        let s = match (slope, explicit_q) {
            (Some(s), _) => s,
            (None, Some(q)) => {
                filter.q = q;
                1.0 / ((1.0 / (q * q) - 2.0) / spread + 1.0)
            }
            (None, None) => DEFAULT_SHELF_SLOPE,
        };
        if slope.is_some() || explicit_q.is_none() {
            filter.q = 1.0 / (spread * (1.0 / s - 1.0) + 2.0).sqrt();
        }
        // Equalizer APO applies the corner conversion only when Q or slope was given.
        if is_corner_type && is_explicit {
            let factor = 10f64.powf(gain_db.abs() / 80.0 / s);
            if kind == FilterKind::LowShelf {
                filter.freq *= factor;
            } else {
                filter.freq /= factor;
            }
        }
    } else {
        filter.q = match (bandwidth, explicit_q) {
            (Some(bw), _) => 1.0 / (2.0 * (std::f64::consts::LN_2 / 2.0 * bw).sinh()),
            (None, Some(q)) => q,
            (None, None) => match kind {
                FilterKind::Peaking => return Err(Reason::MissingParameter("Q or bandwidth")),
                FilterKind::Notch => DEFAULT_NOTCH_Q,
                _ => BUTTERWORTH_Q,
            },
        };
    }

    if is_in_range(&filter) {
        Ok(Some(filter))
    } else {
        Err(Reason::OutOfRange)
    }
}

/// Whether a filter from a file is one that somebody may have meant.
pub(crate) fn is_in_range(filter: &Filter) -> bool {
    filter.is_valid()
        && (1.0..=96_000.0).contains(&filter.freq)
        && filter.gain_db.abs() <= 60.0
        && (0.01..=1000.0).contains(&filter.q)
}

fn starts_with_ignore_case(s: &str, prefix: &str) -> bool {
    s.get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

fn split_word(s: &str) -> (&str, &str) {
    let s = s.trim_start();
    s.split_at(s.find(char::is_whitespace).unwrap_or(s.len()))
}

/// Finds `key` as a separate word (case-insensitive) and returns the number that follows it.
fn number_after(s: &str, key: &str) -> Option<String> {
    let mut previous_is_space = true;
    for (i, c) in s.char_indices() {
        if previous_is_space
            && starts_with_ignore_case(&s[i..], key)
            && let Some(n) = take_number(&s[i + key.len()..])
        {
            return Some(n);
        }
        previous_is_space = c.is_whitespace();
    }
    None
}

/// Reads the number at the start of `s`, after optional whitespace.
pub(crate) fn take_number(s: &str) -> Option<String> {
    let n: String = s
        .trim_start()
        .chars()
        .take_while(|c| matches!(c, '0'..='9' | '+' | '-' | '.' | ',' | '\u{a0}' | '\u{202f}'))
        .filter(|c| !matches!(c, '\u{a0}' | '\u{202f}'))
        .collect();
    n.contains(|c: char| c.is_ascii_digit()).then_some(n)
}

pub(crate) fn parse_decimal(s: &str) -> Option<f64> {
    s.replace(',', ".").parse().ok()
}

fn parse_frequency(s: &str) -> Option<f64> {
    let normalized = s.replace(',', ".");
    let (whole, fraction) = normalized
        .rsplit_once('.')
        .unwrap_or((normalized.as_str(), ""));
    let whole = whole.replace('.', "");
    // Exactly three digits after the last separator: it separates thousands.
    if fraction.len() == 3 {
        format!("{whole}{fraction}").parse().ok()
    } else {
        format!("{whole}.{fraction}0").parse().ok()
    }
}

fn trim_zeros(s: String) -> String {
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::response::{chain_response_db, peak_gain_db, standard_grid};

    const FS: f64 = 48_000.0;

    fn one(line: &str) -> Filter {
        let import = parse(line).unwrap();
        assert_eq!(import.warnings, []);
        assert_eq!(import.preset.filters.len(), 1);
        import.preset.filters[0]
    }

    fn reason(line: &str) -> Reason {
        let text = format!("Preamp: 0 dB\n{line}");
        parse(&text).unwrap().warnings.remove(0).reason
    }

    #[test]
    fn reads_a_typical_autoeq_export() {
        let text = "\u{feff}Preamp: -6.2 dB\r\n\
            Filter 1: ON LSC Fc 105 Hz Gain 5.5 dB Q 0.70\r\n\
            Filter 2: ON PK Fc 2310 Hz Gain -3.1 dB Q 1.82\r\n\
            Filter 3: OFF HSC Fc 10000 Hz Gain -2.0 dB Q 0.70\r\n";
        let Import { preset, warnings } = parse(text).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(preset.preamp_db, -6.2);
        assert_eq!(
            preset.filters[0],
            Filter::new(FilterKind::LowShelf, 105.0, 5.5, 0.7)
        );
        assert_eq!(
            preset.filters[1],
            Filter::new(FilterKind::Peaking, 2310.0, -3.1, 1.82)
        );
        assert!(!preset.filters[2].enabled);
        assert_eq!(preset.filters[2].kind, FilterKind::HighShelf);
    }

    #[test]
    fn tolerates_spacing_case_and_missing_numbers() {
        let f = one("filter: on pk   fc 100Hz   gain +3dB  q 1");
        assert_eq!(f, Filter::new(FilterKind::Peaking, 100.0, 3.0, 1.0));
        let f = one("Filter  12 : ON  PEQ  Fc   63,5 Hz  Gain  -2,5 dB  Q  4,36");
        assert_eq!(f, Filter::new(FilterKind::Peaking, 63.5, -2.5, 4.36));
    }

    #[test]
    fn understands_thousands_separators_in_frequencies() {
        for (text, hz) in [
            ("1.000", 1000.0),
            ("1,000", 1000.0),
            ("10,500.5", 10500.5),
            ("10.500,25", 10500.25),
            ("1\u{a0}250", 1250.0),
            ("99.5", 99.5),
            ("20", 20.0),
        ] {
            let f = one(&format!("Filter: ON PK Fc {text} Hz Gain 1 dB Q 1"));
            assert_eq!(f.freq, hz, "{text}");
        }
    }

    #[test]
    fn plain_shelves_use_the_corner_frequency() {
        // With S = 1 the corner lies 10^(|gain|/80) below the centre.
        let f = one("Filter: ON LS 12 dB Fc 100 Hz Gain 8 dB");
        assert!((f.freq - 100.0 * 10f64.powf(0.1)).abs() < 1e-9);
        assert!((f.q - BUTTERWORTH_Q).abs() < 1e-12);

        let f = one("Filter: ON HS Fc 1000 Hz Gain 8 dB Q 0.7071067811865476");
        assert!((f.freq - 1000.0 / 10f64.powf(0.1)).abs() < 1e-6);

        let f = one("Filter: ON LSC Fc 100 Hz Gain 8 dB Q 0.7");
        assert_eq!(f.freq, 100.0);
    }

    #[test]
    fn shelf_without_q_uses_the_default_slope_at_the_given_frequency() {
        let f = one("Filter: ON LS Fc 100 Hz Gain 6 dB");
        assert_eq!(f.freq, 100.0);
        let a = 10f64.powf(6.0 / 40.0);
        let expected = 1.0 / ((a + 1.0 / a) * (1.0 / 0.9 - 1.0) + 2.0f64).sqrt();
        assert!((f.q - expected).abs() < 1e-12);
    }

    #[test]
    fn reads_other_types_and_their_default_q() {
        assert_eq!(one("Filter: ON LP Fc 80 Hz").q, BUTTERWORTH_Q);
        assert_eq!(one("Filter: ON HPQ Fc 30 Hz Q 1.2").q, 1.2);
        assert_eq!(one("Filter: ON BP Fc 1000 Hz").kind, FilterKind::BandPass);
        assert_eq!(one("Filter: ON NO Fc 50 Hz").q, 30.0);
        // One octave of bandwidth is Q = 1.414.
        let f = one("Filter: ON PK Fc 1000 Hz Gain 3 dB BW Oct 1.0");
        assert!((f.q - std::f64::consts::SQRT_2).abs() < 1e-3);
    }

    #[test]
    fn reports_what_it_cannot_represent() {
        assert_eq!(
            reason("GraphicEQ: 20 -1.0; 21 -1.2"),
            Reason::UnsupportedCommand("GraphicEQ".into())
        );
        assert_eq!(
            reason("Filter 1: ON AP Fc 100 Hz Q 1"),
            Reason::UnsupportedFilterType("AP".into())
        );
        assert_eq!(
            reason("Filter 1: ON PK Gain 3 dB Q 1"),
            Reason::MissingParameter("frequency")
        );
        assert_eq!(
            reason("Filter 1: ON PK Fc 100 Hz Q 1"),
            Reason::MissingParameter("gain")
        );
        assert_eq!(
            reason("Filter 1: ON PK Fc 100 Hz Gain 3 dB"),
            Reason::MissingParameter("Q or bandwidth")
        );
        assert_eq!(
            reason("Filter 1: ON PK Fc 100 Hz Gain 3 dB Q 0"),
            Reason::OutOfRange
        );
        assert_eq!(reason("Preamp: loud"), Reason::InvalidPreamp);
        let import = parse("Preamp: -1 dB\n\nDevice: Speakers").unwrap();
        assert_eq!(import.warnings[0].line, 3);
    }

    #[test]
    fn ignores_comments_prose_and_unused_slots() {
        let import = parse(
            "# Preamp: -20 dB\nEqualizer settings\nPreamp: -3 dB\nPreamp: -1.5 dB\nFilter 9: ON None\n",
        )
        .unwrap();
        assert_eq!(import.preset.preamp_db, -4.5);
        assert!(import.preset.filters.is_empty());
        assert!(import.warnings.is_empty());
    }

    #[test]
    fn rejects_files_without_any_content() {
        for text in ["", "hello", "# Preamp: -1 dB", "20 0.5\n30 0.7", "héé: ğü"] {
            assert_eq!(parse(text), Err(ParseError::NothingFound));
        }
    }

    #[test]
    fn written_presets_read_back_identically() {
        let mut filters: Vec<Filter> = FilterKind::ALL
            .iter()
            .enumerate()
            .map(|(i, &kind)| {
                let gain = if kind.uses_gain() { -3.25 } else { 0.0 };
                Filter::new(kind, 1234.56 * (i + 1) as f64, gain, 1.234)
            })
            .collect();
        filters[3].enabled = false;
        filters[0].freq = 1000.0;
        let preset = Preset {
            preamp_db: -4.5,
            filters,
            ..Preset::default()
        };
        let import = parse(&write(&preset)).unwrap();
        assert!(import.warnings.is_empty());
        assert_eq!(import.preset.filters.len(), preset.filters.len());
        let grid = standard_grid();
        let before = chain_response_db(&preset.filters, &grid, FS);
        let after = chain_response_db(&import.preset.filters, &grid, FS);
        for (a, b) in before.iter().zip(&after) {
            assert!((a - b).abs() < 0.01, "{a} {b}");
        }
    }

    #[test]
    fn written_preamp_never_under_compensates() {
        let filters = vec![Filter::new(FilterKind::Peaking, 1000.0, 6.0, 1.0); 1];
        for peak in [6.001, 6.004, 6.009, 5.999] {
            let mut filters = filters.clone();
            filters[0].gain_db = peak;
            let preset = Preset::with_auto_preamp(filters.clone(), FS);
            let written = parse(&write(&preset)).unwrap().preset.preamp_db;
            assert!(written + peak_gain_db(&filters, FS) <= 1e-6, "{written}");
            assert!(written > preset.preamp_db - 0.011);
        }
        assert!(write(&Preset::default()).starts_with("Preamp: 0.00 dB\n"));
        let exact = Preset {
            preamp_db: -6.3,
            filters: vec![],
            ..Preset::default()
        };
        assert!(write(&exact).starts_with("Preamp: -6.30 dB\n"));
    }
}
