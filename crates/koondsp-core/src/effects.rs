// SPDX-License-Identifier: GPL-3.0-or-later
//! Everything in a preset apart from the parametric equalizer. All of it is off by default.

use std::collections::BTreeMap;

use koondsp_liveprog::MAX_PARAMS;
use serde::{Deserialize, Serialize};

use crate::{bass, compressor, crossfeed, ddc, graphic::GraphicEq, reverb, stereo, studio, tube};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Effects {
    pub graphic: GraphicEq,
    pub ddc: ddc::Settings,
    pub bass: bass::Settings,
    pub tube: tube::Settings,
    pub convolver: Convolver,
    pub stereo: stereo::Settings,
    pub crossfeed: crossfeed::Settings,
    pub reverb: reverb::Settings,
    pub liveprog: Liveprog,
    pub compressor: compressor::Settings,
    pub studio: studio::Settings,
}

/// Settings of the convolver. See [`crate::convolver`] for the convolution itself.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Convolver {
    pub enabled: bool,
    /// Name of the impulse response in the daemon's collection.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub impulse: Option<String>,
    pub gain_db: f64,
}

/// Settings of the programmable effect. See [`koondsp_liveprog`] for the language.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Liveprog {
    pub enabled: bool,
    /// Name of the script in the daemon's collection, or the id of a built-in one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub script: Option<String>,
    /// Parameters that differ from their default, by name.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub values: BTreeMap<String, f64>,
}

impl Effects {
    /// True when every parameter is finite and inside its mathematical domain.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.graphic.is_valid()
            && self.ddc.is_valid()
            && self.bass.is_valid()
            && self.tube.is_valid()
            && self.convolver.gain_db.is_finite()
            && self.stereo.is_valid()
            && self.crossfeed.is_valid()
            && self.reverb.is_valid()
            && self.liveprog.values.len() <= MAX_PARAMS
            && self.liveprog.values.values().all(|v| v.is_finite())
            && self.compressor.is_valid()
            && self.studio.is_valid()
    }

    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}
