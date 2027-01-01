// SPDX-License-Identifier: GPL-3.0-or-later
//! Starts a program when the user logs in.

use windows::{Win32::System::Registry::HKEY_CURRENT_USER, core::Result};

use crate::registry::{Key, Value};

const ROOT: &str = r"Software\Microsoft\Windows\CurrentVersion";
const NAME: &str = "KoonDSP";

/// The entry of this application for the current user.
#[derive(Debug)]
pub struct Startup {
    root: String,
}

impl Default for Startup {
    fn default() -> Self {
        Self { root: ROOT.into() }
    }
}

impl Startup {
    fn commands(&self) -> String {
        format!(r"{}\Run", self.root)
    }

    /// Where the Task Manager and the settings of Windows note which entries are switched off.
    fn approvals(&self) -> String {
        format!(r"{}\Explorer\StartupApproved\Run", self.root)
    }

    fn read(path: &str) -> Result<Option<Value>> {
        match Key::open(HKEY_CURRENT_USER, path)? {
            Some(key) => key.get(NAME),
            None => Ok(None),
        }
    }

    /// What is started, even if that is switched off.
    #[must_use]
    pub fn command(&self) -> Option<String> {
        let value = Self::read(&self.commands()).ok().flatten()?;
        value.strings().into_iter().next()
    }

    /// Whether the user has switched the entry off with the means of Windows.
    #[must_use]
    pub fn is_blocked(&self) -> bool {
        let approval = Self::read(&self.approvals()).ok().flatten();
        // The lowest bit says so. A time follows.
        self.command().is_some()
            && approval.is_some_and(|value| value.data.first().is_some_and(|flags| flags & 1 != 0))
    }

    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.command().is_some() && !self.is_blocked()
    }

    /// Starts this command line from now on, or nothing any more.
    ///
    /// # Errors
    /// Fails if the registry cannot be changed.
    pub fn set(&self, command: Option<&str>) -> Result<()> {
        let commands = Key::create(HKEY_CURRENT_USER, &self.commands())?;
        match command {
            Some(command) => commands.set(NAME, &Value::text(command))?,
            None => commands.remove(NAME)?,
        }
        if let Some(approvals) = Key::open(HKEY_CURRENT_USER, &self.approvals())?
            && approvals.get(NAME)?.is_some()
        {
            Key::create(HKEY_CURRENT_USER, &self.approvals())?.remove(NAME)?;
        }
        Ok(())
    }

    /// Replaces the command of an entry, and leaves everything else as it is.
    ///
    /// # Errors
    /// Fails if the registry cannot be changed.
    pub fn correct(&self, command: &str) -> Result<()> {
        if self.command().is_some_and(|old| old != command) {
            Key::create(HKEY_CURRENT_USER, &self.commands())?.set(NAME, &Value::text(command))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::tests::Temporary;
    use windows::Win32::System::Registry::REG_BINARY;

    #[test]
    fn the_entry_is_written_removed_and_can_be_switched_off_in_windows() {
        let root = Temporary::new();
        let startup = Startup { root: root.path() };
        assert!(!startup.is_enabled() && !startup.is_blocked());
        startup.set(None).unwrap();
        startup.correct("new").unwrap();
        assert_eq!(startup.command(), None);

        startup.set(Some("old")).unwrap();
        startup.correct("new").unwrap();
        assert!(startup.is_enabled());
        assert_eq!(startup.command().as_deref(), Some("new"));

        let approvals = Key::create(HKEY_CURRENT_USER, &startup.approvals()).unwrap();
        for (flags, is_blocked) in [(2, false), (3, true)] {
            let value = Value {
                kind: REG_BINARY,
                data: vec![flags, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            };
            approvals.set(NAME, &value).unwrap();
            assert_eq!(startup.is_blocked(), is_blocked);
            assert_eq!(startup.is_enabled(), !is_blocked);
        }
        // Following a program that has moved does not switch it on again.
        startup.correct("newer").unwrap();
        assert!(startup.is_blocked());
        startup.set(Some("newer")).unwrap();
        assert!(startup.is_enabled());
        startup.set(None).unwrap();
        assert!(!startup.is_enabled());
    }
}
