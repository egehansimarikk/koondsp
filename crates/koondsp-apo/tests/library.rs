// SPDX-License-Identifier: GPL-3.0-or-later
//! Loads the finished library, as `audiodg.exe` does.

#![cfg(windows)]
#![allow(unsafe_code)]

use std::{env, ffi::c_void, mem::transmute, path::PathBuf, ptr::null_mut};

use windows::{
    Win32::{
        Foundation::{S_FALSE, S_OK},
        Media::Audio::Apo::{
            IAudioProcessingObject, IAudioProcessingObjectConfiguration, IAudioProcessingObjectRT,
        },
        System::{
            Com::IClassFactory,
            LibraryLoader::{GetProcAddress, LoadLibraryW},
        },
    },
    core::{GUID, HRESULT, HSTRING, Interface, s},
};

type GetClassObject =
    unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> HRESULT;
type CanUnloadNow = unsafe extern "system" fn() -> HRESULT;

/// The library that Cargo has built together with this test. Older versions put both into the same
/// directory, newer ones into `<hash>/out` next to each other.
fn library() -> PathBuf {
    let program = env::current_exe().unwrap();
    let own = program.parent().unwrap().to_owned();
    let others = own.ancestors().nth(2).unwrap().read_dir().unwrap();
    others
        .filter_map(|entry| Some(entry.ok()?.path().join("out")))
        .chain([own.clone()])
        .map(|dir| dir.join("koondsp_apo.dll"))
        .filter(|path| path.is_file())
        .max_by_key(|path| path.metadata().and_then(|m| m.modified()).ok())
        .expect("the library has not been built")
}

#[test]
fn the_library_offers_the_object() {
    let path = library();
    let clsid = koondsp_apo::CLSID;
    // SAFETY: our own library, whose functions have these types.
    unsafe {
        let library = LoadLibraryW(&HSTRING::from(path.as_path())).unwrap();
        let get = GetProcAddress(library, s!("DllGetClassObject")).unwrap();
        let get = transmute::<unsafe extern "system" fn() -> isize, GetClassObject>(get);
        let mut factory = null_mut();
        let result = get(&raw const clsid, &IClassFactory::IID, &raw mut factory);
        assert_eq!(result, S_OK);
        let factory = IClassFactory::from_raw(factory);
        let object: IAudioProcessingObject = factory.CreateInstance(None).unwrap();
        object.cast::<IAudioProcessingObjectRT>().unwrap();
        object
            .cast::<IAudioProcessingObjectConfiguration>()
            .unwrap();
        assert!(object.GetLatency().unwrap() > 0);

        let can_unload = GetProcAddress(library, s!("DllCanUnloadNow")).unwrap();
        let can_unload =
            transmute::<unsafe extern "system" fn() -> isize, CanUnloadNow>(can_unload);
        assert_eq!(can_unload(), S_FALSE);
    }
}
