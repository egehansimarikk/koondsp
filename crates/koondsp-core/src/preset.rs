// SPDX-License-Identifier: GPL-3.0-or-later
//! A complete equalizer setting: preamp plus filters.

use serde::{Deserialize, Serialize};

use crate::{biquad::Filter, response};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Preset {
    /// Gain applied before the filters, in dB. Normally zero or negative.
    #[serde(default)]
    pub preamp_db: f64,
    #[serde(default)]
    pub filters: Vec<Filter>,
}

impl Preset {
    /// Builds a preset whose preamp exactly offsets the filters' highest boost.
    #[must_use]
    pub fn with_auto_preamp(filters: Vec<Filter>, sample_rate: f64) -> Self {
        Self {
            preamp_db: response::auto_preamp_db(&filters, sample_rate),
            filters,
        }
    }
}
