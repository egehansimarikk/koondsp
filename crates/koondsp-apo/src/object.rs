// SPDX-License-Identifier: GPL-3.0-or-later
//! The COM object that the audio service creates.
//!
//! Written by hand, because the audio service may make it part of another object (aggregation),
//! which the macros of the `windows` crate do not support. Each interface is a pointer to a table
//! of functions. They lie one after another at the start of [`Object`], so the object is found by
//! going back from the interface that a function was called on.
//!
//! No panic may leave a function that the audio service calls. Those that do more than return a
//! number go through [`guarded`].

use std::{
    cell::UnsafeCell,
    ffi::c_void,
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    ptr::null_mut,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU32, Ordering},
    },
};

use koondsp_bridge::{live::Live, loaded::Loaded, processor::Worker};
use windows::{
    Win32::{
        Foundation::{
            E_INVALIDARG, E_NOINTERFACE, E_OUTOFMEMORY, E_POINTER, E_UNEXPECTED, PROPERTYKEY,
            S_FALSE, S_OK,
        },
        Media::Audio::Apo::{
            APO_CONNECTION_DESCRIPTOR, APO_CONNECTION_PROPERTY, APO_FLAG, APO_FLAG_DEFAULT,
            APO_FLAG_INPLACE, APO_REG_PROPERTIES, APOERR_ALREADY_UNLOCKED, APOERR_APO_LOCKED,
            APOERR_FORMAT_NOT_SUPPORTED, APOERR_INVALID_CONNECTION_FORMAT,
            APOERR_NUM_CONNECTIONS_INVALID, APOInitBaseStruct, BUFFER_INVALID, BUFFER_SILENT,
            BUFFER_VALID, IAudioMediaType, IAudioProcessingObject, IAudioProcessingObject_Vtbl,
            IAudioProcessingObjectConfiguration, IAudioProcessingObjectConfiguration_Vtbl,
            IAudioProcessingObjectRT, IAudioProcessingObjectRT_Vtbl, IAudioSystemEffects,
            IAudioSystemEffects_Vtbl,
        },
        System::Com::CoTaskMemAlloc,
        UI::Shell::PropertiesSystem::IPropertyStore,
    },
    core::{BSTR, GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface},
};

use crate::{
    CLSID,
    dsp::{self, Buffers, Dsp},
    format::Format,
};

/// `PKEY_AudioEndpoint_GUID`
const ENDPOINT_GUID: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x1da5d803_d492_4edd_8c23_e0c0ffee7f0e),
    pid: 4,
};
/// Where the properties of the device are in every version of the data for `Initialize`.
const ENDPOINT_PROPERTIES_OFFSET: usize = size_of::<APOInitBaseStruct>().next_multiple_of(8);
/// Units of 100 ns in a second.
const TIME_UNITS: u64 = 10_000_000;

/// Runs something that must not let a panic out.
fn guarded(run: impl FnOnce() -> HRESULT) -> HRESULT {
    catch_unwind(AssertUnwindSafe(run)).unwrap_or(E_UNEXPECTED)
}

/// What only the control functions touch.
#[derive(Debug, Default)]
struct Control {
    /// GUID of the device, if the audio service has told.
    endpoint: Option<String>,
    worker: Option<Worker>,
    format: Option<Format>,
}

#[repr(C)]
pub struct Object {
    /// The object itself, without any object around it.
    inner: &'static IUnknown_Vtbl,
    processing: &'static IAudioProcessingObject_Vtbl,
    real_time: &'static IAudioProcessingObjectRT_Vtbl,
    configuration: &'static IAudioProcessingObjectConfiguration_Vtbl,
    effects: &'static IAudioSystemEffects_Vtbl,

    /// The object around this one, or `inner`. Not counted, as the rules of aggregation demand.
    outer: *mut c_void,
    references: AtomicU32,
    dir: PathBuf,
    control: Mutex<Control>,
    /// Only the audio thread touches this while the object is locked for processing, and only the
    /// control functions at other times. That is what the audio service guarantees.
    dsp: UnsafeCell<Option<Dsp>>,
}

/// Positions of the interfaces at the start of [`Object`].
const INNER: usize = 0;
const PROCESSING: usize = 1;
const REAL_TIME: usize = 2;
const CONFIGURATION: usize = 3;
const EFFECTS: usize = 4;

