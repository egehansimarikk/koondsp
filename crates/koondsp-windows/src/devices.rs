// SPDX-License-Identifier: GPL-3.0-or-later
//! The connected audio outputs.

use std::marker::PhantomData;

use windows::{
    Win32::{
        Devices::FunctionDiscovery::{PKEY_Device_EnumeratorName, PKEY_Device_FriendlyName},
        Foundation::{PROPERTYKEY, RPC_E_CHANGED_MODE},
        Media::Audio::{
            DEVICE_STATE_ACTIVE, EndpointFormFactor, Handset, Headphones, Headset, IMMDevice,
            IMMDeviceEnumerator, MMDeviceEnumerator, PKEY_AudioEndpoint_FormFactor, eMultimedia,
            eRender,
        },
        System::Com::{
            CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
            CoUninitialize, STGM_READ,
        },
        UI::Shell::PropertiesSystem::IPropertyStore,
    },
    core::{BSTR, HSTRING, Result},
};

/// Beginning of the identifiers of all outputs, followed by their GUID.
const ID_PREFIX: &str = "{0.0.0.00000000}.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    /// GUID with braces, which stays the same when the device is connected again.
    pub id: String,
    /// As in the settings of Windows, such as "Speakers (Realtek(R) Audio)".
    pub name: String,
    pub is_headphone: bool,
    pub is_bluetooth: bool,
    /// Whether Windows plays to it unless a program has chosen another one.
    pub is_default: bool,
}

/// COM on this thread, as long as this exists. The pointer keeps it on the thread.
pub struct Com {
    is_ours: bool,
    _thread: PhantomData<*const ()>,
}

impl Com {
    pub fn new() -> Result<Self> {
        // SAFETY: undone when dropped.
        let result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        // Somebody else may have done it in another way, which is fine as well.
        let is_ours = result != RPC_E_CHANGED_MODE;
        if is_ours {
            result.ok()?;
        }
        Ok(Self {
            is_ours,
            _thread: PhantomData,
        })
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.is_ours {
            // SAFETY: belongs to the call in `new` on the same thread.
            unsafe { CoUninitialize() };
        }
    }
}

fn enumerator() -> Result<IMMDeviceEnumerator> {
    // SAFETY: only called while there is a `Com`.
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

/// # Errors
/// Fails if the audio service does not run.
pub fn outputs() -> Result<Vec<Device>> {
    let _com = Com::new()?;
    let enumerator = enumerator()?;
    // SAFETY: valid objects.
    unsafe {
        // There may be none.
        let default = enumerator
            .GetDefaultAudioEndpoint(eRender, eMultimedia)
            .and_then(|device| id(&device))
            .unwrap_or_default();
        let devices = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
        let count = devices.GetCount()?;
        Ok((0..count)
            // Without those that have just been disconnected
            .filter_map(|i| describe(&devices.Item(i).ok()?, &default).ok())
            .collect())
    }
}

/// Opens an output. Only while there is a [`Com`].
pub fn open(id: &str) -> Result<IMMDevice> {
    let id = HSTRING::from(format!("{ID_PREFIX}{id}"));
    // SAFETY: valid arguments.
    unsafe { enumerator()?.GetDevice(&id) }
}

fn id(device: &IMMDevice) -> Result<String> {
    // SAFETY: a valid object. The text belongs to us and is freed once.
    unsafe {
        let text = device.GetId()?;
        let id = text.to_string().unwrap_or_default();
        CoTaskMemFree(Some(text.0.cast()));
        let id = id.strip_prefix(ID_PREFIX).unwrap_or(&id);
        Ok(id.to_ascii_lowercase())
    }
}

fn describe(device: &IMMDevice, default: &str) -> Result<Device> {
    let id = id(device)?;
    // SAFETY: a valid object.
    let store = unsafe { device.OpenPropertyStore(STGM_READ) }?;
    let form_factor =
        number(&store, &PKEY_AudioEndpoint_FormFactor).map(|n| EndpointFormFactor(n.cast_signed()));
    let bus = text(&store, &PKEY_Device_EnumeratorName).unwrap_or_default();
    Ok(Device {
        name: text(&store, &PKEY_Device_FriendlyName).unwrap_or_else(|| id.clone()),
        is_headphone: form_factor.is_some_and(|f| [Headphones, Headset, Handset].contains(&f)),
        is_bluetooth: bus.to_ascii_uppercase().starts_with("BTH"),
        is_default: id == default,
        id,
    })
}

fn text(store: &IPropertyStore, key: &PROPERTYKEY) -> Option<String> {
    // SAFETY: valid arguments.
    let value = unsafe { store.GetValue(key) }.ok()?;
    let text = BSTR::try_from(&value).ok()?.to_string();
    (!text.is_empty()).then_some(text)
}

fn number(store: &IPropertyStore, key: &PROPERTYKEY) -> Option<u32> {
    // SAFETY: valid arguments.
    let value = unsafe { store.GetValue(key) }.ok()?;
    u32::try_from(&value).ok()
}

/// Whether this can be the GUID of a device. It becomes part of a path in the registry.
pub fn is_id(text: &str) -> bool {
    let inner = text.strip_prefix('{').and_then(|t| t.strip_suffix('}'));
    inner.is_some_and(|t| t.len() == 36 && t.chars().all(|c| c.is_ascii_hexdigit() || c == '-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_cannot_leave_their_key() {
        assert!(is_id("{7b9c1c72-29fe-4f96-a6b3-115ee29a9cc4}"));
        for text in [
            "",
            "7b9c1c72-29fe-4f96-a6b3-115ee29a9cc4",
            r"{7b9c1c72-29fe-4f96-a6b3-115ee29a9\..}",
            "{ğb9c1c72-29fe-4f96-a6b3-115ee29a9cc}",
        ] {
            assert!(!is_id(text), "{text}");
        }
    }

    #[test]
    fn outputs_have_identifiers_and_names() {
        // Computers that only run tests may have no audio service.
        for device in outputs().unwrap_or_default() {
            assert!(is_id(&device.id) && !device.name.is_empty(), "{device:?}");
        }
    }
}
