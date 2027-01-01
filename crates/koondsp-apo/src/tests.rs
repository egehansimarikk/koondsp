// SPDX-License-Identifier: GPL-3.0-or-later
//! Uses the object the way the audio service does.

use std::{
    mem::ManuallyDrop,
    ptr::{null, null_mut},
    sync::atomic::{AtomicU32, Ordering},
};

use koondsp_bridge::{loaded::Loaded, publisher::Publisher};
use koondsp_core::{
    Preset,
    impulse::Impulse,
    player::{self, Sound},
    studio::OutputKind,
};
use tempfile::TempDir;
use windows::{
    Win32::{
        Foundation::{PROPERTYKEY, S_OK},
        Media::{
            Audio::Apo::{
                APO_CONNECTION_BUFFER_TYPE_EXTERNAL, APO_CONNECTION_DESCRIPTOR,
                APO_CONNECTION_PROPERTY, APOERR_ALREADY_UNLOCKED, APOERR_APO_LOCKED,
                APOERR_INVALID_CONNECTION_FORMAT, APOInitBaseStruct, APOInitSystemEffects2,
                BUFFER_INVALID, BUFFER_SILENT, BUFFER_VALID, IAudioMediaType,
                IAudioProcessingObject, IAudioProcessingObjectConfiguration,
                IAudioProcessingObjectRT, IAudioSystemEffects,
            },
            KernelStreaming::KSDATAFORMAT_SUBTYPE_PCM,
        },
        System::Com::{CoTaskMemFree, StructuredStorage::PROPVARIANT},
        UI::Shell::PropertiesSystem::{IPropertyStore, IPropertyStore_Impl},
    },
    core::{IUnknown_Vtbl, implement},
};

use super::*;
use crate::format::Format;

const ENDPOINT: &str = "{7b9c1c72-29fe-4f96-a6b3-115ee29a9cc4}";

struct NoFiles;

impl player::Library for NoFiles {
    fn impulse(&self, _: &str) -> Option<Impulse> {
        None
    }

    fn script(&self, _: &str) -> Option<String> {
        None
    }
}

fn factory(dir: &TempDir) -> IClassFactory {
    Factory {
        dir: dir.path().to_owned(),
    }
    .into()
}

fn object(dir: &TempDir) -> IAudioProcessingObject {
    // SAFETY: nothing around it.
    unsafe { factory(dir).CreateInstance(None) }.unwrap()
}

const fn format(sample_rate: u32, channels: u32) -> Format {
    Format {
        sample_rate,
        channels,
        channel_mask: 0,
    }
}

fn lock(
    object: &IAudioProcessingObject,
    input: Format,
    output: Format,
) -> windows::core::Result<()> {
    let descriptor = |format: Format| APO_CONNECTION_DESCRIPTOR {
        Type: APO_CONNECTION_BUFFER_TYPE_EXTERNAL,
        pBuffer: 0,
        u32MaxFrameCount: 480,
        pFormat: ManuallyDrop::new(Some(format.into_media_type())),
        u32Signature: 0,
    };
    let (mut input, mut output) = (descriptor(input), descriptor(output));
    let configuration: IAudioProcessingObjectConfiguration = object.cast().unwrap();
    // SAFETY: one valid connection on each side.
    unsafe {
        let result = configuration.LockForProcess(&[&raw const input], &[&raw const output]);
        ManuallyDrop::drop(&mut input.pFormat);
        ManuallyDrop::drop(&mut output.pFormat);
        result
    }
}

fn unlock(object: &IAudioProcessingObject) -> windows::core::Result<()> {
    let configuration: IAudioProcessingObjectConfiguration = object.cast().unwrap();
    // SAFETY: nothing is being processed.
    unsafe { configuration.UnlockForProcess() }
}

