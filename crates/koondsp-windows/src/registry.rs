// SPDX-License-Identifier: GPL-3.0-or-later
//! The registry, as far as it is needed here. Values are kept as they are, so that putting one
//! back never changes its type or content.

use std::sync::Once;

use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA,
            ERROR_NO_MORE_ITEMS, HANDLE, WIN32_ERROR,
        },
        Security::{
            AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_BACKUP_NAME,
            SE_PRIVILEGE_ENABLED, SE_RESTORE_NAME, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES,
        },
        System::{
            Registry::{
                HKEY, KEY_READ, KEY_WRITE, REG_DWORD, REG_MULTI_SZ, REG_OPTION_BACKUP_RESTORE,
                REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW,
                RegDeleteTreeW, RegDeleteValueW, RegEnumKeyExW, RegEnumValueW, RegOpenKeyExW,
                RegQueryValueExW, RegSetValueExW,
            },
            Threading::{GetCurrentProcess, OpenProcessToken},
        },
    },
    core::{HSTRING, PCWSTR, PWSTR, Result},
};

/// Names of keys and values are never longer.
const MAX_NAME: usize = 16_384;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Value {
    pub kind: REG_VALUE_TYPE,
    pub data: Vec<u8>,
}

fn units(text: &str) -> impl Iterator<Item = u8> {
    text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes)
}

impl Value {
    pub fn text(text: &str) -> Self {
        Self {
            kind: REG_SZ,
            data: units(text).collect(),
        }
    }

    pub fn list<S: AsRef<str>>(items: &[S]) -> Self {
        Self {
            kind: REG_MULTI_SZ,
            data: items
                .iter()
                .flat_map(|item| units(item.as_ref()))
                .chain([0, 0])
                .collect(),
        }
    }

    pub fn number(number: u32) -> Self {
        Self {
            kind: REG_DWORD,
            data: number.to_le_bytes().into(),
        }
    }

    /// All strings of a list, or the only one of a text.
    pub fn strings(&self) -> Vec<String> {
        if self.kind != REG_SZ && self.kind != REG_MULTI_SZ {
            return Vec::new();
        }
        let (pairs, _) = self.data.as_chunks::<2>();
        let units: Vec<u16> = pairs.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
        units
            .split(|unit| *unit == 0)
            .filter(|text| !text.is_empty())
            .map(String::from_utf16_lossy)
            .collect()
    }

    pub fn as_number(&self) -> Option<u32> {
        let data = self.data.as_slice().try_into().ok()?;
        (self.kind == REG_DWORD).then(|| u32::from_le_bytes(data))
    }
}

#[derive(Debug)]
pub struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: opened by this type, and closed only once.
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

fn found(result: WIN32_ERROR) -> Result<bool> {
    if result == ERROR_FILE_NOT_FOUND {
        return Ok(false);
    }
    result.ok().map(|()| true)
}

impl Key {
    /// Opens a key for reading. `None` if there is none.
    pub fn open(root: HKEY, path: &str) -> Result<Option<Self>> {
        let mut key = HKEY::default();
        // SAFETY: the pointers are valid during the call.
        let result =
            unsafe { RegOpenKeyExW(root, &HSTRING::from(path), None, KEY_READ, &raw mut key) };
        Ok(found(result)?.then(|| Self(key)))
    }

    /// Opens a key for changes and creates it if there is none.
    ///
    /// Not even administrators may change the settings of audio devices. Programs that restore
    /// backups may, and every administrator may run such a program.
    pub fn create(root: HKEY, path: &str) -> Result<Self> {
        let create = |options| {
            let mut key = HKEY::default();
            // SAFETY: the pointers are valid during the call.
            let result = unsafe {
                RegCreateKeyExW(
                    root,
                    &HSTRING::from(path),
                    None,
                    PCWSTR::null(),
                    options,
                    KEY_READ | KEY_WRITE,
                    None,
                    &raw mut key,
                    None,
                )
            };
            (result, key)
        };
        let (mut result, mut key) = create(REG_OPTION_NON_VOLATILE);
        if result == ERROR_ACCESS_DENIED {
            static ONCE: Once = Once::new();
            // Without them, the second attempt fails like the first one.
            ONCE.call_once(|| drop(enable_privileges()));
            (result, key) = create(REG_OPTION_BACKUP_RESTORE);
        }
        result.ok()?;
        Ok(Self(key))
    }

    pub fn get(&self, name: &str) -> Result<Option<Value>> {
        let name = HSTRING::from(name);
        let mut data = vec![0; 1024];
        loop {
            let mut kind = REG_VALUE_TYPE::default();
            let mut size = data.len() as u32;
            // SAFETY: the pointers are valid during the call, and `size` is the size of `data`.
            let result = unsafe {
                RegQueryValueExW(
                    self.0,
                    &name,
                    None,
                    Some(&raw mut kind),
                    Some(data.as_mut_ptr()),
                    Some(&raw mut size),
                )
            };
            let is_complete = result != ERROR_MORE_DATA;
            if is_complete && !found(result)? {
                return Ok(None);
            }
            data.resize(size as usize, 0);
            if is_complete {
                return Ok(Some(Value { kind, data }));
            }
        }
    }

