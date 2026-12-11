// SPDX-License-Identifier: GPL-3.0-or-later
//! The audio thread must never touch the heap, because the allocator may lock.

#![allow(unsafe_code)]

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

use koondsp_core::{Filter, FilterKind, Preset, engine};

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
    for (step, rate) in [48_000.0, 48_000.0, 96_000.0, 384_000.0, 44_100.0]
        .iter()
        .enumerate()
    {
        let filter = Filter::new(FilterKind::Peaking, 1000.0, step as f64, 1.0);
        let preset = Preset {
            preamp_db: 6.0,
            filters: vec![filter; 8 * step],
        };
        controls.set(&preset, step != 1);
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