/// Processes in place. Returns the flags of the output.
fn process(
    object: &IAudioProcessingObject,
    samples: &mut [f32],
    channels: usize,
    flags: windows::Win32::Media::Audio::Apo::APO_BUFFER_FLAGS,
) -> windows::Win32::Media::Audio::Apo::APO_BUFFER_FLAGS {
    let input = APO_CONNECTION_PROPERTY {
        pBuffer: samples.as_mut_ptr() as usize,
        u32ValidFrameCount: (samples.len() / channels) as u32,
        u32BufferFlags: flags,
        u32Signature: 0,
    };
    let mut output = APO_CONNECTION_PROPERTY {
        u32ValidFrameCount: 0,
        u32BufferFlags: BUFFER_INVALID,
        ..input
    };
    let real_time: IAudioProcessingObjectRT = object.cast().unwrap();
    let (inputs, mut outputs) = ([&raw const input], [&raw mut output]);
    // SAFETY: one connection on each side, with a buffer as long as it says.
    unsafe {
        real_time.APOProcess(1, inputs.as_ptr(), 1, outputs.as_mut_ptr());
    }
    assert_eq!(output.u32ValidFrameCount, input.u32ValidFrameCount);
    output.u32BufferFlags
}

/// Properties of a device.
#[implement(IPropertyStore)]
struct Properties;

impl IPropertyStore_Impl for Properties_Impl {
    fn GetCount(&self) -> Result<u32> {
        Ok(1)
    }

    fn GetAt(&self, _: u32, _: *mut PROPERTYKEY) -> Result<()> {
        Ok(())
    }

    fn GetValue(&self, key: *const PROPERTYKEY) -> Result<PROPVARIANT> {
        // SAFETY: the object passes a valid key.
        assert_eq!(unsafe { (*key).pid }, 4);
        Ok(PROPVARIANT::from(ENDPOINT))
    }

    fn SetValue(&self, _: *const PROPERTYKEY, _: *const PROPVARIANT) -> Result<()> {
        Ok(())
    }

    fn Commit(&self) -> Result<()> {
        Ok(())
    }
}

#[test]
fn what_is_published_is_heard_and_the_application_learns_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let preset = Preset {
        preamp_db: -6.0206,
        ..Preset::default()
    };
    let sound = Sound {
        preset: &preset,
        enabled: true,
        compare: false,
        output: OutputKind::Headphone,
        is_calibrated: false,
    };
    let mut publisher = Publisher::open(dir.path()).unwrap();
    publisher.publish(&sound, &NoFiles).unwrap();

    let object = object(&dir);
    let properties: IPropertyStore = Properties.into();
    let mut data = APOInitSystemEffects2 {
        APOInit: APOInitBaseStruct {
            cbSize: size_of::<APOInitSystemEffects2>() as u32,
            clsid: CLSID,
        },
        pAPOEndpointProperties: ManuallyDrop::new(Some(properties)),
        ..Default::default()
    };
    // SAFETY: the data is as long as it says.
    unsafe {
        let bytes = (&raw const data).cast::<u8>();
        let bytes = std::slice::from_raw_parts(bytes, size_of_val(&data));
        object.Initialize(bytes).unwrap();
        ManuallyDrop::drop(&mut data.pAPOEndpointProperties);
    }

    lock(&object, format(48_000, 2), format(48_000, 2)).unwrap();
    let mut samples = [0.0; 960];
    for _ in 0..50 {
        samples = [0.5; 960];
        assert_eq!(
            process(&object, &mut samples, 2, BUFFER_VALID),
            BUFFER_VALID
        );
    }
    assert!((samples[959] - 0.25).abs() < 1e-5, "{}", samples[959]);
    assert_eq!(publisher.live().cycles().count, 50);
    unlock(&object).unwrap();

    let loaded = Loaded::read(dir.path(), ENDPOINT).unwrap();
    assert_eq!((loaded.sample_rate, loaded.channels), (48_000, 2));
}

#[test]
fn the_threads_of_the_audio_service_are_large_enough() {
    /// What `audiodg.exe` gives each of its threads. Others have four times as much.
    const STACK_SIZE: usize = 512 * 1024;
    let run = || {
        let dir = tempfile::tempdir().unwrap();
        let object = object(&dir);
        lock(&object, format(48_000, 2), format(48_000, 2)).unwrap();
        process(&object, &mut [0.5; 960], 2, BUFFER_VALID);
        unlock(&object).unwrap();
    };
    let thread = std::thread::Builder::new().stack_size(STACK_SIZE);
    thread.spawn(run).unwrap().join().unwrap();
}