static INNER_TABLE: IUnknown_Vtbl = IUnknown_Vtbl {
    QueryInterface: inner_query_interface,
    AddRef: inner_add_ref,
    Release: inner_release,
};

static PROCESSING_TABLE: IAudioProcessingObject_Vtbl = IAudioProcessingObject_Vtbl {
    base__: outer_table::<PROCESSING>(),
    Reset: reset,
    GetLatency: get_latency,
    GetRegistrationProperties: get_registration_properties,
    Initialize: initialize,
    IsInputFormatSupported: is_format_supported,
    IsOutputFormatSupported: is_format_supported,
    GetInputChannelCount: get_input_channel_count,
};

static REAL_TIME_TABLE: IAudioProcessingObjectRT_Vtbl = IAudioProcessingObjectRT_Vtbl {
    base__: outer_table::<REAL_TIME>(),
    APOProcess: process,
    CalcInputFrames: same_frames,
    CalcOutputFrames: same_frames,
};

static CONFIGURATION_TABLE: IAudioProcessingObjectConfiguration_Vtbl =
    IAudioProcessingObjectConfiguration_Vtbl {
        base__: outer_table::<CONFIGURATION>(),
        LockForProcess: lock_for_process,
        UnlockForProcess: unlock_for_process,
    };

static EFFECTS_TABLE: IAudioSystemEffects_Vtbl = IAudioSystemEffects_Vtbl {
    base__: outer_table::<EFFECTS>(),
};

const fn outer_table<const INDEX: usize>() -> IUnknown_Vtbl {
    IUnknown_Vtbl {
        QueryInterface: outer_query_interface::<INDEX>,
        AddRef: outer_add_ref::<INDEX>,
        Release: outer_release::<INDEX>,
    }
}

impl Object {
    /// Creates an object and returns the interface of this id. With an object around it, that has
    /// to be `IUnknown`.
    ///
    /// # Safety
    /// `outer` must be null or an object that outlives this one, and `interface` must be valid.
    pub unsafe fn create(
        dir: PathBuf,
        outer: *mut c_void,
        id: &GUID,
        interface: *mut *mut c_void,
    ) -> HRESULT {
        let object = Box::into_raw(Box::new(Self {
            inner: &INNER_TABLE,
            processing: &PROCESSING_TABLE,
            real_time: &REAL_TIME_TABLE,
            configuration: &CONFIGURATION_TABLE,
            effects: &EFFECTS_TABLE,
            outer,
            references: AtomicU32::new(1),
            dir,
            control: Mutex::default(),
            dsp: UnsafeCell::new(None),
        }));
        // SAFETY: the object is new and has one reference, which is given back here. The caller
        // gets its own, if the interface exists.
        unsafe {
            if outer.is_null() {
                (*object).outer = object.cast();
            }
            let result = inner_query_interface(object.cast(), id, interface);
            inner_release(object.cast());
            result
        }
    }

    /// # Safety
    /// `this` must be the interface at this position of a living object.
    const unsafe fn of<'a, const INDEX: usize>(this: *mut c_void) -> &'a Self {
        // SAFETY: the interfaces are pointers at the start of the object.
        unsafe { &*this.cast::<*const c_void>().sub(INDEX).cast::<Self>() }
    }

    fn control(&self) -> MutexGuard<'_, Control> {
        self.control.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock(&self, format: Format) -> HRESULT {
        let mut control = self.control();
        if control.worker.is_some() {
            return APOERR_APO_LOCKED;
        }
        let live = Live::open(&self.dir).or_else(|_| Live::private());
        let Ok(live) = live.map(Arc::new) else {
            return E_OUTOFMEMORY;
        };
        let Format {
            sample_rate,
            channels,
            ..
        } = format;
        let worker = Worker::start(self.dir.clone(), Arc::clone(&live), sample_rate);
        let Ok((worker, engine)) = worker else {
            return E_OUTOFMEMORY;
        };
        let dsp = Dsp::new(engine, live, sample_rate, channels as usize);
        // SAFETY: nothing is processed before this function has returned.
        unsafe { *self.dsp.get() = Some(dsp) };
        if let Some(endpoint) = &control.endpoint {
            // Nothing depends on it but what the application shows.
            let _ = Loaded::now(endpoint, sample_rate, channels).write(&self.dir);
        }
        control.worker = Some(worker);
        control.format = Some(format);
        S_OK
    }

