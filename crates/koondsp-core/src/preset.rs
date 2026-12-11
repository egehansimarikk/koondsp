// SPDX-License-Identifier: GPL-3.0-or-later
//! A complete sound setting: preamp, filters and effects.

use serde::{Deserialize, Serialize};

use crate::{
    biquad::{Coefficients, Filter},
    effects::Effects,
    response,
};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Preset {
    /// Gain applied before the filters, in dB. Normally zero or negative.
    #[serde(default)]
    pub preamp_db: f64,
    #[serde(default)]
    pub filters: Vec<Filter>,
    #[serde(default, skip_serializing_if = "Effects::is_default")]
    pub effects: Effects,
}

impl Preset {
    /// Builds a preset whose preamp exactly offsets the filters' highest boost.
    #[must_use]
    pub fn with_auto_preamp(filters: Vec<Filter>, sample_rate: f64) -> Self {
        Self {
            preamp_db: response::auto_preamp_db(&filters, sample_rate),
            filters,
            effects: Effects::default(),
        }
    }

    /// Filters of the parametric equalizer and, if it is on, of the graphic one.
    #[must_use]
    pub fn equalizer_filters(&self) -> Vec<Filter> {
        let graphic = Some(&self.effects.graphic).filter(|g| g.enabled);
        let graphic = graphic.into_iter().flat_map(|g| g.filters());
        self.filters.iter().copied().chain(graphic).collect()
    }

    /// Everything that corrects the frequency response: both equalizers and the DDC filters, as
    /// far as they are on.
    #[must_use]
    pub fn correction(&self, sample_rate: f64) -> Vec<Coefficients> {
        let mut sections = response::coefficients(&self.equalizer_filters(), sample_rate);
        if self.effects.ddc.enabled {
            sections.extend(self.effects.ddc.coefficients(sample_rate));
        }
        sections
    }

    /// Preamp that offsets the highest boost of [`Self::correction`] exactly.
    #[must_use]
    pub fn auto_preamp_db(&self, sample_rate: f64) -> f64 {
        if self.effects.ddc.enabled {
            let sections = self.correction(sample_rate);
            0.0 - response::sections_peak_gain_db(&sections, sample_rate).max(0.0)
        } else {
            response::auto_preamp_db(&self.equalizer_filters(), sample_rate)
        }
    }

    /// True when every parameter is finite and inside its mathematical domain.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.preamp_db.is_finite()
            && self.filters.iter().all(Filter::is_valid)
            && self.effects.is_valid()
    }
}
