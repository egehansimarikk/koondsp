// SPDX-License-Identifier: GPL-3.0-or-later
//! Reading equalizer presets in any supported format, recognised by content:
//!
//! * Equalizer APO text, see [`eqapo`].
//! * JSON. There is no standard for it, so this looks for the first list of filters, wherever it
//!   is, and accepts the usual names for its fields. That covers objects like AutoEq's own
//!   (`fc`, `gain`, `q`, `type: "LOW_SHELF"`) and the presets of EasyEffects.
//! * CSV with a header line that names at least a frequency, a gain and a Q column.
//! * ViPER-DDC (`.vdc`), see [`ddc`]. Its filters do not become equalizer bands, but part of the
//!   effects.
//!
//! AutoEq also publishes CSV files with frequency responses. They contain no filters, which is
//! reported as an error of its own.

use serde_json::{Map, Value};

use crate::{
    biquad::{BUTTERWORTH_Q, Filter, FilterKind},
    ddc,
    effects::Effects,
    eqapo::{self, Import, ParseError, Reason, Warning, parse_decimal, take_number},
    preset::Preset,
};

// All names are compared in lower case without any punctuation.
const FREQ: &[&str] = &[
    "fc",
    "frequency",
    "freq",
    "f",
    "frequencyhz",
    "freqhz",
    "fchz",
    "centerfrequency",
    "centrefrequency",
];
const GAIN: &[&str] = &["gain", "gaindb", "g"];
const Q: &[&str] = &["q", "qfactor", "quality"];
const KIND: &[&str] = &["type", "filtertype", "kind", "shape", "filter"];
const ON: &[&str] = &["enabled", "on", "active", "state", "status"];
const OFF: &[&str] = &["mute", "muted", "disabled", "bypass"];
const PREAMP: &[&str] = &["preamp", "preampdb", "preampgain", "inputgain"];
/// Columns of AutoEq's frequency response files.
const RESPONSE: &[&str] = &[
    "raw",
    "smoothed",
    "equalization",
    "parametriceq",
    "spl",
    "db",
];

/// Reads a preset.
///
/// # Errors
/// Fails if the text contains no usable settings.
pub fn parse(text: &str) -> Result<Import, ParseError> {
    let content = text.trim_start_matches('\u{feff}').trim_start();
    if content.starts_with(['{', '[']) {
        return parse_json(content);
    }
    if ddc::is_ddc(content) {
        let (ddc, warnings) = ddc::parse(content)?;
        let mut preset = Preset::default();
        preset.effects.ddc = ddc;
        return Ok(Import { preset, warnings });
    }
    parse_csv(text).unwrap_or_else(|| eqapo::parse(text))
}

/// One filter as found in the file. Missing parts are `None`.
struct Raw {
    kind: Option<String>,
    freq: Option<f64>,
    gain: Option<f64>,
    q: Option<f64>,
    enabled: bool,
}

impl Raw {
    /// Returns `Ok(None)` for unused slots.
    fn into_filter(self) -> Result<Option<Filter>, Reason> {
        let kind = match self.kind {
            None => FilterKind::Peaking,
            Some(name) => match kind_by_name(&name) {
                Some(kind) => kind,
                None if matches!(normalized(&name).as_str(), "off" | "none" | "") => {
                    return Ok(None);
                }
                None => return Err(Reason::UnsupportedFilterType(name)),
            },
        };
        let gain_db = if kind.uses_gain() {
            self.gain.ok_or(Reason::MissingParameter("gain"))?
        } else {
            0.0
        };
        let q = match (self.q, kind) {
            (Some(q), _) => q,
            (None, FilterKind::Peaking | FilterKind::BandPass | FilterKind::Notch) => {
                return Err(Reason::MissingParameter("Q or bandwidth"));
            }
            (None, _) => BUTTERWORTH_Q,
        };
        let filter = Filter {
            enabled: self.enabled,
            kind,
            freq: self.freq.ok_or(Reason::MissingParameter("frequency"))?,
            gain_db,
            q,
        };
        if eqapo::is_in_range(&filter) {
            Ok(Some(filter))
        } else {
            Err(Reason::OutOfRange)
        }
    }
}