    fn unlock(&self) -> HRESULT {
        let Some(worker) = self.control().worker.take() else {
            return APOERR_ALREADY_UNLOCKED;
        };
        // SAFETY: nothing is processed any more once this function is called.
        unsafe { *self.dsp.get() = None };
        drop(worker);
        S_OK
    }
}

unsafe extern "system" fn inner_query_interface(
    this: *mut c_void,
    id: *const GUID,
    interface: *mut *mut c_void,
) -> HRESULT {
    if interface.is_null() || id.is_null() {
        return E_POINTER;
    }
    // SAFETY: neither is null, and the caller promises that they are valid.
    unsafe {
        let index = match *id {
            IUnknown::IID => INNER,
            IAudioProcessingObject::IID => PROCESSING,
            IAudioProcessingObjectRT::IID => REAL_TIME,
            IAudioProcessingObjectConfiguration::IID => CONFIGURATION,
            IAudioSystemEffects::IID => EFFECTS,
            _ => {
                *interface = null_mut();
                return E_NOINTERFACE;
            }
        };
        let found: *mut c_void = this.cast::<*const c_void>().add(index).cast();
        *interface = found;
        // Counts for whoever the interface counts for.
        let table = *found.cast::<*const IUnknown_Vtbl>();
        ((*table).AddRef)(found);
    }
    S_OK
}

unsafe extern "system" fn inner_add_ref(this: *mut c_void) -> u32 {
    // SAFETY: only called on `inner`.
    let object = unsafe { Object::of::<INNER>(this) };
    object.references.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn inner_release(this: *mut c_void) -> u32 {
    // SAFETY: only called on `inner`.
    let object = unsafe { Object::of::<INNER>(this) };
    let references = object.references.fetch_sub(1, Ordering::AcqRel) - 1;
    if references == 0 {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let _ = object.unlock();
            // SAFETY: made by `Box::into_raw`, and this was the last reference.
            drop(unsafe { Box::from_raw(this.cast::<Object>()) });
        }));
    }
    references
}

/// # Safety
/// `this` must be the interface at this position of a living object.
unsafe fn outer<const INDEX: usize>(this: *mut c_void) -> (*mut c_void, &'static IUnknown_Vtbl) {
    // SAFETY: the object around this one outlives it, and its table never goes away before it.
    unsafe {
        let outer = Object::of::<INDEX>(this).outer;
        (outer, &**outer.cast::<*const IUnknown_Vtbl>())
    }
}

unsafe extern "system" fn outer_query_interface<const INDEX: usize>(
    this: *mut c_void,
    id: *const GUID,
    interface: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: passed on as it came.
    unsafe {
        let (outer, table) = outer::<INDEX>(this);
        (table.QueryInterface)(outer, id, interface)
    }
}

unsafe extern "system" fn outer_add_ref<const INDEX: usize>(this: *mut c_void) -> u32 {
    // SAFETY: passed on as it came.
    unsafe {
        let (outer, table) = outer::<INDEX>(this);
        (table.AddRef)(outer)
    }
}

unsafe extern "system" fn outer_release<const INDEX: usize>(this: *mut c_void) -> u32 {
    // SAFETY: passed on as it came.
    unsafe {
        let (outer, table) = outer::<INDEX>(this);
        (table.Release)(outer)
    }
}

const unsafe extern "system" fn reset(_this: *mut c_void) -> HRESULT {
    S_OK
}

unsafe extern "system" fn get_latency(this: *mut c_void, time: *mut i64) -> HRESULT {
    if time.is_null() {
        return E_POINTER;
    }
    guarded(|| {
        // SAFETY: only called on `processing`.
        let object = unsafe { Object::of::<PROCESSING>(this) };
        let rate = object.control().format.map_or(48_000, |f| f.sample_rate);
        let latency = dsp::latency(rate) as u64 * TIME_UNITS / u64::from(rate);
        // SAFETY: not null, and the caller promises that it is valid.
        unsafe { *time = latency as i64 };
        S_OK
    })
}

