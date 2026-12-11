// SPDX-License-Identifier: GPL-3.0-or-later
//! What a script says about itself, and the division into sections.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::{Error, ErrorKind};

/// Description of a script and its parameters.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Metadata {
    pub description: Text,
    pub author: String,
    pub params: Vec<Param>,
}

/// A value that the user can change.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Param {
    /// Name of the variable, as it is written in the script.
    pub name: String,
    pub label: Text,
    /// Not a number until the code has been looked at, if it is missing in the description.
    pub default: f64,
    pub min: f64,
    pub max: f64,
    pub step: f64,
    /// Names of the values from `min` on, if there is only a choice between these.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
}

/// A text that may have translations. Scripts give them in lines such as
/// `//@tr width Genişlik (%)`, or `//@tr desc …` for the description.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Text {
    original: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    translations: BTreeMap<String, String>,
}

impl Text {
    /// The text in a language given by its two-letter code, or else the original.
    #[must_use]
    pub fn get(&self, language: &str) -> &str {
        self.translations.get(language).unwrap_or(&self.original)
    }
}

impl From<&str> for Text {
    fn from(text: &str) -> Self {
        Self {
            original: text.trim().to_owned(),
            translations: BTreeMap::new(),
        }
    }
}

impl Param {
    /// The closest permitted value.
    #[must_use]
    pub fn limit(&self, value: f64) -> f64 {
        if value.is_nan() {
            self.default
        } else {
            value.clamp(self.min, self.max)
        }
    }
}

/// Code of one section and the line it starts at.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Section<'a> {
    pub first_line: u32,
    pub code: &'a str,
}

#[derive(Debug, Default, PartialEq)]
pub struct Sections<'a> {
    pub init: Option<Section<'a>>,
    pub slider: Option<Section<'a>>,
    pub sample: Option<Section<'a>>,
}

/// Takes a script apart.
pub fn read(source: &str) -> Result<(Metadata, Sections<'_>), Error> {
    let mut metadata = Metadata::default();
    let mut translations = Vec::new();
    let mut sections = Sections::default();
    // Name of the section, line and byte at which it starts.
    let mut open: Option<(String, u32, usize)> = None;
    let mut position = 0;
    for (number, line) in (1..).zip(source.split_inclusive('\n')) {
        let start = position;
        position += line.len();
        let text = line.trim_start_matches('\u{feff}').trim();
        let parameter = parameter_text(text);
        if open.is_none() && parameter.is_some() || !text.starts_with('@') {
            if open.is_none() {
                read_header_line(parameter.unwrap_or(text), &mut metadata, &mut translations);
            }
            continue;
        }
        if let Some(open) = open.take() {
            close(&mut sections, source, open, start)?;
        }
        let name = text[1..].split(|c: char| !c.is_ascii_alphanumeric()).next();
        let name = name.unwrap_or_default().to_ascii_lowercase();
        match name.as_str() {
            "init" | "slider" | "sample" | "gfx" | "serialize" => {}
            "block" => return Err(Error::at(number, ErrorKind::Unsupported, "@block")),
            _ => return Err(Error::at(number, ErrorKind::Syntax, text)),
        }
        open = Some((name, number + 1, position));
    }
    if let Some(open) = open {
        close(&mut sections, source, open, source.len())?;
    }
    for (language, key, text) in translations {
        let target = if key.eq_ignore_ascii_case("desc") {
            Some(&mut metadata.description)
        } else {
            let mut params = metadata.params.iter_mut();
            let param = params.find(|p| p.name.eq_ignore_ascii_case(key));
            param.map(|p| &mut p.label)
        };
        if let Some(target) = target {
            target.translations.insert(language.into(), text.into());
        }
    }
    Ok((metadata, sections))
}

fn close<'a>(
    sections: &mut Sections<'a>,
    source: &'a str,
    (name, first_line, start): (String, u32, usize),
    end: usize,
) -> Result<(), Error> {
    let slot = match name.as_str() {
        "init" => &mut sections.init,
        "slider" => &mut sections.slider,
        "sample" => &mut sections.sample,
        // Nothing that concerns the sound.
        _ => return Ok(()),
    };
    let code = &source[start..end];
    if slot.replace(Section { first_line, code }).is_some() {
        return Err(Error::at(
            first_line - 1,
            ErrorKind::Syntax,
            format!("@{name}"),
        ));
    }
    Ok(())
}

/// The part after `@param`, which may be in a comment.
fn parameter_text(line: &str) -> Option<&str> {
    let line = line.trim_start_matches('/').trim_start();
    let rest = line.strip_prefix("@param")?;
    rest.starts_with(char::is_whitespace).then(|| rest.trim())
}

fn read_header_line<'a>(
    line: &'a str,
    metadata: &mut Metadata,
    translations: &mut Vec<(&'a str, &'a str, &'a str)>,
) {
    // JamesDSP also reads parameters from comments.
    let content = line.trim_start_matches('/').trim_start();
    if let Some(rest) = content.strip_prefix('@') {
        let mut words = rest.splitn(3, char::is_whitespace);
        if let (Some(language), Some(key), Some(text)) = (words.next(), words.next(), words.next())
            && language.len() == 2
        {
            translations.push((language, key, text.trim()));
        }
    } else if let Some(text) = content.strip_prefix("desc:") {
        metadata.description = text.into();
    } else if let Some(text) = content.strip_prefix("author:") {
        text.trim().clone_into(&mut metadata.author);
    } else if let Some(param) = read_param(content)
        && metadata.params.iter().all(|p| p.name != param.name)
    {
        metadata.params.push(param);
    }
}

