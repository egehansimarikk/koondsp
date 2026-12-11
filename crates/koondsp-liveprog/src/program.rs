// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::BTreeMap;

use crate::{
    compiler::{self, Code},
    error::{Error, ErrorKind},
    header::{self, Metadata},
    parser::{self, Expr},
};

/// Highest number of parameters of a script.
pub const MAX_PARAMS: usize = 64;

/// Values of all parameters in their order. Copying it does not allocate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Values([f64; MAX_PARAMS]);

impl Values {
    pub(crate) fn iter(&self) -> impl Iterator<Item = f64> + '_ {
        self.0.iter().copied()
    }
}

/// A compiled script.
#[derive(Debug, Clone, PartialEq)]
pub struct Program {
    metadata: Metadata,
    pub(crate) code: Code,
}

impl Program {
    /// Compiles the text of a script.
    ///
    /// # Errors
    /// Fails if the script is wrong or uses something that is not supported.
    pub fn compile(source: &str) -> Result<Self, Error> {
        let (mut metadata, sections) = header::read(source)?;
        if metadata.params.len() > MAX_PARAMS {
            return Err(Error::general(ErrorKind::TooLarge));
        }
        let mut functions = Vec::new();
        let mut parse = |section: Option<header::Section<'_>>| {
            section.map(|s| parser::parse(s.code, s.first_line, &mut functions))
        };
        let mut init = parse(sections.init).transpose()?.unwrap_or_default();
        let slider = parse(sections.slider).transpose()?;
        let sample = parse(sections.sample).transpose()?;
        let sample = sample.ok_or(Error::general(ErrorKind::NoSample))?;

        // Scripts for JamesDSP repeat the default values at the start, where the application
        // replaces them with the chosen ones.
        init.retain(|node| {
            let Expr::Assign(None, target, value) = &node.expr else {
                return true;
            };
            let (Expr::Variable(name), Some(value)) = (&target.expr, value.number()) else {
                return true;
            };
            let mut params = metadata.params.iter_mut();
            let Some(param) = params.find(|p| p.name.eq_ignore_ascii_case(name)) else {
                return true;
            };
            if param.default.is_nan() {
                param.default = param.limit(value);
            }
            false
        });
        for param in &mut metadata.params {
            if param.default.is_nan() {
                param.default = param.min;
            }
        }

        let params: Vec<String> = metadata
            .params
            .iter()
            .map(|p| p.name.to_ascii_lowercase())
            .collect();
        let code = compiler::compile(&functions, &params, &init, slider.as_deref(), &sample)?;
        Ok(Self { metadata, code })
    }

    #[must_use]
    pub fn metadata(&self) -> &Metadata {
        &self.metadata
    }

    /// Values by the name of the parameter. Missing ones get their default, others are limited to
    /// what is permitted.
    #[must_use]
    pub fn values(&self, chosen: &BTreeMap<String, f64>) -> Values {
        let mut values = [0.0; MAX_PARAMS];
        for (value, param) in values.iter_mut().zip(&self.metadata.params) {
            *value = chosen
                .get(&param.name)
                .map_or(param.default, |v| param.limit(*v));
        }
        Values(values)
    }

    #[must_use]
    pub fn defaults(&self) -> Values {
        self.values(&BTreeMap::new())
    }

    /// Whether a running machine can take over new values. Otherwise the script has to start over.
    #[must_use]
    pub const fn has_slider_section(&self) -> bool {
        self.code.slider.is_some()
    }
}
