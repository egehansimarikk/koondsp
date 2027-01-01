// SPDX-License-Identifier: GPL-3.0-or-later
//! Makes the audio service load the engine for a device, and undoes it.
//!
//! [`run`] needs an administrator. The application therefore starts itself again with the
//! arguments of a [`Task`] and learns the [`Outcome`] from the exit code.

use std::{
    env,
    ffi::OsString,
    path::Path,
    time::{Duration, SystemTime},
};

use koondsp_bridge::{CLSID, COPYRIGHT, NAME, loaded::Loaded};
use windows::{
    Win32::{
        Foundation::{E_INVALIDARG, ERROR_FILE_NOT_FOUND},
        System::{Registry::HKEY_LOCAL_MACHINE, SystemInformation::GetTickCount64},
    },
    core::{GUID, HRESULT, Result},
};

use crate::{
    backup::Backup,
    check, devices,
    effects::{self, Plan},
    registry::{Key, Value},
    service::Service,
};

/// First argument of the elevated program.
pub const ARGUMENT: &str = "--apo";
const LIBRARY: &str = "koondsp_apo.dll";

const BACKUP: &str = r"SOFTWARE\KoonDSP\Backup";
const DEVICES: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Render";
const AUDIO: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Audio";
const CLASSES: &str = r"SOFTWARE\Classes\CLSID";
const PROCESSING_OBJECTS: &str = r"SOFTWARE\Classes\AudioEngine\AudioProcessingObjects";
/// Name of the change in the backup, beside the GUIDs of the devices.
const PROTECTION: &str = "Protection";
const IS_UNPROTECTED: &str = "DisableProtectedAudioDG";

/// `IAudioProcessingObject`, the one interface that the registration has to name.
const INTERFACE: GUID = GUID::from_u128(0xfd7f2b29_24d0_4b5c_b177_592c39f9ca10);
/// `APO_FLAG_DEFAULT | APO_FLAG_INPLACE`: same format on both sides, one buffer for both.
const FLAGS: u32 = 0xf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Task {
    Attach {
        device: String,
        /// Whether the audio service may load libraries that Microsoft has not signed. Needs the
        /// consent of the user, as it holds for every program.
        allow_unsigned: bool,
        /// Whether an effect of the manufacturer may be replaced. Needs the consent of the user.
        replace: bool,
    },
    /// Undoes everything, for one device or for all.
    Restore { device: Option<String> },
    /// Makes the audio service load a new version of the engine. For the installer.
    Reload,
}

const ATTACH: &str = "attach";
const RESTORE: &str = "restore";
const RELOAD: &str = "reload";
const ALLOW_UNSIGNED: &str = "--allow-unsigned";
const REPLACE: &str = "--replace";

impl Task {
    /// Reads what follows [`ARGUMENT`].
    #[must_use]
    pub fn parse(arguments: impl IntoIterator<Item = OsString>) -> Option<Self> {
        let arguments = arguments.into_iter().map(|a| a.into_string().ok());
        let arguments = arguments.collect::<Option<Vec<_>>>()?;
        let (verb, options) = arguments.split_first()?;
        let (mut device, mut allow_unsigned, mut replace) = (None, false, false);
        for option in options {
            match option.as_str() {
                ALLOW_UNSIGNED => allow_unsigned = true,
                REPLACE => replace = true,
                id if device.is_none() && devices::is_id(id) => {
                    device = Some(id.to_ascii_lowercase());
                }
                _ => return None,
            }
        }
        match verb.as_str() {
            ATTACH => Some(Self::Attach {
                device: device?,
                allow_unsigned,
                replace,
            }),
            RESTORE if !allow_unsigned && !replace => Some(Self::Restore { device }),
            RELOAD if options.is_empty() => Some(Self::Reload),
            _ => None,
        }
    }

    /// The whole command line for [`Self::parse`].
    #[must_use]
    pub fn arguments(&self) -> Vec<&str> {
        let mut arguments = vec![ARGUMENT];
        match self {
            Self::Attach {
                device,
                allow_unsigned,
                replace,
            } => {
                arguments.extend([ATTACH, device]);
                arguments.extend(allow_unsigned.then_some(ALLOW_UNSIGNED));
                arguments.extend(replace.then_some(REPLACE));
            }
            Self::Restore { device } => {
                arguments.push(RESTORE);
                arguments.extend(device.as_deref());
            }
            Self::Reload => arguments.push(RELOAD),
        }
        arguments
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Attached and loaded, or restored.
    Done,
    /// Everything is registered, but the audio service has not loaded the engine. It may after a
    /// restart of Windows.
    NotLoaded,
    /// Only possible in place of an effect of the manufacturer. Nothing has changed.
    Occupied,
    /// The device did not play any more, so everything is as before.
    RolledBack,
    Failed(HRESULT),
}

impl Outcome {
    #[must_use]
    pub const fn code(self) -> i32 {
        match self {
            Self::Done => 0,
            Self::NotLoaded => 10,
            Self::Occupied => 11,
            Self::RolledBack => 12,
            Self::Failed(error) => error.0,
        }
    }