fn kind_by_name(name: &str) -> Option<FilterKind> {
    Some(match normalized(name).as_str() {
        "pk" | "peq" | "peak" | "peaking" | "peakingeq" | "bell" => FilterKind::Peaking,
        "ls" | "lsc" | "lsq" | "lowshelf" | "loshelf" => FilterKind::LowShelf,
        "hs" | "hsc" | "hsq" | "highshelf" | "hishelf" => FilterKind::HighShelf,
        "lp" | "lpq" | "lowpass" | "lopass" => FilterKind::LowPass,
        "hp" | "hpq" | "highpass" | "hipass" => FilterKind::HighPass,
        "bp" | "bandpass" => FilterKind::BandPass,
        "no" | "notch" => FilterKind::Notch,
        _ => return None,
    })
}

fn normalized(name: &str) -> String {
    let letters = name.chars().filter(|c| c.is_alphanumeric());
    letters.flat_map(char::to_lowercase).collect()
}

/// Puts the result together from `(line, filter)` pairs.
fn import(
    preamp: Result<Option<f64>, usize>,
    filters: impl Iterator<Item = (usize, Raw)>,
) -> Result<Import, ParseError> {
    let mut result = Import {
        preset: Preset {
            preamp_db: 0.0,
            filters: Vec::new(),
            effects: Effects::default(),
        },
        warnings: Vec::new(),
    };
    let mut warn = |line, reason| result.warnings.push(Warning { line, reason });
    let mut has_preamp = false;
    match preamp {
        Ok(Some(db)) if db.abs() <= 100.0 => {
            result.preset.preamp_db = db;
            has_preamp = true;
        }
        Ok(None) => {}
        Ok(Some(_)) => warn(1, Reason::InvalidPreamp),
        Err(line) => warn(line, Reason::InvalidPreamp),
    }
    for (line, raw) in filters {
        match raw.into_filter() {
            Ok(filter) => result.preset.filters.extend(filter),
            Err(reason) => warn(line, reason),
        }
    }
    if result.preset.filters.is_empty() && !has_preamp {
        return Err(ParseError::NothingFound);
    }
    Ok(result)
}

fn parse_json(text: &str) -> Result<Import, ParseError> {
    let value: Value =
        serde_json::from_str(text).map_err(|e| ParseError::Damaged(e.to_string()))?;
    let (filters, preamp) = find_filters(&value, None).ok_or(ParseError::NothingFound)?;
    let raw = filters.iter().map(|map| Raw {
        kind: field(map, KIND).map(|v| match v {
            Value::String(s) => s.clone(),
            // Numbers mean something else in every application.
            other => other.to_string(),
        }),
        freq: field(map, FREQ).and_then(number),
        gain: field(map, GAIN).and_then(number),
        q: field(map, Q).and_then(number),
        enabled: field(map, ON).and_then(truth).unwrap_or(true)
            && !field(map, OFF).and_then(truth).unwrap_or(false),
    });
    import(Ok(preamp), (1..).zip(raw))
}

type JsonObject = Map<String, Value>;

