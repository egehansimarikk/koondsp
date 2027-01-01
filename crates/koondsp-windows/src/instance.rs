// SPDX-License-Identifier: GPL-3.0-or-later
//! Makes sure that there is only one interface per session.

use std::thread;

use windows::{
    Win32::{
        Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HANDLE, WAIT_OBJECT_0},
        System::Threading::{CreateEventW, CreateMutexW, INFINITE, SetEvent, WaitForSingleObject},
        UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow},
    },
    core::{HSTRING, Result},
};

/// Also known to the installer, which must not replace a running program.
pub const NAME: &str = "KoonDSP";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Instance {
    First,
    /// Another one is running and was asked to show its window.
    Second,
}

/// Registers this process until it ends, or wakes the one that is already there. `wake` runs on a
/// thread of its own whenever that happens, until it returns false.
///
/// # Errors
/// Fails if Windows runs out of resources.
pub fn claim(name: &str, mut wake: impl FnMut() -> bool + Send + 'static) -> Result<Instance> {
    // SAFETY: valid arguments. Both handles stay open until the process ends, so that the names
    // stay taken.
    let (event, is_first) = unsafe {
        // Before the other one, so that whoever finds that can rely on this.
        let event = CreateEventW(None, false, false, &HSTRING::from(format!("{name}.Show")))?;
        CreateMutexW(None, false, &HSTRING::from(name))?;
        (event, GetLastError() != ERROR_ALREADY_EXISTS)
    };
    if !is_first {
        // SAFETY: a valid handle.
        unsafe {
            // Only the program that the user has just started may pass on this right. Without it,
            // the window merely flashes in the taskbar.
            let _ = AllowSetForegroundWindow(ASFW_ANY);
            SetEvent(event)?;
        }
        return Ok(Instance::Second);
    }
    let event = event.0.expose_provenance();
    thread::spawn(move || {
        let event = HANDLE(std::ptr::with_exposed_provenance_mut(event));
        // SAFETY: never closed.
        while unsafe { WaitForSingleObject(event, INFINITE) } == WAIT_OBJECT_0 {
            if !wake() {
                return;
            }
        }
    });
    Ok(Instance::First)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, time::Duration};

    #[test]
    fn a_second_instance_wakes_the_first() {
        let name = format!("KoonDSP test {}", std::process::id());
        let (sender, woken) = mpsc::channel();
        let wake = move || sender.send(()).is_ok();
        assert_eq!(claim(&name, wake).unwrap(), Instance::First);
        assert!(woken.try_recv().is_err());
        for _ in 0..2 {
            assert_eq!(claim(&name, || false).unwrap(), Instance::Second);
            woken.recv_timeout(Duration::from_secs(5)).unwrap();
        }
    }
}