    #[must_use]
    pub const fn from_code(code: i32) -> Self {
        match code {
            0 => Self::Done,
            10 => Self::NotLoaded,
            11 => Self::Occupied,
            12 => Self::RolledBack,
            error => Self::Failed(HRESULT(error)),
        }
    }
}

/// What is known about a device without being an administrator.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Status {
    /// Whether the engine is among the effects of the device.
    pub is_attached: bool,
    /// Whether all effects of the device are turned off in Windows ("audio enhancements"). The
    /// user can do that, and so can other programs.
    pub is_disabled: bool,
    /// What the engine has last reported since Windows was started.
    pub loaded: Option<Loaded>,
}

impl Status {
    /// Whether what the device plays goes through the engine.
    #[must_use]
    pub const fn is_in_use(&self) -> bool {
        self.is_attached && !self.is_disabled
    }
}

#[must_use]
pub fn status(device: &str) -> Status {
    // SAFETY: has no requirements.
    let uptime = Duration::from_millis(unsafe { GetTickCount64() });
    let start = SystemTime::now().checked_sub(uptime);
    let loaded = Loaded::read(&koondsp_bridge::directory(), device);
    let effects = Key::open(HKEY_LOCAL_MACHINE, &effects_path(device));
    let effects = effects.ok().flatten();
    let effects = effects.as_ref();
    Status {
        is_attached: effects.is_some_and(|key| effects::contains(key, &clsid()).unwrap_or(false)),
        is_disabled: effects.is_some_and(|key| effects::are_disabled(key).unwrap_or(false)),
        loaded: loaded.filter(|loaded| start.is_none_or(|start| loaded.is_since(start))),
    }
}

/// Whether the audio service may load libraries that Microsoft has not signed.
#[must_use]
pub fn is_unprotected() -> bool {
    let key = Key::open(HKEY_LOCAL_MACHINE, AUDIO).ok().flatten();
    key.and_then(|key| key.get(IS_UNPROTECTED).ok().flatten())
        .and_then(|value| value.as_number())
        .is_some_and(|number| number != 0)
}

#[must_use]
pub fn run(task: &Task) -> Outcome {
    let result = match task {
        Task::Attach {
            device,
            allow_unsigned,
            replace,
        } => attach(device, *allow_unsigned, *replace),
        Task::Restore { device } => restore(device.as_deref()).map(|()| Outcome::Done),
        Task::Reload => reload().map(|()| Outcome::Done),
    };
    result.unwrap_or_else(|e| Outcome::Failed(e.code()))
}

fn reload() -> Result<()> {
    // The engines that have reported end now. Only what the applications show depends on it.
    for device in devices::outputs().unwrap_or_default() {
        let _ = Loaded::forget(&koondsp_bridge::directory(), &device.id);
    }
    Service::audio()?.restart()
}

fn text(guid: GUID) -> String {
    format!("{{{guid:?}}}")
}

fn clsid() -> String {
    text(GUID::from_u128(CLSID))
}

fn effects_path(device: &str) -> String {
    format!(r"{DEVICES}\{device}\FxProperties")
}

fn backup() -> Result<Backup> {
    Ok(Backup::new(Key::create(HKEY_LOCAL_MACHINE, BACKUP)?))
}

fn attach(device: &str, allow_unsigned: bool, replace: bool) -> Result<Outcome> {
    let Some(info) = devices::outputs()?.into_iter().find(|d| d.id == device) else {
        return Err(ERROR_FILE_NOT_FOUND.into());
    };
    let library = env::current_exe()?.with_file_name(LIBRARY);
    if !library.is_file() {
        return Err(ERROR_FILE_NOT_FOUND.into());
    }
    let key = Key::create(HKEY_LOCAL_MACHINE, &effects_path(device))?;
    let Plan::Write(values) = effects::plan(&key, &clsid(), !info.is_bluetooth, replace)? else {
        return Ok(Outcome::Occupied);
    };
    let service = Service::audio()?;
    let did_work = check::play_silence(device).is_ok();
    let start = SystemTime::now();

    let change = || {
        let backup = backup()?;
        register(&library)?;
        if allow_unsigned {
            let audio = Key::create(HKEY_LOCAL_MACHINE, AUDIO)?;
            let value = (IS_UNPROTECTED.to_owned(), Value::number(1));
            backup.apply(PROTECTION, &audio, &[value])?;
        }
        backup.apply(device, &key, &values)?;
        service.restart()
    };
    if let Err(e) = change() {
        // The first error is the one that matters.
        let _ = restore(Some(device));
        return Err(e);
    }

    let does_work = check::play_silence(device).is_ok();
    if did_work && !does_work {
        restore(Some(device))?;
        return Ok(Outcome::RolledBack);
    }
    let loaded = Loaded::read(&koondsp_bridge::directory(), device);
    Ok(if loaded.is_some_and(|l| l.is_since(start)) {
        Outcome::Done
    } else {
        Outcome::NotLoaded
    })
}

