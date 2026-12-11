// SPDX-License-Identifier: GPL-3.0-or-later
//! Target curves shipped with the application. See `targets/README.md` for their origin.

use crate::curve::Curve;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Target {
    HarmanIe2019,
    HarmanOe2018,
    IefNeutral2023,
    DiffuseField,
}

impl Target {
    pub const ALL: [Self; 4] = [
        Self::HarmanIe2019,
        Self::HarmanOe2018,
        Self::IefNeutral2023,
        Self::DiffuseField,
    ];

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::HarmanIe2019 => "Harman IE 2019",
            Self::HarmanOe2018 => "Harman OE 2018",
            Self::IefNeutral2023 => "IEF Neutral 2023",
            Self::DiffuseField => "Diffuse Field (ISO 11904-1)",
        }
    }

    /// # Panics
    /// Never in practice: the bundled data is fixed at compile time and covered by tests.
    #[must_use]
    pub fn curve(self) -> Curve {
        let text = match self {
            Self::HarmanIe2019 => include_str!("../targets/harman-ie-2019.csv"),
            Self::HarmanOe2018 => include_str!("../targets/harman-oe-2018.csv"),
            Self::IefNeutral2023 => include_str!("../targets/ief-neutral-2023.txt"),
            Self::DiffuseField => include_str!("../targets/diffuse-field-iso-11904-1.csv"),
        };
        Curve::parse(text).expect("bundled target curves are valid")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_targets_have_the_expected_shape() {
        for target in Target::ALL {
            let c = target.curve();
            let rel = |f: f64| c.at(f) - c.at(1000.0);
            assert!(c.points().len() > 400, "{target:?}");
            assert!((7.0..13.0).contains(&rel(3000.0)), "{target:?}: ear gain");
            assert!(rel(15_000.0) < 0.0, "{target:?}: treble roll-off");
        }
        let bass = |t: Target| t.curve().at(40.0) - t.curve().at(1000.0);
        assert!(bass(Target::HarmanIe2019) > bass(Target::HarmanOe2018));
        assert!(bass(Target::HarmanOe2018) > bass(Target::IefNeutral2023));
        assert!(bass(Target::DiffuseField) < 0.0);
    }
}