unsafe extern "system" fn get_registration_properties(
    _this: *mut c_void,
    properties: *mut *mut APO_REG_PROPERTIES,
) -> HRESULT {
    if properties.is_null() {
        return E_POINTER;
    }
    let text = |text: &str| {
        let mut buffer = [0; 256];
        for (slot, unit) in buffer.iter_mut().zip(text.encode_utf16()) {
            *slot = unit;
        }
        buffer
    };
    let value = APO_REG_PROPERTIES {
        clsid: CLSID,
        Flags: APO_FLAG(APO_FLAG_DEFAULT.0 | APO_FLAG_INPLACE.0),
        szFriendlyName: text(koondsp_bridge::NAME),
        szCopyrightInfo: text(koondsp_bridge::COPYRIGHT),
        u32MajorVersion: 1,
        u32MinorVersion: 0,
        u32MinInputConnections: 1,
        u32MaxInputConnections: 1,
        u32MinOutputConnections: 1,
        u32MaxOutputConnections: 1,
        u32MaxInstances: u32::MAX,
        u32NumAPOInterfaces: 1,
        iidAPOInterfaceList: [IAudioProcessingObject::IID],
    };
    // SAFETY: the memory is large enough and belongs to the caller from now on.
    unsafe {
        let memory: *mut APO_REG_PROPERTIES = CoTaskMemAlloc(size_of_val(&value)).cast();
        *properties = memory;
        if memory.is_null() {
            return E_OUTOFMEMORY;
        }
        memory.write(value);
    }
    S_OK
}

unsafe extern "system" fn initialize(this: *mut c_void, size: u32, data: *const u8) -> HRESULT {
    guarded(|| {
        let size = size as usize;
        // The audio service passes data, but it may be called without.
        if data.is_null() || size < size_of::<APOInitBaseStruct>() {
            return if size == 0 { S_OK } else { E_INVALIDARG };
        }
        // SAFETY: there is enough data for it.
        let base = unsafe { data.cast::<APOInitBaseStruct>().read_unaligned() };
        if base.clsid != CLSID {
            return E_INVALIDARG;
        }
        if size >= ENDPOINT_PROPERTIES_OFFSET + size_of::<*mut c_void>() {
            // SAFETY: as long as this, the data has a pointer there. It is null or an object that
            // lives at least as long as this call.
            let endpoint = unsafe {
                let pointer = data.add(ENDPOINT_PROPERTIES_OFFSET);
                let store = pointer.cast::<*mut c_void>().read_unaligned();
                IPropertyStore::from_raw_borrowed(&store).and_then(endpoint_guid)
            };
            // SAFETY: only called on `processing`.
            let object = unsafe { Object::of::<PROCESSING>(this) };
            object.control().endpoint = endpoint;
        }
        S_OK
    })
}

fn endpoint_guid(store: &IPropertyStore) -> Option<String> {
    // SAFETY: both are valid.
    let value = unsafe { store.GetValue(&ENDPOINT_GUID) }.ok()?;
    let text = BSTR::try_from(&value).ok()?.to_string();
    (!text.is_empty()).then_some(text)
}

/// Both sides have to be the same, so this does for either of them.
unsafe extern "system" fn is_format_supported(
    _this: *mut c_void,
    opposite: *mut c_void,
    requested: *mut c_void,
    supported: *mut *mut c_void,
) -> HRESULT {
    if supported.is_null() {
        return E_POINTER;
    }
    guarded(|| {
        // SAFETY: each is null or an object that lives at least as long as this call.
        let (opposite, requested) = unsafe {
            *supported = null_mut();
            (
                IAudioMediaType::from_raw_borrowed(&opposite),
                IAudioMediaType::from_raw_borrowed(&requested),
            )
        };
        let Some(requested) = requested else {
            return E_POINTER;
        };
        let give = |media_type: IAudioMediaType, result| {
            // SAFETY: not null, and the caller promises that it is valid.
            unsafe { *supported = media_type.into_raw() };
            result
        };
        let other = opposite.and_then(Format::of);
        match (Format::of(requested), other) {
            (Some(format), Some(other)) if !format.matches(&other) => {
                give(other.into_media_type(), S_FALSE)
            }
            (Some(_), _) => give(requested.clone(), S_OK),
            (None, other) => match other.or_else(|| Format::suggestion(requested)) {
                Some(format) => give(format.into_media_type(), S_FALSE),
                None => APOERR_FORMAT_NOT_SUPPORTED,
            },
        }
    })
}

