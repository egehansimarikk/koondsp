// SPDX-License-Identifier: GPL-3.0-or-later
//! Changes to the registry that can be undone, even by a later version and after a crash.
//!
//! What was there before is written down before anything is changed. Each change has its own key
//! with two others below: `Original` and `Written`. A value that is only in `Written` did not
//! exist before. Undoing leaves alone what somebody else has changed since.

use windows::core::Result;

use crate::registry::{Key, Value};

#[derive(Debug)]
pub struct Backup {
    key: Key,
}

const ORIGINAL: &str = "Original";
const WRITTEN: &str = "Written";

impl Backup {
    pub const fn new(key: Key) -> Self {
        Self { key }
    }

    /// Names of the changes that have not been undone.
    pub fn changes(&self) -> Result<Vec<String>> {
        self.key.keys()
    }

    /// Writes values into `target` as part of a change.
    pub fn apply(&self, change: &str, target: &Key, values: &[(String, Value)]) -> Result<()> {
        let original = Key::create(self.key.raw(), &format!(r"{change}\{ORIGINAL}"))?;
        let written = Key::create(self.key.raw(), &format!(r"{change}\{WRITTEN}"))?;
        for (name, value) in values {
            let current = target.get(name)?;
            if current.as_ref() == Some(value) {
                // Either ours from before, whose original is known, or the same by coincidence.
                continue;
            }
            // If this was ours, the original is still what was there before it.
            if current.is_none() || current != written.get(name)? {
                match &current {
                    Some(current) => original.set(name, current)?,
                    None => original.remove(name)?,
                }
            }
            written.set(name, value)?;
            target.set(name, value)?;
        }
        Ok(())
    }

    /// Undoes a change. `own` is taken out of lists that others have changed as well. Without a
    /// target, there is nothing left that could be undone.
    pub fn undo(&self, change: &str, target: Option<&Key>, own: &str) -> Result<()> {
        let open = |name| Key::open(self.key.raw(), &format!(r"{change}\{name}"));
        if let (Some(target), Some(written)) = (target, open(WRITTEN)?) {
            let original = open(ORIGINAL)?;
            for name in written.names()? {
                let Some(current) = target.get(&name)? else {
                    continue;
                };
                let before = if Some(&current) == written.get(&name)?.as_ref() {
                    match &original {
                        Some(original) => original.get(&name)?,
                        None => None,
                    }
                } else {
                    let mut items = current.strings();
                    let count = items.len();
                    items.retain(|item| !item.eq_ignore_ascii_case(own));
                    if items.len() == count {
                        continue;
                    }
                    (!items.is_empty()).then(|| Value::list(&items))
                };
                match before {
                    Some(value) => target.set(&name, &value)?,
                    None => target.remove(&name)?,
                }
            }
        }
        self.key.remove_tree(change)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::tests::Temporary;

    const OWN: &str = "{own}";

    fn prepared() -> (Temporary, Key, Backup) {
        let root = Temporary::new();
        let target = Key::create(root.key.raw(), "target").unwrap();
        let backup = Backup::new(Key::create(root.key.raw(), "backup").unwrap());
        (root, target, backup)
    }

    fn named(name: &str, value: Value) -> (String, Value) {
        (name.into(), value)
    }

    #[test]
    fn everything_is_as_before_afterwards() {
        let (_root, target, backup) = prepared();
        target.set("number", &Value::number(1)).unwrap();
        let values = [
            named("number", Value::number(2)),
            named("new", Value::text(OWN)),
        ];
        backup.apply("x", &target, &values).unwrap();
        // Twice, as after an update
        backup.apply("x", &target, &values).unwrap();
        let values = [named("number", Value::number(3))];
        backup.apply("x", &target, &values).unwrap();
        assert_eq!(target.get("number").unwrap(), Some(Value::number(3)));
        assert_eq!(backup.changes().unwrap(), ["x"]);

        backup.undo("x", Some(&target), OWN).unwrap();
        assert_eq!(target.get("number").unwrap(), Some(Value::number(1)));
        assert_eq!(target.names().unwrap(), ["number"]);
        assert!(backup.changes().unwrap().is_empty());
        backup.undo("x", Some(&target), OWN).unwrap();
    }

    #[test]
    fn changes_of_others_stay() {
        let (_root, target, backup) = prepared();
        target.set("list", &Value::list(&["{a}"])).unwrap();
        let values = [
            named("list", Value::list(&["{a}", OWN])),
            named("number", Value::number(1)),
            named("gone", Value::number(1)),
        ];
        backup.apply("x", &target, &values).unwrap();
        let list = Value::list(&["{b}", "{OWN}", "{c}"]);
        target.set("list", &list).unwrap();
        target.set("number", &Value::number(5)).unwrap();
        target.remove("gone").unwrap();
        backup.undo("x", Some(&target), OWN).unwrap();
        let list = target.get("list").unwrap().unwrap();
        assert_eq!(list.strings(), ["{b}", "{c}"]);
        assert_eq!(target.get("number").unwrap(), Some(Value::number(5)));
        assert_eq!(target.get("gone").unwrap(), None);
    }

    #[test]
    fn what_a_driver_update_has_written_becomes_the_original() {
        let (_root, target, backup) = prepared();
        target.set("effect", &Value::text("{old}")).unwrap();
        let values = [named("effect", Value::text(OWN))];
        backup.apply("x", &target, &values).unwrap();
        target.set("effect", &Value::text("{new}")).unwrap();
        backup.apply("x", &target, &values).unwrap();
        backup.undo("x", Some(&target), OWN).unwrap();
        assert_eq!(target.get("effect").unwrap(), Some(Value::text("{new}")));
    }

    #[test]
    fn a_device_that_is_gone_can_be_forgotten() {
        let (_root, target, backup) = prepared();
        let values = [named("effect", Value::text(OWN))];
        backup.apply("x", &target, &values).unwrap();
        backup.undo("x", None, OWN).unwrap();
        assert!(backup.changes().unwrap().is_empty());
    }
}
