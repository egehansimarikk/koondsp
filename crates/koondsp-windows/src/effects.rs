// SPDX-License-Identifier: GPL-3.0-or-later
//! Which effects an audio device has, and where ours goes among them.
//!
//! A device has effects at three stages: for each stream, for each mode, and for everything that
//! it plays. Each stage has a value for a single effect and, on newer drivers, one for a list of
//! them (*composite*), which takes precedence.

use windows::core::Result;

use crate::registry::{Key, Value};

const MODE_EFFECT: &str = "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},6";
const ENDPOINT_EFFECT: &str = "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},7";
const COMPOSITE_STREAM_EFFECTS: &str = "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},13";
const COMPOSITE_MODE_EFFECTS: &str = "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},14";
const COMPOSITE_ENDPOINT_EFFECTS: &str = "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},15";
/// Modes in which the effect of the stage with the same number plays.
const MODE_EFFECT_MODES: &str = "{d3993a3f-99c2-4402-b5ec-a92a0367664b},6";
const ENDPOINT_EFFECT_MODES: &str = "{d3993a3f-99c2-4402-b5ec-a92a0367664b},7";
/// Whether the user has turned off all effects ("audio enhancements").
const ARE_DISABLED: &str = "{1da5d803-d492-4edd-8c23-e0c0ffee7f0e},5";

const DEFAULT_MODE: &str = "{C18E2F7E-933D-4965-B7D1-1EEF228D2AF3}";
const NO_EFFECT: &str = "{00000000-0000-0000-0000-000000000000}";

const COMPOSITES: [&str; 3] = [
    COMPOSITE_STREAM_EFFECTS,
    COMPOSITE_MODE_EFFECTS,
    COMPOSITE_ENDPOINT_EFFECTS,
];

#[derive(Debug, PartialEq, Eq)]
pub enum Plan {
    /// The values that have to be written.
    Write(Vec<(String, Value)>),
    /// Only possible in place of an effect of the manufacturer.
    Occupied,
}

fn effects(key: &Key, name: &str) -> Result<Vec<String>> {
    let mut effects = key.get(name)?.map(|v| v.strings()).unwrap_or_default();
    effects.retain(|effect| effect != NO_EFFECT);
    Ok(effects)
}

