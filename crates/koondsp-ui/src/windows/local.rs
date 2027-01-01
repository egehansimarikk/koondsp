// SPDX-License-Identifier: GPL-3.0-or-later
//! Stands in for the daemon, which Windows does not need: the audio service runs the engine, and
//! only somebody who decides about the sound is missing. That happens here, in this process.

use std::{
    io,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError},
    time::{Duration, Instant},
};

use koondsp_bridge::publisher::Publisher;
use koondsp_daemon::{
    session::{Output, Session},
    store::Store,
};
use koondsp_ipc::{AudioStatus, OutputKind, Request, Response};
use koondsp_windows::{
    devices::{self, Device},
    setup,
};

use crate::daemon::{Connect, Connection};

/// How often the outputs are looked at. Another one plays with the old sound for that long.
const LOOK_INTERVAL: Duration = Duration::from_secs(1);
/// Dragging a slider changes the settings many times per second; the disk need not see that.
const SAVE_INTERVAL: Duration = Duration::from_millis(500);

/// The session, once its files have been read.
#[derive(Debug, Clone, Default)]
pub struct Shared(Arc<OnceLock<Mutex<Session>>>);

impl Shared {
    /// For [`Link::start`](crate::daemon::Link::start).
    pub fn connect(&self) -> Connect {
        let shared = self.clone();
        Box::new(move || {
            if shared.0.get().is_none() {
                let config = koondsp_ipc::config_home().ok_or(io::ErrorKind::NotFound)?;
                let opened = Store::open(config.join("koondsp"));
                let (store, persistent) = opened.map_err(|e| {
                    eprintln!("koondsp-ui: cannot read settings: {e}");
                    io::Error::other(e)
                })?;
                // Nobody else has opened it, as there is only one thread that connects.
                let _ = shared.0.set(Mutex::new(Session::new(store, persistent)));
            }
            Ok(Box::new(Local {
                shared: shared.clone(),
                bridge: koondsp_bridge::directory(),
                is_publishing: false,
                looked: None,
                saved: Instant::now(),
            }))
        })
    }

    /// Its data stays valid even if another thread panicked while holding it.
    fn lock(&self) -> Option<MutexGuard<'_, Session>> {
        let session = self.0.get()?;
        Some(session.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Writes what has changed. Necessary at the end.
    pub fn save(&self) {
        if let Some(mut session) = self.lock()
            && let Err(e) = session.save()
        {
            eprintln!("koondsp-ui: cannot save settings: {e}");
        }
    }
}

struct Local {
    shared: Shared,
    bridge: PathBuf,
    is_publishing: bool,
    /// When the outputs were last looked at.
    looked: Option<Instant>,
    saved: Instant,
}

impl Connection for Local {
    fn request(&mut self, request: &Request) -> io::Result<Response> {
        // Comes many times per second.
        if *request == Request::Poll {
            if self.looked.is_none_or(|at| at.elapsed() >= LOOK_INTERVAL) {
                self.look();
                self.looked = Some(Instant::now());
            }
            if self.saved.elapsed() >= SAVE_INTERVAL {
                self.shared.save();
                self.saved = Instant::now();
            }
        }
        let mut session = self.shared.lock().ok_or(io::ErrorKind::NotConnected)?;
        Ok(session.answer(request.clone()))
    }
}

impl Local {
    /// Follows the outputs of Windows.
    fn look(&mut self) {
        // The audio service does not answer while it is restarted.
        let Ok(devices) = devices::outputs() else {
            return;
        };
        let active = devices.iter().find(|d| d.is_default).map(|d| d.id.clone());
        let is_attached = active
            .as_deref()
            .is_some_and(|id| setup::status(id).is_attached);
        let Some(mut session) = self.shared.lock() else {
            return;
        };
        session.set_outputs(devices.iter().map(output).collect(), active);
        if !self.is_publishing {
            // Not before the outputs are known, or the wrong sound would play for a moment.
            match Publisher::open(&self.bridge) {
                Ok(publisher) => {
                    session.publish_to(publisher);
                    self.is_publishing = true;
                }
                Err(e) => eprintln!("koondsp-ui: cannot reach the engine: {e}"),
            }
        }
        session.set_audio_status(if is_attached && self.is_publishing {
            AudioStatus::Running
        } else {
            AudioStatus::Unavailable
        });
    }
}

fn output(device: &Device) -> Output {
    Output {
        id: device.id.clone(),
        label: device.name.clone(),
        kind: if device.is_headphone {
            OutputKind::Headphone
        } else {
            OutputKind::Speaker
        },
        has_calibration: false,
        is_calibrated: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use koondsp_bridge::sound::Snapshot;
    use koondsp_core::Preset;

    #[test]
    fn sounds_are_published_and_saved_without_a_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let bridge = dir.path().join("bridge");
        std::fs::create_dir(&bridge).unwrap();
        let config = dir.path().join("config");
        let (store, persistent) = Store::open(config.clone()).unwrap();
        let shared = Shared::default();
        let _ = shared.0.set(Mutex::new(Session::new(store, persistent)));
        let session = || shared.lock().unwrap();
        session().publish_to(Publisher::open(&bridge).unwrap());
        let mut local = Local {
            shared: shared.clone(),
            bridge: bridge.clone(),
            is_publishing: true,
            looked: Some(Instant::now()),
            saved: Instant::now(),
        };
        let preset = Preset {
            preamp_db: -7.0,
            ..Preset::default()
        };
        let set = Request::SetPreset { preset };
        assert!(matches!(local.request(&set), Ok(Response::State { .. })));
        let published = Snapshot::read(&bridge).unwrap();
        assert_eq!(published.sound().preset.preamp_db, -7.0);

        local.saved = Instant::now().checked_sub(SAVE_INTERVAL).unwrap();
        local.request(&Request::Poll).unwrap();
        let (_, persistent) = Store::open(config).unwrap();
        assert_eq!(persistent.general.preset.preamp_db, -7.0);
    }
}
