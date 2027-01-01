// SPDX-License-Identifier: GPL-3.0-or-later
//! Starts the interface in the tray on login. The sound is processed either way, but only the
//! interface notices that another output is used. Offers the same as the version for Linux.

use std::{env, error::Error};

use koondsp_windows::startup::Startup;

use super::BACKGROUND;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Debug, Default)]
pub struct Autostart(Startup);

/// There is none on Windows.
pub const fn is_flatpak() -> bool {
    false
}

impl Autostart {
    /// What is to be started, or why that is impossible.
    fn command() -> Result<String> {
        let program = env::current_exe()?;
        let program = program.to_str().ok_or("the path is not valid text")?;
        Ok(format!("\"{program}\" {BACKGROUND}"))
    }

    #[allow(clippy::unused_self)]
    pub const fn uses_portal(&self) -> bool {
        false
    }

    /// Brings Windows in line with the preferences when the interface starts. `configured` is
    /// [`Settings::autostart_configured`](crate::settings::Settings::autostart_configured).
    ///
    /// On a fresh installation, the start on login is switched on, unless the user has already
    /// switched it off in Windows. Later, the entry only follows a program that has moved.
    ///
    /// Returns whether the interface now starts on login, if that has to be remembered.
    ///
    /// # Errors
    /// Fails if the registry cannot be changed.
    pub fn set_up(&self, configured: Option<bool>) -> Result<Option<bool>> {
        match configured {
            Some(false) if self.0.is_blocked() => Ok(Some(false)),
            Some(false) => self.set(true, false).map(Some),
            None => Ok(Some(self.0.is_enabled())),
            Some(true) => {
                self.0.correct(&Self::command()?)?;
                Ok(None)
            }
        }
    }

    #[allow(clippy::unnecessary_wraps)]
    pub fn is_enabled(&self) -> Option<bool> {
        Some(self.0.is_enabled())
    }

    /// Changes the setting and returns what it is now.
    ///
    /// # Errors
    /// Fails if the registry cannot be changed.
    pub fn set(&self, enabled: bool, _start_now: bool) -> Result<bool> {
        let command = enabled.then(Self::command).transpose()?;
        self.0.set(command.as_deref())?;
        Ok(self.0.is_enabled())
    }
}
