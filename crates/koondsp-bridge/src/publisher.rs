// SPDX-License-Identifier: GPL-3.0-or-later
//! The application's side: passes the sound on and reads how the engine is doing.

use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use koondsp_core::player::{Library, Sound};
use koondsp_liveprog::ErrorKind;

use crate::{
    failure,
    live::Live,
    sound::{Snapshot, store_impulse},
};

/// Something that the preset refers to by name. Kept, because reading it takes time.
#[derive(Debug)]
struct Kept {
    name: String,
    /// `None` if it cannot be used.
    content: Option<String>,
}

/// There must only be one at a time.
#[derive(Debug)]
pub struct Publisher {
    dir: PathBuf,
    live: Arc<Live>,
    /// The content is the name of the file.
    impulse: Option<Kept>,
    script: Option<Kept>,
    /// Rises whenever a script has to start over.
    script_number: u32,
    last: Option<Snapshot>,
}

impl Publisher {
    /// # Errors
    /// Fails if the directory does not exist or cannot be written to.
    pub fn open(dir: &Path) -> io::Result<Self> {
        Ok(Self {
            dir: dir.to_owned(),
            live: Arc::new(Live::open(dir)?),
            impulse: None,
            script: None,
            script_number: 0,
            last: None,
        })
    }

    #[must_use]
    pub fn directory(&self) -> &Path {
        &self.dir
    }

    /// Numbers that the engine shares with the application.
    #[must_use]
    pub const fn live(&self) -> &Arc<Live> {
        &self.live
    }

    /// Makes all engines play this sound, now and after a restart of the computer.
    ///
    /// # Errors
    /// Fails if it cannot be written. The engines go on with what they have.
    pub fn publish(&mut self, sound: &Sound<'_>, library: &impl Library) -> io::Result<()> {
        let effects = &sound.preset.effects;
        keep(
            &mut self.impulse,
            effects.convolver.impulse.as_deref(),
            |name| {
                let impulse = library.impulse(name);
                impulse.map(|i| store_impulse(&self.dir, &i)).transpose()
            },
        )?;
        keep(
            &mut self.script,
            effects.liveprog.script.as_deref(),
            |name| Ok(library.script(name)),
        )?;
        let impulse = self.impulse.as_ref().and_then(|i| i.content.as_deref());
        let script = self.script.as_ref().and_then(|s| s.content.as_deref());
        let mut snapshot = Snapshot::new(
            self.last.as_ref().map_or(0, |last| last.revision),
            sound,
            impulse,
            script.map(|source| (self.script_number, source)),
        );
        if self.last.as_ref() == Some(&snapshot) {
            return Ok(());
        }
        snapshot.revision = self.live.revision().wrapping_add(1);
        snapshot.write(&self.dir)?;
        self.live.announce();
        snapshot.clean_up(&self.dir);
        self.last = Some(snapshot);
        Ok(())
    }

    /// Makes the next call of [`Self::publish`] read this impulse response again.
    pub fn forget_impulse(&mut self, name: &str) {
        self.impulse.take_if(|kept| kept.name == name);
    }

    /// Makes the next call of [`Self::publish`] read this script again and start it over.
    pub fn forget_script(&mut self, name: &str) {
        if self.script.take_if(|kept| kept.name == name).is_some() {
            self.script_number = self.script_number.wrapping_add(1);
        }
    }

    /// Why the engine does not play the script that was published last.
    #[must_use]
    pub fn script_failure(&self) -> Option<ErrorKind> {
        let revision = self.last.as_ref()?.revision;
        failure::from_number(self.live.script_failure(revision))
    }
}

/// Makes sure that `kept` is what has this name.
fn keep(
    kept: &mut Option<Kept>,
    name: Option<&str>,
    read: impl FnOnce(&str) -> io::Result<Option<String>>,
) -> io::Result<()> {
    let Some(name) = name else {
        *kept = None;
        return Ok(());
    };
    if kept.as_ref().is_none_or(|kept| kept.name != name) {
        *kept = Some(Kept {
            name: name.to_owned(),
            content: read(name)?,
        });
    }
    Ok(())
}
