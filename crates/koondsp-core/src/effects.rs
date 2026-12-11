// SPDX-License-Identifier: GPL-3.0-or-later
//! Everything in a preset apart from the parametric equalizer. All of it is off by default.

use serde::{Deserialize, Serialize};

use crate::{bass, crossfeed, graphic::GraphicEq, stereo};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Effects {
    pub graphic: GraphicEq,
    pub bass: bass::Settings,
    pub convolver: Convolver,
    pub stereo: stereo::Settings,
    pub crossfeed: crossfeed::Settings,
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

impl Effects {
    /// True when every parameter is finite and inside its mathematical domain.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.graphic.is_valid()
            && self.bass.is_valid()
            && self.convolver.gain_db.is_finite()
            && self.stereo.is_valid()
            && self.crossfeed.is_valid()
    }

    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}