    pub fn set(&self, name: &str, value: &Value) -> Result<()> {
        let name = HSTRING::from(name);
        // SAFETY: the pointers are valid during the call.
        unsafe { RegSetValueExW(self.0, &name, None, value.kind, Some(&value.data)) }.ok()
    }

    /// Does nothing if there is no such value.
    pub fn remove(&self, name: &str) -> Result<()> {
        // SAFETY: the pointers are valid during the call.
        found(unsafe { RegDeleteValueW(self.0, &HSTRING::from(name)) }).map(drop)
    }

    pub fn names(&self) -> Result<Vec<String>> {
        // SAFETY: the pointers are valid during the call.
        list(|index, name, length| unsafe {
            RegEnumValueW(self.0, index, Some(name), length, None, None, None, None)
        })
    }

    pub fn keys(&self) -> Result<Vec<String>> {
        // SAFETY: the pointers are valid during the call.
        list(|index, name, length| unsafe {
            RegEnumKeyExW(self.0, index, Some(name), length, None, None, None, None)
        })
    }

    /// Does nothing if there is no such key below this one.
    pub fn remove_tree(&self, path: &str) -> Result<()> {
        // SAFETY: the pointers are valid during the call.
        found(unsafe { RegDeleteTreeW(self.0, &HSTRING::from(path)) }).map(drop)
    }

    pub const fn raw(&self) -> HKEY {
        self.0
    }
}

fn list(next: impl Fn(u32, PWSTR, *mut u32) -> WIN32_ERROR) -> Result<Vec<String>> {
    let mut buffer = vec![0; MAX_NAME];
    let mut names = Vec::new();
    loop {
        let mut length = buffer.len() as u32;
        let name = PWSTR(buffer.as_mut_ptr());
        let result = next(names.len() as u32, name, &raw mut length);
        if result == ERROR_NO_MORE_ITEMS {
            return Ok(names);
        }
        result.ok()?;
        names.push(String::from_utf16_lossy(&buffer[..length as usize]));
    }
}

fn enable_privileges() -> Result<()> {
    let mut token = HANDLE::default();
    // SAFETY: the pointers are valid during the calls, and the token is closed once.
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES, &raw mut token)?;
        let mut result = Ok(());
        for name in [SE_BACKUP_NAME, SE_RESTORE_NAME] {
            let mut privilege = LUID_AND_ATTRIBUTES {
                Attributes: SE_PRIVILEGE_ENABLED,
                ..Default::default()
            };
            result = result
                .and_then(|()| LookupPrivilegeValueW(None, name, &raw mut privilege.Luid))
                .and_then(|()| {
                    let privileges = TOKEN_PRIVILEGES {
                        PrivilegeCount: 1,
                        Privileges: [privilege],
                    };
                    AdjustTokenPrivileges(token, false, Some(&raw const privileges), 0, None, None)
                });
        }
        let _ = CloseHandle(token);
        result
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use windows::Win32::System::Registry::HKEY_CURRENT_USER;

    /// A key that only exists during a test.
    pub struct Temporary {
        name: String,
        pub key: Key,
    }

    impl Temporary {
        pub fn new() -> Self {
            static COUNT: AtomicU32 = AtomicU32::new(0);
            let count = COUNT.fetch_add(1, Ordering::Relaxed);
            let name = format!("KoonDSP test {} {count}", std::process::id());
            let key = Key::create(HKEY_CURRENT_USER, &format!(r"Software\{name}")).unwrap();
            Self { name, key }
        }

        /// Below the key of the current user.
        pub fn path(&self) -> String {
            format!(r"Software\{}", self.name)
        }
    }

    impl Drop for Temporary {
        fn drop(&mut self) {
            let parent = Key::create(HKEY_CURRENT_USER, "Software").unwrap();
            let _ = parent.remove_tree(&self.name);
        }
    }

    #[test]
    fn values_and_keys_can_be_written_read_and_removed() {
        let root = Temporary::new();
        let key = Key::create(root.key.raw(), r"a\b").unwrap();
        let long = "x".repeat(3000);
        for value in [
            Value::text("Kōon"),
            Value::text(&long),
            Value::number(7),
            Value::list(&["a", "b"]),
            Value::list::<&str>(&[]),
        ] {
            key.set("name", &value).unwrap();
            assert_eq!(key.get("name").unwrap(), Some(value));
        }
        assert_eq!(Value::text("Kōon").strings(), ["Kōon"]);
        assert_eq!(Value::list(&["a", "b"]).strings(), ["a", "b"]);
        assert_eq!(Value::number(7).as_number(), Some(7));

        assert_eq!(key.names().unwrap(), ["name"]);
        key.remove("name").unwrap();
        key.remove("name").unwrap();
        assert_eq!(key.get("name").unwrap(), None);
        assert_eq!(root.key.keys().unwrap(), ["a"]);
        root.key.remove_tree("a").unwrap();
        root.key.remove_tree("a").unwrap();
        assert!(Key::open(root.key.raw(), "a").unwrap().is_none());
    }
}
