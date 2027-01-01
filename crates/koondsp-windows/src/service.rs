// SPDX-License-Identifier: GPL-3.0-or-later
//! Restarts the audio service, which only reads the effects of a device when it starts.

use std::{
    thread,
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::{
            ERROR_MORE_DATA, ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_NOT_ACTIVE, ERROR_TIMEOUT,
        },
        System::Services::{
            CloseServiceHandle, ControlService, ENUM_SERVICE_STATUSW, EnumDependentServicesW,
            OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_HANDLE, SC_MANAGER_CONNECT,
            SERVICE_ACTIVE, SERVICE_CONTROL_STOP, SERVICE_ENUMERATE_DEPENDENTS,
            SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START, SERVICE_STATUS,
            SERVICE_STATUS_CURRENT_STATE, SERVICE_STOP, SERVICE_STOPPED, StartServiceW,
        },
    },
    core::{HSTRING, PCWSTR, Result},
};

const TIMEOUT: Duration = Duration::from_secs(30);

struct Handle(SC_HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: opened below, and closed only once.
        let _ = unsafe { CloseServiceHandle(self.0) };
    }
}

pub struct Service(Handle);

impl Service {
    pub fn audio() -> Result<Self> {
        Self::open(&"Audiosrv".into())
    }

    fn open(name: &HSTRING) -> Result<Self> {
        // SAFETY: valid arguments.
        unsafe {
            let manager = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT)?;
            let manager = Handle(manager);
            let access =
                SERVICE_QUERY_STATUS | SERVICE_START | SERVICE_STOP | SERVICE_ENUMERATE_DEPENDENTS;
            let service = OpenServiceW(manager.0, name, access)?;
            Ok(Self(Handle(service)))
        }
    }

    /// The running services that need this one, such as those of sound card manufacturers, in the
    /// order in which they have to be stopped.
    fn dependents(&self) -> Result<Vec<Self>> {
        let size = size_of::<ENUM_SERVICE_STATUSW>();
        let mut entries: Vec<ENUM_SERVICE_STATUSW> = Vec::new();
        loop {
            let (mut needed, mut count) = (0, 0);
            // SAFETY: the buffer is as large as stated. The names point into it.
            let result = unsafe {
                EnumDependentServicesW(
                    self.0.0,
                    SERVICE_ACTIVE,
                    Some(entries.as_mut_ptr()),
                    (entries.len() * size) as u32,
                    &raw mut needed,
                    &raw mut count,
                )
            };
            match result {
                Err(e) if e.code() == ERROR_MORE_DATA.to_hresult() => {
                    let len = (needed as usize).div_ceil(size).max(entries.len() + 1);
                    entries.resize(len, ENUM_SERVICE_STATUSW::default());
                }
                Err(e) => return Err(e),
                Ok(()) => {
                    let names = entries[..count as usize].iter().map(|entry| {
                        // SAFETY: filled in above, and `entries` is still there.
                        HSTRING::from_wide(unsafe { entry.lpServiceName.as_wide() })
                    });
                    return names.map(|name| Self::open(&name)).collect();
                }
            }
        }
    }

    /// Afterwards, no library of an effect is in use.
    fn stop(&self) -> Result<()> {
        let mut status = SERVICE_STATUS::default();
        // SAFETY: valid arguments.
        match unsafe { ControlService(self.0.0, SERVICE_CONTROL_STOP, &raw mut status) } {
            Err(e) if e.code() != ERROR_SERVICE_NOT_ACTIVE.to_hresult() => Err(e),
            _ => self.wait(SERVICE_STOPPED),
        }
    }

    fn start(&self) -> Result<()> {
        // SAFETY: a valid handle.
        match unsafe { StartServiceW(self.0.0, None) } {
            Err(e) if e.code() != ERROR_SERVICE_ALREADY_RUNNING.to_hresult() => Err(e),
            _ => self.wait(SERVICE_RUNNING),
        }
    }

    /// Also restarts the services that need it, as Windows does not stop it before them.
    pub fn restart(&self) -> Result<()> {
        let dependents = self.dependents()?;
        let stopped = dependents
            .iter()
            .try_for_each(Self::stop)
            .and_then(|()| self.stop());
        // Under no circumstances should any of them stay off.
        self.start()?;
        let started = dependents.iter().rev().map(Self::start);
        started.fold(stopped, Result::and)
    }

    fn wait(&self, state: SERVICE_STATUS_CURRENT_STATE) -> Result<()> {
        let start = Instant::now();
        loop {
            let mut status = SERVICE_STATUS::default();
            // SAFETY: valid arguments.
            unsafe { QueryServiceStatus(self.0.0, &raw mut status) }?;
            if status.dwCurrentState == state {
                return Ok(());
            }
            if start.elapsed() > TIMEOUT {
                return Err(ERROR_TIMEOUT.into());
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::ERROR_ACCESS_DENIED;

    #[test]
    fn restarting_the_audio_service_needs_an_administrator_or_finds_its_dependents() {
        match Service::audio() {
            Ok(service) => assert!(service.dependents().is_ok()),
            // Computers without sound have no such service.
            Err(e) => assert!(
                e.code() == ERROR_ACCESS_DENIED.to_hresult() || e.code().0 as u32 == 0x8007_0424
            ),
        }
    }
}
