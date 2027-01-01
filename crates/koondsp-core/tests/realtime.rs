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

/// Small source of numbers that are the same in every run.
struct Random(u64);

impl Random {
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }

    fn between(&mut self, low: f64, high: f64) -> f64 {
        low + (high - low) * self.next()
    }

    fn flip(&mut self) -> bool {
        self.next() < 0.5
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[(self.next() * items.len() as f64) as usize]
    }

    fn preset(&mut self) -> Preset {
        let kinds = [
            FilterKind::Peaking,
            FilterKind::LowShelf,
            FilterKind::HighShelf,
        ];
        let count = self.between(0.0, 40.0) as usize;
        let filters = (0..count).map(|_| {
            let (kind, freq) = (*self.pick(&kinds), self.between(1.0, 40_000.0));
            Filter::new(
                kind,
                freq,
                self.between(-30.0, 30.0),
                self.between(0.05, 30.0),
            )
        });
        let filters = filters.collect();
        let mut preset = Preset {
            preamp_db: self.between(-30.0, 30.0),
            filters,
            ..Preset::default()
        };
        let effects = &mut preset.effects;
        effects.graphic.enabled = self.flip();
        effects.ddc = ddc::parse("SR_44100:1,0,0,0.5,0").unwrap().0;
        effects.ddc.enabled = self.flip();
        effects.bass.enabled = self.flip();
        effects.tube.enabled = self.flip();
        effects.convolver.enabled = self.flip();
        effects.stereo.enabled = self.flip();
        effects.stereo.width = self.between(0.0, 3.0);
        effects.crossfeed.enabled = self.flip();
        effects.reverb.enabled = self.flip();
        effects.reverb.size = self.next();
        effects.liveprog.enabled = self.flip();
        effects.compressor.enabled = self.flip();
        let mode = &self.pick(studio::modes()).name;
        effects.studio = studio::Settings::new(mode);
        preset
    }
}

/// Hosts decide about block sizes and rates, and plugins before this one about the samples.
#[test]
fn nothing_that_a_host_does_can_disturb_the_audio_thread() {
    const RATES: [u32; 7] = [8000, 44_100, 48_000, 96_000, 192_000, 384_000, 768_000];
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let (mut controls, mut engine) = engine::create();
    let impulse = Impulse::new(48_000, vec![vec![0.1; 3000]; 2]).unwrap();
    let ceiling = 10f32.powf(-0.5 / 20.0) * 1.000_01;
    for step in 0..60 {
        let rate = *random.pick(&RATES);
        let preset = random.preset();
        assert!(preset.is_valid());
        let kernel = Arc::new(Kernel::new(&impulse, rate));
        controls.set_kernel(random.flip().then_some(kernel));
        let source = random.pick(builtin::scripts()).source;
        let program = Arc::new(Program::compile(source).unwrap());
        let defaults = program.defaults();
        let instance = Instance::new(program, f64::from(rate), &defaults).unwrap();
        controls.set_script(Some((Arc::new(instance), defaults)));
        let kind = *random.pick(&[OutputKind::Speaker, OutputKind::Headphone]);
        controls.set_output(kind, None);
        controls.set(&preset, true);
        controls.set_compare(random.flip());

        let (mut highest, mut invalid) = (0.0f32, 0);
        let before = CALLS.get();
        for block in [0, 1, 7, 480, 4096, 1, 0, 4096] {
            let level = random.between(0.0, 4.0) as f32;
            engine.process(
                f64::from(rate),
                block,
                |i| match i % 97 {
                    13 => [f32::NAN, f32::INFINITY],
                    _ => [(i as f32).sin() * level, (i as f32 * 0.1).cos() * level],
                },
                |_, frame| {
                    for x in frame {
                        invalid += u32::from(!x.is_finite());
                        highest = highest.max(x.abs());
                    }
                },
            );
        }
        assert_eq!(CALLS.get(), before, "step {step} at {rate} Hz");
        assert_eq!(invalid, 0, "step {step} at {rate} Hz: {preset:?}");
        assert!(highest <= ceiling, "{highest} in step {step} at {rate} Hz");
    }
}