/// Finds the first list of filters and the preamp closest to it.
fn find_filters(value: &Value, preamp: Option<f64>) -> Option<(Vec<&JsonObject>, Option<f64>)> {
    let is_filter = |v: &&JsonObject| field(v, FREQ).is_some();
    match value {
        Value::Array(items) => {
            let objects: Vec<_> = items.iter().filter_map(Value::as_object).collect();
            if objects.iter().any(is_filter) {
                return Some((objects, preamp));
            }
            items.iter().find_map(|item| find_filters(item, preamp))
        }
        Value::Object(map) => {
            let preamp = field(map, PREAMP).and_then(number).or(preamp);
            let mut children: Vec<_> = map.iter().collect();
            // "band2" before "band10".
            children.sort_by_key(|(key, _)| (key.len(), *key));
            let objects = children.iter().filter_map(|(_, v)| v.as_object());
            let filters: Vec<_> = objects.filter(is_filter).collect();
            if !filters.is_empty() {
                return Some((filters, preamp));
            }
            // AutoEq calculates alternatives for fixed bands, which are less exact.
            children.sort_by_key(|(key, _)| !normalized(key).starts_with("parametric"));
            let mut children = children.into_iter();
            children.find_map(|(_, child)| find_filters(child, preamp))
        }
        _ => None,
    }
}

fn field<'a>(map: &'a JsonObject, names: &[&str]) -> Option<&'a Value> {
    names.iter().find_map(|name| {
        let mut fields = map.iter();
        fields.find_map(|(key, value)| (normalized(key) == *name).then_some(value))
    })
}

fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => cell_number(s),
        _ => None,
    }
}

fn truth(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_f64().map(|n| n != 0.0),
        Value::String(s) => word_truth(s),
        _ => None,
    }
}

fn word_truth(word: &str) -> Option<bool> {
    match normalized(word).as_str() {
        "on" | "true" | "yes" | "1" => Some(true),
        "off" | "false" | "no" | "0" => Some(false),
        _ => None,
    }
}

fn cell_number(text: &str) -> Option<f64> {
    take_number(text).and_then(|n| parse_decimal(&n))
}

/// Returns `None` if there is no header line, which means that this is not a CSV file.
fn parse_csv(text: &str) -> Option<Result<Import, ParseError>> {
    let lines: Vec<(usize, &str)> = (1..)
        .zip(text.trim_start_matches('\u{feff}').lines())
        .filter(|(_, line)| !line.trim().is_empty())
        .collect();
    let (header_index, separator, header) =
        lines.iter().enumerate().find_map(|(i, (_, line))| {
            [';', '\t', '|', ','].iter().find_map(|&separator| {
                let names: Vec<_> = cells(line, separator).map(normalized).collect();
                let has = |aliases: &[&str]| names.iter().any(|n| aliases.contains(&n.as_str()));
                let is_header = has(FREQ) && (has(GAIN) || has(RESPONSE));
                is_header.then_some((i, separator, names))
            })
        })?;
    let column = |aliases: &[&str]| {
        let mut aliases = aliases.iter();
        aliases.find_map(|alias| header.iter().position(|name| name == alias))
    };
    let (Some(gain), Some(q)) = (column(GAIN), column(Q)) else {
        return Some(Err(ParseError::FrequencyResponse));
    };

    let mut preamp = Ok(None);
    let mut filters = Vec::new();
    for (i, &(number, line)) in lines.iter().enumerate() {
        if i == header_index {
            continue;
        }
        let row: Vec<&str> = cells(line, separator).collect();
        let cell = |column: Option<usize>| row.get(column?).copied().filter(|c| !c.is_empty());
        if normalized(row[0]).starts_with("preamp") {
            // "Preamp,-6.2" as well as "Preamp: -6.2 dB"
            let value = line.trim_start_matches(|c: char| !c.is_ascii_digit() && c != '-');
            preamp = cell_number(value).map(Some).ok_or(number);
            continue;
        }
        if i < header_index || line.trim_start().starts_with('#') {
            continue;
        }
        if let Some(db) = cell(column(PREAMP)).and_then(cell_number)
            && preamp == Ok(None)
        {
            preamp = Ok(Some(db));
        }
        let raw = Raw {
            kind: cell(column(KIND)).map(str::to_owned),
            freq: cell(column(FREQ)).and_then(cell_number),
            gain: cell(Some(gain)).and_then(cell_number),
            q: cell(Some(q)).and_then(cell_number),
            enabled: cell(column(ON)).and_then(word_truth).unwrap_or(true)
                && !cell(column(OFF)).and_then(word_truth).unwrap_or(false),
        };
        filters.push((number, raw));
    }
    Some(import(preamp, filters.into_iter()))
}