#[test]
fn without_a_directory_the_sound_passes_through() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing");
    let factory: IClassFactory = Factory { dir: missing }.into();
    // SAFETY: nothing around it.
    let object: IAudioProcessingObject = unsafe { factory.CreateInstance(None) }.unwrap();
    lock(&object, format(44_100, 2), format(44_100, 2)).unwrap();
    let mut samples = [0.5; 960];
    process(&object, &mut samples, 2, BUFFER_VALID);
    assert!(samples[958..].iter().all(|x| *x == 0.5));
}

#[test]
fn silence_and_invalid_buffers_are_passed_on() {
    let dir = tempfile::tempdir().unwrap();
    let object = object(&dir);
    let mut samples = [f32::NAN; 960];
    // Not locked yet
    assert_eq!(
        process(&object, &mut samples, 2, BUFFER_VALID),
        BUFFER_INVALID
    );
    lock(&object, format(48_000, 2), format(48_000, 2)).unwrap();
    // The content of a silent buffer means nothing.
    assert_eq!(
        process(&object, &mut samples, 2, BUFFER_SILENT),
        BUFFER_SILENT
    );
    assert_eq!(samples, [0.0; 960]);
    assert_eq!(
        process(&object, &mut samples, 2, BUFFER_INVALID),
        BUFFER_INVALID
    );
}

#[test]
fn locking_follows_the_rules() {
    let dir = tempfile::tempdir().unwrap();
    let object = object(&dir);
    let code = |result: windows::core::Result<()>| result.unwrap_err().code();
    assert_eq!(code(unlock(&object)), APOERR_ALREADY_UNLOCKED);
    assert_eq!(
        code(lock(&object, format(48_000, 2), format(44_100, 2))),
        APOERR_INVALID_CONNECTION_FORMAT
    );
    for rate in [48_000, 192_000] {
        lock(&object, format(rate, 8), format(rate, 8)).unwrap();
        assert_eq!(
            code(lock(&object, format(rate, 8), format(rate, 8))),
            APOERR_APO_LOCKED
        );
        // SAFETY: a valid object.
        unsafe {
            assert_eq!(object.GetInputChannelCount().unwrap(), 8);
            let latency = object.GetLatency().unwrap();
            assert!((14_000..=15_000).contains(&latency), "{latency}");
        }
        unlock(&object).unwrap();
    }
}

#[test]
fn formats_are_negotiated() {
    let dir = tempfile::tempdir().unwrap();
    let object = object(&dir);
    let ask = |opposite: Option<&IAudioMediaType>, requested: &IAudioMediaType| {
        let mut supported = null_mut();
        // SAFETY: valid objects. The result is owned from here on.
        unsafe {
            let result = (Interface::vtable(&object).IsInputFormatSupported)(
                object.as_raw(),
                opposite.map_or(null_mut(), Interface::as_raw),
                requested.as_raw(),
                &raw mut supported,
            );
            let supported = (!supported.is_null()).then(|| IAudioMediaType::from_raw(supported));
            (result, supported.as_ref().and_then(Format::of))
        }
    };
    let stereo = format(48_000, 2);
    let surround = format(48_000, 6);
    let media_type = stereo.into_media_type();
    assert_eq!(ask(None, &media_type), (S_OK, Some(stereo)));
    assert_eq!(ask(Some(&media_type), &media_type), (S_OK, Some(stereo)));
    assert_eq!(
        ask(Some(&media_type), &surround.into_media_type()),
        (S_FALSE, Some(stereo))
    );

    // Integers are not processed, but the same in floating point is.
    let integers = stereo.into_media_type();
    // SAFETY: an object of our own that nobody else uses.
    unsafe {
        let wave = integers.GetAudioFormat();
        let wave = wave.cast::<windows::Win32::Media::Audio::WAVEFORMATEXTENSIBLE>();
        (&raw mut (*wave).SubFormat).write_unaligned(KSDATAFORMAT_SUBTYPE_PCM);
    }
    assert_eq!(ask(None, &integers), (S_FALSE, Some(stereo)));
}