/// Reads `name:default<min,max,step{option,option}>label`. Colon and default are optional.
fn read_param(line: &str) -> Option<Param> {
    let (head, rest) = line.split_once('<')?;
    let (range, label) = rest.split_once('>')?;
    let is_name_end = |c: char| !c.is_ascii_alphanumeric() && c != '_';
    let mut name = head;
    let mut default = "";
    if let Some(end) = head.find(is_name_end) {
        (name, default) = head.split_at(end);
        default = default.trim_start_matches([':', '=', ' ', '\t']).trim();
        // "slider1:freq=80" gives the variable another name.
        if let Some((variable, value)) = default.split_once('=') {
            (name, default) = (variable.trim(), value.trim());
        }
    }
    if name.contains(is_name_end)
        || !name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
    {
        return None;
    }

    let (range, options) = match range.split_once('{') {
        Some((range, options)) => (range, options.trim_end().strip_suffix('}')?),
        None => (range, ""),
    };
    let options = options.split(',').map(str::trim).filter(|o| !o.is_empty());
    let mut numbers = range.split(',').map(number);
    let (min, max) = (numbers.next()??, numbers.next()??);
    let step = numbers.next().flatten().filter(|s| *s > 0.0);
    if min >= max {
        return None;
    }
    let default = match default {
        "" => None,
        text => Some(number(text)?),
    };
    Some(Param {
        name: name.to_owned(),
        label: label.into(),
        default: default.unwrap_or(f64::NAN).clamp(min, max),
        min,
        max,
        step: step.unwrap_or_else(|| usual_step(max - min)),
        options: options.map(str::to_owned).collect(),
    })
}

fn number(text: &str) -> Option<f64> {
    text.trim().parse().ok().filter(|n: &f64| n.is_finite())
}

/// A power of ten that divides the range into a thousand parts or more, but at most 1.
fn usual_step(range: f64) -> f64 {
    10f64.powf((range / 1000.0).log10().floor().min(0.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(header: &str) -> Vec<Param> {
        read(header).unwrap().0.params
    }

    #[test]
    fn parameters_in_all_notations() {
        let expected = Param {
            name: "freq".into(),
            label: "Cutoff (Hz)".into(),
            default: 80.0,
            min: 10.0,
            max: 20_000.0,
            step: 0.5,
            options: Vec::new(),
        };
        for line in [
            "freq:80<10,20000,0.5>Cutoff (Hz)",
            "//freq:80<10,20000,0.5>Cutoff (Hz)",
            "slider3:freq=80<10,20000,.5> Cutoff (Hz)",
            "@param freq 80 <10, 20000, 0.5> Cutoff (Hz)",
            "// @param freq = 80 <10, 20000, 0.5> Cutoff (Hz)\r",
            "\u{feff}//@param freq: 80<10,20000,0.5>Cutoff (Hz)",
        ] {
            assert_eq!(params(line), std::slice::from_ref(&expected), "{line}");
        }
    }

    #[test]
    fn defaults_steps_and_options() {
        let text = "mode:1<0,3,1{Normal, Left, Right, Both}>Mode\n\
                    a:<-1,1>A\nb:99<0,1>B\nc:-5<-10,24000>C\n";
        let params = params(text);
        assert_eq!(params[0].options, ["Normal", "Left", "Right", "Both"]);
        assert!(params[1].default.is_nan());
        assert!((params[1].step - 0.001).abs() < 1e-12);
        assert_eq!(params[2].default, 1.0, "limited to the range");
        assert_eq!(params[3].step, 1.0);
        assert_eq!(params[3].limit(f64::NAN), -5.0);
        assert_eq!(params[3].limit(1e9), 24_000.0);
    }

    #[test]
    fn other_lines_are_no_parameters() {
        for line in [
            "fftsize:{64,128}FFT Size",
            "a:1<2>x",
            "a:1<3,2>x",
            "a:x<1,2>x",
            "// if a < b, then c > d",
            "é:1<0,1>x",
            "tags: filter",
            "a:1<0,1,1{x>y",
        ] {
            assert_eq!(params(line), [], "{line}");
        }
        // Only the first one of a name counts.
        assert_eq!(params("a:1<0,1>x\na:0<0,1>y").len(), 1);
    }

    #[test]
    fn texts_are_translated() {
        let text = "desc: Widener\nauthor: Somebody\nwidth:1<0,2>Width\n\
                    //@tr desc Genişletici\n//@tr width Genişlik (%)\n//@tr gone x\n";
        let (metadata, sections) = read(text).unwrap();
        assert_eq!(metadata.author, "Somebody");
        assert_eq!(metadata.description.get("en"), "Widener");
        assert_eq!(metadata.description.get("tr"), "Genişletici");
        assert_eq!(metadata.params[0].label.get("tr"), "Genişlik (%)");
        assert_eq!(metadata.params[0].label.get("de"), "Width");
        assert_eq!(sections, Sections::default());
    }

    #[test]
    fn sections_know_their_lines() {
        let text = "desc:x\n\n@init\na=1;\n@gfx 100 200\n!!!\n@sample // now\nspl0=a;";
        let (_, sections) = read(text).unwrap();
        let section = |first_line, code| Some(Section { first_line, code });
        assert_eq!(sections.init, section(4, "a=1;\n"));
        assert_eq!(sections.sample, section(8, "spl0=a;"));
        assert_eq!(sections.slider, None);

        for (text, line, kind) in [
            ("@init\n@block\n", 2, ErrorKind::Unsupported),
            ("\n@foo", 2, ErrorKind::Syntax),
            ("@init\n@init\n", 2, ErrorKind::Syntax),
        ] {
            let error = read(text).unwrap_err();
            assert_eq!((error.line, error.kind), (Some(line), kind), "{text}");
        }
    }
}