fn cells(line: &str, separator: char) -> impl Iterator<Item = &str> {
    line.split(separator)
        .map(|c| c.trim().trim_matches('"').trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOW: Filter = Filter::new(FilterKind::LowShelf, 105.0, 5.5, 0.7);
    const MID: Filter = Filter::new(FilterKind::Peaking, 2310.5, -3.1, 1.82);
    const HIGH: Filter = Filter::new(FilterKind::HighShelf, 10_000.0, -2.0, 0.7);

    #[track_caller]
    fn check(text: &str) {
        let import = parse(text).unwrap();
        assert_eq!(import.warnings, []);
        assert_eq!(import.preset.preamp_db, -6.2);
        assert_eq!(import.preset.filters, [LOW, MID, HIGH]);
    }

    #[test]
    fn equalizer_apo_files_are_still_read() {
        check(
            "Preamp: -6.2 dB\n\
             Filter 1: ON LSC Fc 105 Hz Gain 5.5 dB Q 0.70\n\
             Filter 2: ON PK Fc 2310.5 Hz Gain -3.1 dB Q 1.82\n\
             Filter 3: ON HSC Fc 10000 Hz Gain -2.0 dB Q 0.70\n",
        );
    }

    #[test]
    fn json_with_the_names_autoeq_uses() {
        let filters = r#"[
            {"type": "LOW_SHELF", "fc": 105.0, "q": 0.7, "gain": 5.5},
            {"type": "PEAKING", "fc": 2310.5, "q": 1.82, "gain": -3.1},
            {"type": "HIGH_SHELF", "fc": 10000, "q": 0.7, "gain": -2}
        ]"#;
        check(&format!(
            "\u{feff}\n{{\"preamp\": -6.2, \"filters\": {filters}}}"
        ));
        // The fixed-band alternative comes first, but the parametric one is better.
        check(&format!(
            r#"{{"fixed_band_eq": {{"preamp": -1, "filters": [{{"fc": 31.25, "q": 1.41, "gain": 1}}]}},
                "parametric_eq": {{"preamp": -6.2, "filters": {filters}}}}}"#
        ));
        // Only the first of several presets counts.
        check(&format!(
            r#"[{{"name": "A", "preamp": -6.2, "bands": {filters}}},
                {{"name": "B", "preamp": -9, "bands": {filters}}}]"#
        ));
    }

    #[test]
    fn json_with_other_names_and_numbered_bands() {
        check(
            r#"{"output": {"equalizer#0": {"input-gain": -6.2, "num-bands": 3,
                "left": {
                    "band10": {"frequency": 10000.0, "gain": -2.0, "q": 0.7, "type": "Hi-shelf", "mute": false},
                    "band2": {"frequency": 2310.5, "gain": -3.1, "q": 1.82, "type": "Bell", "mute": false},
                    "band0": {"frequency": 105.0, "gain": 5.5, "q": 0.7, "type": "Lo-shelf", "mute": false}
                },
                "right": {"band0": {"frequency": 105.0, "gain": 5.5, "q": 0.7, "type": "Lo-shelf"}}
            }}}"#,
        );
    }

    #[test]
    fn csv_with_common_separators_and_names() {
        check(
            "Preamp,-6.2\n\
             Type,Frequency (Hz),Gain (dB),Q\n\
             Low shelf,105,5.5,0.7\n\
             Peaking,2310.5,-3.1,1.82\n\
             High shelf,10000,-2,0.7\n",
        );
        check(
            "\u{feff}Preamp: -6,2 dB\r\n\
             \r\n\
             \"#\";\"Fc\";\"Q\";\"Gain\";\"Type\"\r\n\
             1;105 Hz;0,7;5,5 dB;LSC\r\n\
             2;2310,5 Hz;1,82;-3,1 dB;PK\r\n\
             3;10000 Hz;0,7;-2 dB;HSC\r\n",
        );
        check(
            "filter\tfreq\tgain\tq\tpreamp\n\
             LS\t105\t5.5\t0.7\t-6.2\n\
             PK\t2310.5\t-3.1\t1.82\t\n\
             HS\t10000\t-2.0\t0.7\t\n",
        );
    }

    #[test]
    fn viper_ddc_files_become_an_effect() {
        let text = "SR_44100:1,0,0,0.5,0\r\nSR_48000:1,0,0,0.25,0,1\r\n";
        let Import { preset, warnings } = parse(text).unwrap();
        assert_eq!(warnings.len(), 1);
        assert!(preset.filters.is_empty() && preset.effects.ddc.enabled);
        assert_eq!(
            preset.effects.ddc.sections_48000,
            [[1.0, 0.0, 0.0, -0.25, 0.0]]
        );
        assert_eq!(parse("SR_44100:1,2"), Err(ParseError::NothingFound));
    }

    #[test]
    fn unused_and_disabled_filters() {
        let text = "type,fc,gain,q,enabled\nPK,100,3,1,off\nnone,0,0,0,on\nLP,90,,,on\n";
        let Import { preset, warnings } = parse(text).unwrap();
        assert_eq!(warnings, []);
        assert_eq!(preset.filters.len(), 2);
        assert!(!preset.filters[0].enabled);
        let pass = Filter::new(FilterKind::LowPass, 90.0, 0.0, BUTTERWORTH_Q);
        assert_eq!(preset.filters[1], pass);

        let text = r#"[{"freq": 100, "gain": 3, "q": 1, "mute": true}]"#;
        assert!(!parse(text).unwrap().preset.filters[0].enabled);
    }

    #[test]
    fn problems_are_reported_and_the_rest_is_kept() {
        let text = "type,fc,gain,q\nPK,100,3,1\nAP,200,3,1\nPK,300,,1\nPK,,3,1\nPK,400,3,0\n";
        let import = parse(text).unwrap();
        assert_eq!(import.preset.filters.len(), 1);
        let expected = [
            (3, Reason::UnsupportedFilterType("AP".into())),
            (4, Reason::MissingParameter("gain")),
            (5, Reason::MissingParameter("frequency")),
            (6, Reason::OutOfRange),
        ];
        let expected = expected.map(|(line, reason)| Warning { line, reason });
        assert_eq!(import.warnings, expected);

        let json = r#"[{"fc": 100, "gain": 3, "q": 1}, {"fc": 100, "gain": 3, "q": 1, "type": 3}]"#;
        let import = parse(json).unwrap();
        assert_eq!(import.preset.filters.len(), 1);
        let reason = Reason::UnsupportedFilterType("3".into());
        assert_eq!(import.warnings, [Warning { line: 2, reason }]);
    }

    #[test]
    fn frequency_responses_and_garbage_are_told_apart() {
        let response = "frequency,raw,smoothed,error,error_smoothed,equalization,parametric_eq\n\
                        20.00,7.15,7.15,-0.20,-0.21,0.21,0.36\n";
        assert_eq!(parse(response), Err(ParseError::FrequencyResponse));
        for text in [
            "frequency,gain\n20,1\n",
            "Frequency\tdB\tUnweighted\n20\t70\n",
        ] {
            assert_eq!(parse(text), Err(ParseError::FrequencyResponse));
        }
        assert!(matches!(parse("{\"fc\": "), Err(ParseError::Damaged(_))));
        for text in ["{}", "[1, 2]", "{\"fc\": []}", "fc,gain,q\n", "hello", ""] {
            assert_eq!(parse(text), Err(ParseError::NothingFound), "{text}");
        }
    }
}