#[test]
fn the_registration_describes_the_object() {
    let dir = tempfile::tempdir().unwrap();
    // SAFETY: a valid object. The memory is ours afterwards.
    unsafe {
        let properties = object(&dir).GetRegistrationProperties().unwrap();
        let value = properties.read_unaligned();
        CoTaskMemFree(Some(properties.cast()));
        assert_eq!({ value.clsid }, CLSID);
        let name = { value.szFriendlyName };
        let end = name.iter().position(|x| *x == 0).unwrap();
        assert_eq!(String::from_utf16_lossy(&name[..end]), koondsp_bridge::NAME);
    }
}

/// An object around another one. Only answers for itself what the test asks for.
#[repr(C)]
struct Outer {
    table: &'static IUnknown_Vtbl,
    references: AtomicU32,
    inner: *mut c_void,
}

static OUTER_TABLE: IUnknown_Vtbl = IUnknown_Vtbl {
    QueryInterface: outer_query_interface,
    AddRef: outer_add_ref,
    Release: outer_release,
};

unsafe extern "system" fn outer_query_interface(
    this: *mut c_void,
    id: *const GUID,
    interface: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: only called by the tests, with valid pointers.
    unsafe {
        if *id == IUnknown::IID {
            outer_add_ref(this);
            *interface = this;
            return S_OK;
        }
        let inner = (*this.cast::<Outer>()).inner;
        IUnknown::from_raw_borrowed(&inner)
            .unwrap()
            .query(id, interface)
    }
}

unsafe extern "system" fn outer_add_ref(this: *mut c_void) -> u32 {
    // SAFETY: as above.
    unsafe { &(*this.cast::<Outer>()).references }.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn outer_release(this: *mut c_void) -> u32 {
    // SAFETY: as above.
    unsafe { &(*this.cast::<Outer>()).references }.fetch_sub(1, Ordering::Relaxed) - 1
}

#[test]
fn it_can_be_part_of_another_object() {
    let dir = tempfile::tempdir().unwrap();
    let factory = factory(&dir);
    let mut outer = Outer {
        table: &OUTER_TABLE,
        references: AtomicU32::new(1),
        inner: null_mut(),
    };
    let this: *mut c_void = (&raw mut outer).cast();
    let create = |id: &GUID, interface: &mut *mut c_void| {
        // SAFETY: the outer object outlives everything below.
        unsafe {
            (Interface::vtable(&factory).CreateInstance)(factory.as_raw(), this, id, interface)
        }
    };
    let mut interface = null_mut();
    assert_eq!(
        create(&IAudioProcessingObject::IID, &mut interface),
        CLASS_E_NOAGGREGATION
    );
    assert_eq!(create(&IUnknown::IID, &mut interface), S_OK);
    // SAFETY: as above, and the pointers are valid.
    unsafe {
        (*this.cast::<Outer>()).inner = interface;
        let whole = IUnknown::from_raw_borrowed(&this).unwrap();
        let references = || (*this.cast::<Outer>()).references.load(Ordering::Relaxed);
        {
            // Every interface leads back to the whole, and counts for it.
            let object: IAudioProcessingObject = whole.cast().unwrap();
            let effects: IAudioSystemEffects = object.cast().unwrap();
            assert_eq!(references(), 3);
            assert_eq!(effects.cast::<IUnknown>().unwrap().as_raw(), this);
            lock(&object, format(48_000, 2), format(48_000, 2)).unwrap();
        }
        assert_eq!(references(), 1);
        // Still locked. The end of the object also ends its thread.
        drop(IUnknown::from_raw(interface));
    }
}

#[test]
fn only_our_class_is_known() {
    let mut interface = null_mut();
    let other = GUID::from_u128(1);
    // SAFETY: valid pointers.
    unsafe {
        let result = DllGetClassObject(&raw const other, &IClassFactory::IID, &raw mut interface);
        assert_eq!(result, CLASS_E_CLASSNOTAVAILABLE);
        assert!(interface.is_null());
        assert_eq!(
            DllGetClassObject(null(), &IClassFactory::IID, &raw mut interface),
            E_POINTER
        );
        let result = DllGetClassObject(&CLSID, &IClassFactory::IID, &raw mut interface);
        assert_eq!(result, S_OK);
        drop(IClassFactory::from_raw(interface));
    }
}