/// Whether this effect is among those of the device.
pub fn contains(key: &Key, effect: &str) -> Result<bool> {
    for name in COMPOSITES.iter().chain(&[MODE_EFFECT, ENDPOINT_EFFECT]) {
        let effects = effects(key, name)?;
        if effects.iter().any(|e| e.eq_ignore_ascii_case(effect)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether Windows leaves out all effects of the device, ours included.
pub fn are_disabled(key: &Key) -> Result<bool> {
    let value = key.get(ARE_DISABLED)?.and_then(|v| v.as_number());
    Ok(value.is_some_and(|number| number != 0))
}

/// Finds the place for an effect, after those that are there already.
///
/// `has_endpoint_effects` is false for devices whose last stage is not used for everything.
pub fn plan(
    key: &Key,
    effect: &str,
    has_endpoint_effects: bool,
    may_replace: bool,
) -> Result<Plan> {
    let mut values = Vec::new();
    if are_disabled(key)? {
        values.push((ARE_DISABLED.to_owned(), Value::number(0)));
    }
    if contains(key, effect)? {
        return Ok(Plan::Write(values));
    }

    let mut is_composite = false;
    for name in COMPOSITES {
        is_composite |= !effects(key, name)?.is_empty();
    }
    let single = effects(key, MODE_EFFECT)?;
    let modes = if is_composite {
        let mut all = effects(key, COMPOSITE_MODE_EFFECTS)?;
        if all.is_empty() {
            // The list takes precedence over it from now on.
            all = single;
        }
        all.push(effect.to_owned());
        values.push((COMPOSITE_MODE_EFFECTS.to_owned(), Value::list(&all)));
        MODE_EFFECT_MODES
    } else {
        let is_free = has_endpoint_effects && effects(key, ENDPOINT_EFFECT)?.is_empty();
        let (name, modes) = if !single.is_empty() && is_free {
            (ENDPOINT_EFFECT, ENDPOINT_EFFECT_MODES)
        } else if single.is_empty() || may_replace {
            (MODE_EFFECT, MODE_EFFECT_MODES)
        } else {
            return Ok(Plan::Occupied);
        };
        values.push((name.to_owned(), Value::text(effect)));
        modes
    };
    if key.get(modes)?.is_none_or(|v| v.strings().is_empty()) {
        values.push((modes.to_owned(), Value::list(&[DEFAULT_MODE])));
    }
    Ok(Plan::Write(values))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::tests::Temporary;

    const OWN: &str = "{899A9DF0-6804-4BBC-81F7-F66ABC9A670E}";

    /// What the values with these contents would become.
    fn planned(values: &[(&str, Value)], has_endpoint_effects: bool, may_replace: bool) -> Plan {
        let root = Temporary::new();
        for (name, value) in values {
            root.key.set(name, value).unwrap();
        }
        let plan = plan(&root.key, OWN, has_endpoint_effects, may_replace).unwrap();
        if let Plan::Write(values) = &plan {
            for (name, value) in values {
                root.key.set(name, value).unwrap();
            }
            assert!(contains(&root.key, &OWN.to_lowercase()).unwrap());
            // Once is enough.
            let again = super::plan(&root.key, OWN, has_endpoint_effects, may_replace).unwrap();
            assert_eq!(again, Plan::Write(Vec::new()));
        }
        plan
    }

    fn write(values: &[(&str, Value)]) -> Plan {
        let values = values.iter().map(|(n, v)| ((*n).to_owned(), v.clone()));
        Plan::Write(values.collect())
    }

    #[test]
    fn the_first_free_place_is_taken() {
        let modes = Value::list(&[DEFAULT_MODE]);
        let in_mode_stage = write(&[
            (MODE_EFFECT, Value::text(OWN)),
            (MODE_EFFECT_MODES, modes.clone()),
        ]);
        assert_eq!(planned(&[], true, false), in_mode_stage);
        let none = [(MODE_EFFECT, Value::text(NO_EFFECT))];
        assert_eq!(planned(&none, true, false), in_mode_stage);

        let vendor = (MODE_EFFECT, Value::text("{vendor}"));
        assert_eq!(
            planned(std::slice::from_ref(&vendor), true, false),
            write(&[
                (ENDPOINT_EFFECT, Value::text(OWN)),
                (ENDPOINT_EFFECT_MODES, modes),
            ])
        );
        // Nothing of the manufacturer is replaced without asking.
        let both = [vendor.clone(), (ENDPOINT_EFFECT, Value::text("{other}"))];
        assert_eq!(planned(&both, true, false), Plan::Occupied);
        assert_eq!(planned(&[vendor], false, false), Plan::Occupied);
        assert_eq!(planned(&both, true, true), in_mode_stage);
    }

    #[test]
    fn lists_keep_what_is_in_them() {
        let modes = (MODE_EFFECT_MODES, Value::list(&[DEFAULT_MODE]));
        let existing = [
            (COMPOSITE_MODE_EFFECTS, Value::list(&["{a}", "{b}"])),
            modes.clone(),
        ];
        assert_eq!(
            planned(&existing, true, false),
            write(&[(COMPOSITE_MODE_EFFECTS, Value::list(&["{a}", "{b}", OWN]))])
        );
        // The single effect would be ignored from now on.
        let existing = [
            (COMPOSITE_ENDPOINT_EFFECTS, Value::list(&["{a}"])),
            (MODE_EFFECT, Value::text("{b}")),
            modes,
        ];
        assert_eq!(
            planned(&existing, true, false),
            write(&[(COMPOSITE_MODE_EFFECTS, Value::list(&["{b}", OWN]))])
        );
    }

    #[test]
    fn effects_are_turned_on() {
        let Plan::Write(values) = planned(&[(ARE_DISABLED, Value::number(1))], true, false) else {
            panic!("occupied");
        };
        assert_eq!(values[0], (ARE_DISABLED.to_owned(), Value::number(0)));
    }

    #[test]
    fn effects_that_are_turned_off_later_are_noticed_and_turned_on_again() {
        let root = Temporary::new();
        let Plan::Write(values) = plan(&root.key, OWN, true, false).unwrap() else {
            panic!("occupied");
        };
        for (name, value) in &values {
            root.key.set(name, value).unwrap();
        }
        assert!(!are_disabled(&root.key).unwrap());
        root.key.set(ARE_DISABLED, &Value::number(1)).unwrap();
        assert!(contains(&root.key, OWN).unwrap() && are_disabled(&root.key).unwrap());
        // Nothing else has to change.
        assert_eq!(
            plan(&root.key, OWN, true, false).unwrap(),
            write(&[(ARE_DISABLED, Value::number(0))])
        );
    }
}