unsafe extern "system" fn get_input_channel_count(this: *mut c_void, count: *mut u32) -> HRESULT {
    if count.is_null() {
        return E_POINTER;
    }
    guarded(|| {
        // SAFETY: only called on `processing`, and the pointer is not null.
        unsafe {
            let object = Object::of::<PROCESSING>(this);
            *count = object.control().format.map_or(2, |f| f.channels);
        }
        S_OK
    })
}

/// # Safety
/// `connections` must point to that many valid pointers.
unsafe fn only<'a, T>(count: u32, connections: *const *const T) -> Option<&'a T> {
    if count != 1 || connections.is_null() {
        return None;
    }
    // SAFETY: as the caller promises.
    unsafe { (*connections).as_ref() }
}

unsafe extern "system" fn lock_for_process(
    this: *mut c_void,
    input_count: u32,
    inputs: *const *const APO_CONNECTION_DESCRIPTOR,
    output_count: u32,
    outputs: *const *const APO_CONNECTION_DESCRIPTOR,
) -> HRESULT {
    guarded(|| {
        // SAFETY: the audio service passes as many as it says.
        let connections = unsafe { (only(input_count, inputs), only(output_count, outputs)) };
        let (Some(input), Some(output)) = connections else {
            return APOERR_NUM_CONNECTIONS_INVALID;
        };
        let [input, output] =
            [input, output].map(|side| side.pFormat.as_ref().and_then(Format::of));
        match (input, output) {
            (Some(input), Some(output)) if input.matches(&output) => {
                // SAFETY: only called on `configuration`.
                unsafe { Object::of::<CONFIGURATION>(this) }.lock(input)
            }
            _ => APOERR_INVALID_CONNECTION_FORMAT,
        }
    })
}

unsafe extern "system" fn unlock_for_process(this: *mut c_void) -> HRESULT {
    // SAFETY: only called on `configuration`.
    guarded(|| unsafe { Object::of::<CONFIGURATION>(this) }.unlock())
}

/// The real-time function. Panics of the engine do not get as far as here.
unsafe extern "system" fn process(
    this: *mut c_void,
    input_count: u32,
    inputs: *const *const APO_CONNECTION_PROPERTY,
    output_count: u32,
    outputs: *mut *mut APO_CONNECTION_PROPERTY,
) {
    // SAFETY: the audio service only calls this while the object is locked, never twice at once,
    // and passes as many connections as it says.
    let (object, input, output) = unsafe {
        let output = if output_count == 1 && !outputs.is_null() {
            (*outputs).as_mut()
        } else {
            None
        };
        (
            Object::of::<REAL_TIME>(this),
            only(input_count, inputs),
            output,
        )
    };
    let (Some(input), Some(output)) = (input, output) else {
        return;
    };
    output.u32ValidFrameCount = input.u32ValidFrameCount;
    // SAFETY: see the field.
    let dsp = unsafe { &mut *object.dsp.get() };
    let (Some(dsp), false) = (dsp, input.u32BufferFlags == BUFFER_INVALID) else {
        output.u32BufferFlags = BUFFER_INVALID;
        return;
    };
    let is_silent = input.u32BufferFlags == BUFFER_SILENT;
    let buffers = Buffers {
        // The content of a silent buffer is undefined.
        input: if is_silent {
            std::ptr::null()
        } else {
            input.pBuffer as *const f32
        },
        output: output.pBuffer as *mut f32,
        frames: input.u32ValidFrameCount as usize,
    };
    // SAFETY: the buffers belong to connections of the format that the object was locked with.
    let is_audible = unsafe { dsp.process(buffers) };
    output.u32BufferFlags = if is_audible {
        BUFFER_VALID
    } else {
        BUFFER_SILENT
    };
}

const unsafe extern "system" fn same_frames(_this: *mut c_void, frames: u32) -> u32 {
    frames
}
