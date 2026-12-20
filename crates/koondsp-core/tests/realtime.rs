// SPDX-License-Identifier: GPL-3.0-or-later
//! The audio thread must never touch the heap, because the allocator may lock.

#![allow(unsafe_code)]

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

use std::sync::Arc;

use koondsp_core::{
    Filter, FilterKind, Preset, calibration,
    convolver::Kernel,
    ddc, engine,
    graphic::{self, GraphicEq},
    impulse::Impulse,
    script::Instance,
    studio::{self, OutputKind},
};
use koondsp_liveprog::{Program, builtin};

struct Counting;

thread_local! {
    static CALLS: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: forwards to the system allocator unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        CALLS.set(CALLS.get() + 1);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        CALLS.set(CALLS.get() + 1);
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn processing_never_allocates_or_frees() {
    let (mut controls, mut engine) = engine::create();
    let mut sum = 0.0;
    let impulse = Impulse::new(48_000, vec![vec![0.1; 5000]; 4]).unwrap();
    for (step, rate) in [48_000.0, 48_000.0, 96_000.0, 384_000.0, 44_100.0]
        .iter()
        .enumerate()
    {
        let filter = Filter::new(FilterKind::Peaking, 1000.0, step as f64, 1.0);
        let mut preset = Preset {
            preamp_db: 6.0,
            filters: vec![filter; 8 * step],
            ..Preset::default()
        };
        let effects = &mut preset.effects;
        effects.graphic = GraphicEq {
            enabled: step % 2 == 0,
            layout: graphic::Layout::ThirdOctave,
            gains: vec![3.0; 31],
        };
        effects.bass.enabled = step != 2;
        effects.stereo.enabled = true;
        effects.crossfeed.enabled = step != 3;
        effects.convolver.enabled = step != 4;
        effects.ddc = ddc::parse("SR_44100:1,0,0,0.5,0").unwrap().0;
        effects.tube.enabled = step != 2;
        effects.reverb.enabled = step != 1;
        effects.reverb.size = 0.2 * step as f64;
        effects.compressor.enabled = true;
        effects.liveprog.enabled = true;
        effects.studio = studio::Settings::new(&studio::modes()[step].name);
        let calibration = (step != 2).then(|| Arc::new(calibration::kernel(*rate as u32)));
        let kind = if step % 2 == 0 {
            OutputKind::Speaker
        } else {
            OutputKind::Headphone
        };
        controls.set_output(kind, calibration);
        // Replaces the previous script and kernel, which the engine must not free.
        controls.set_kernel(Some(Arc::new(Kernel::new(&impulse, *rate as u32))));
        let program = Arc::new(Program::compile(builtin::scripts()[step].source).unwrap());
        let defaults = program.defaults();
        let instance = Instance::new(Arc::clone(&program), *rate, &defaults).unwrap();
        let instance = Arc::new(instance);
        controls.set_script(Some((Arc::clone(&instance), defaults)));
        controls.set(&preset, step != 1);
        controls.set_compare(step % 2 == 0);
        let before = CALLS.get();
        for _ in 0..20 {
            engine.process(*rate, 1024, |i| [(i as f32).sin(); 2], |_, [l, _]| sum += l);
        }
        assert_eq!(CALLS.get(), before, "at {rate} Hz");

        // The same script with other values
        let name = program.metadata().params[0].name.clone();
        let values = program.values(&[(name, 1.0)].into());
        controls.set_script(Some((instance, values)));
        controls.set(&preset, true);
        let before = CALLS.get();
        for _ in 0..20 {
            engine.process(*rate, 1024, |i| [(i as f32).sin(); 2], |_, [l, _]| sum += l);
        }
        let _ = controls.take_peaks();
        assert_eq!(CALLS.get(), before, "at {rate} Hz");
    }
    assert!(sum.is_finite());
    drop(vec![1u8; 8]);
    assert!(CALLS.get() > 0, "the counter itself must work");
}
