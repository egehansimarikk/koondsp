// SPDX-License-Identifier: GPL-3.0-or-later
//! Kōon DSP as an audio processing object (APO), which the audio service of Windows loads into
//! `audiodg.exe`. The application and this library meet in the directory of [`koondsp_bridge`].

#![cfg(windows)]
#![allow(unsafe_code)]
// The linker would like the exports to be private, which only matters for import libraries.
#![allow(linker_messages)]

mod dsp;
mod format;
mod object;

use std::{ffi::c_void, path::PathBuf};

use windows::{
    Win32::{
        Foundation::{CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_POINTER, S_FALSE},
        System::Com::{IClassFactory, IClassFactory_Impl},
    },
    core::{BOOL, GUID, HRESULT, IUnknown, Interface, Ref, Result, implement},
};

/// Identifies the object in the registry.
pub const CLSID: GUID = GUID::from_u128(koondsp_bridge::CLSID);

#[implement(IClassFactory)]
struct Factory {
    dir: PathBuf,
}

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(
        &self,
        outer: Ref<'_, IUnknown>,
        id: *const GUID,
        interface: *mut *mut c_void,
    ) -> Result<()> {
        if id.is_null() || interface.is_null() {
            return Err(E_POINTER.into());
        }
        let outer = outer
            .as_ref()
            .map_or(std::ptr::null_mut(), Interface::as_raw);
        // SAFETY: neither is null, and the caller promises the rest.
        unsafe {
            *interface = std::ptr::null_mut();
            // Any other interface would count for the wrong object.
            if !outer.is_null() && *id != IUnknown::IID {
                return Err(CLASS_E_NOAGGREGATION.into());
            }
            object::Object::create(self.dir.clone(), outer, &*id, interface).ok()
        }
    }

    fn LockServer(&self, _lock: BOOL) -> Result<()> {
        Ok(())
    }
}

/// # Safety
/// Called by COM, with valid pointers.
#[unsafe(no_mangle)]
unsafe extern "system" fn DllGetClassObject(
    class: *const GUID,
    id: *const GUID,
    interface: *mut *mut c_void,
) -> HRESULT {
    if class.is_null() || id.is_null() || interface.is_null() {
        return E_POINTER;
    }
    // SAFETY: none is null, and COM promises that they are valid.
    unsafe {
        *interface = std::ptr::null_mut();
        if *class != CLSID {
            return CLASS_E_CLASSNOTAVAILABLE;
        }
        let factory: IClassFactory = Factory {
            dir: koondsp_bridge::directory(),
        }
        .into();
        factory.query(id, interface)
    }
}

/// The library stays until the process ends. Nobody would notice the gain of anything else, but
/// everybody a thread whose code is gone.
#[unsafe(no_mangle)]
const extern "system" fn DllCanUnloadNow() -> HRESULT {
    S_FALSE
}

#[cfg(test)]
mod tests;