/// Undoes as much as possible, and then reports the first error.
fn restore(device: Option<&str>) -> Result<()> {
    let backup = backup()?;
    let mut result = Ok(());
    for change in backup.changes()? {
        let is_meant = device.is_none_or(|device| change.eq_ignore_ascii_case(device));
        if change != PROTECTION && is_meant {
            result = result.and(restore_device(&backup, &change));
        }
    }
    let is_used = backup.changes()?.iter().any(|change| change != PROTECTION);
    if !is_used {
        // Nothing of ours needs it any more.
        let undone = Key::create(HKEY_LOCAL_MACHINE, AUDIO)
            .and_then(|audio| backup.undo(PROTECTION, Some(&audio), &clsid()));
        result = result.and(undone);
    }
    // Also lets go of the library, so that it can be removed.
    result = result.and(Service::audio().and_then(|service| service.restart()));
    if !is_used {
        result = result.and(unregister());
    }
    result
}

fn restore_device(backup: &Backup, device: &str) -> Result<()> {
    let path = effects_path(device);
    // Not created again if the device has been removed since.
    let target = match Key::open(HKEY_LOCAL_MACHINE, &path)? {
        Some(_) => Some(Key::create(HKEY_LOCAL_MACHINE, &path)?),
        None => None,
    };
    backup.undo(device, target.as_ref(), &clsid())?;
    // What it has reported is no longer true. Nobody depends on that.
    let _ = Loaded::forget(&koondsp_bridge::directory(), device);
    Ok(())
}

fn register(library: &Path) -> Result<()> {
    let Some(library) = library.to_str() else {
        return Err(E_INVALIDARG.into());
    };
    let class = format!(r"{CLASSES}\{}", clsid());
    Key::create(HKEY_LOCAL_MACHINE, &class)?.set("", &Value::text(NAME))?;
    let server = Key::create(HKEY_LOCAL_MACHINE, &format!(r"{class}\InprocServer32"))?;
    server.set("", &Value::text(library))?;
    server.set("ThreadingModel", &Value::text("Both"))?;

    let path = format!(r"{PROCESSING_OBJECTS}\{}", clsid());
    let object = Key::create(HKEY_LOCAL_MACHINE, &path)?;
    object.set("FriendlyName", &Value::text(NAME))?;
    object.set("Copyright", &Value::text(COPYRIGHT))?;
    object.set("APOInterface0", &Value::text(&text(INTERFACE)))?;
    for (name, number) in [
        ("MajorVersion", 1),
        ("MinorVersion", 0),
        ("Flags", FLAGS),
        ("MinInputConnections", 1),
        ("MaxInputConnections", 1),
        ("MinOutputConnections", 1),
        ("MaxOutputConnections", 1),
        ("MaxInstances", u32::MAX),
        ("NumAPOInterfaces", 1),
    ] {
        object.set(name, &Value::number(number))?;
    }
    Ok(())
}

fn unregister() -> Result<()> {
    for parent in [CLASSES, PROCESSING_OBJECTS] {
        Key::create(HKEY_LOCAL_MACHINE, parent)?.remove_tree(&clsid())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEVICE: &str = "{7b9c1c72-29fe-4f96-a6b3-115ee29a9cc4}";

    #[test]
    fn tasks_survive_the_command_line() {
        let attach = |allow_unsigned, replace| Task::Attach {
            device: DEVICE.into(),
            allow_unsigned,
            replace,
        };
        for task in [
            attach(false, false),
            attach(true, false),
            attach(true, true),
            Task::Restore { device: None },
            Task::Restore {
                device: Some(DEVICE.into()),
            },
            Task::Reload,
        ] {
            let arguments = task.arguments();
            assert_eq!(arguments[0], ARGUMENT);
            let arguments = arguments[1..].iter().map(OsString::from);
            assert_eq!(Task::parse(arguments), Some(task.clone()));
        }
        for arguments in [
            vec![],
            vec!["attach"],
            vec!["attach", r"..\x"],
            vec!["restore", "--replace"],
            vec!["restore", DEVICE, DEVICE],
            vec!["reload", DEVICE],
            vec!["other"],
        ] {
            assert_eq!(Task::parse(arguments.iter().map(OsString::from)), None);
        }
    }

    #[test]
    fn outcomes_survive_as_exit_codes() {
        for outcome in [
            Outcome::Done,
            Outcome::NotLoaded,
            Outcome::Occupied,
            Outcome::RolledBack,
            Outcome::Failed(E_INVALIDARG),
        ] {
            assert_eq!(Outcome::from_code(outcome.code()), outcome);
        }
    }

    #[test]
    fn the_class_is_written_as_windows_writes_it() {
        assert_eq!(clsid(), "{899A9DF0-6804-4BBC-81F7-F66ABC9A670E}");
    }

    #[test]
    fn an_engine_is_not_in_use_while_effects_are_turned_off() {
        let status = |is_attached, is_disabled| Status {
            is_attached,
            is_disabled,
            loaded: None,
        };
        assert!(status(true, false).is_in_use());
        assert!(!status(true, true).is_in_use());
        assert!(!status(false, false).is_in_use());
    }

    #[test]
    fn unknown_devices_are_not_attached() {
        assert!(!status("{00000000-0000-0000-0000-000000000000}").is_attached);
    }
}
