// SPDX-License-Identifier: GPL-3.0-or-later
//! Runs this program once more as administrator, and other things outside this process.

use std::{env, ffi::OsStr};

use windows::{
    Win32::{
        Foundation::{CloseHandle, ERROR_CANCELLED},
        System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject},
        UI::{
            Shell::{
                SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
            },
            WindowsAndMessaging::{SW_HIDE, SW_SHOWNORMAL},
        },
    },
    core::{HSTRING, PCWSTR, Result, w},
};

/// Asks the user for permission, waits for the program to end and returns its exit code. `None`
/// if the user has declined. Blocks for as long as that takes.
///
/// # Errors
/// Fails if the program cannot be started.
pub fn run_elevated(arguments: &[&str]) -> Result<Option<u32>> {
    // None of ours needs to be quoted.
    debug_assert!(arguments.iter().all(|a| !a.contains([' ', '"'])));
    let program = HSTRING::from(env::current_exe()?.as_path());
    let arguments = HSTRING::from(arguments.join(" "));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(program.as_ptr()),
        lpParameters: PCWSTR(arguments.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    // SAFETY: the texts live until the end, and the process is closed once.
    unsafe {
        match ShellExecuteExW(&raw mut info) {
            Err(e) if e.code() == ERROR_CANCELLED.to_hresult() => return Ok(None),
            result => result?,
        }
        WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = 0;
        let result = GetExitCodeProcess(info.hProcess, &raw mut code);
        let _ = CloseHandle(info.hProcess);
        result.map(|()| Some(code))
    }
}

/// Opens a page or starts a program, as a double click would. Asks for permission if the program
/// needs an administrator.
///
/// # Errors
/// Fails if nothing can open it, or if the user has declined.
pub fn open(target: impl AsRef<OsStr>) -> Result<()> {
    let target = HSTRING::from(target.as_ref());
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC,
        lpVerb: w!("open"),
        lpFile: PCWSTR(target.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    // SAFETY: the text lives until the end.
    unsafe { ShellExecuteExW(&raw mut info) }
}
