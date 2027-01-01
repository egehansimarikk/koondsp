// SPDX-License-Identifier: GPL-3.0-or-later
//! Runs a [`Machine`] inside the engine.
//!
//! A machine has too much memory to be copied or to be created on the audio thread. The control
//! side prepares it inside an [`Instance`]. The audio thread takes it out when it starts to play
//! and puts it back when it has finished, so that the memory is freed on the control side. Both
//! are single atomic exchanges of a pointer.

use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering::Relaxed},
    },
};

use crossbeam_utils::atomic::AtomicCell;
use koondsp_liveprog::{ErrorKind, Machine, Program, Values};

/// A script prepared for one sample rate.
pub struct Instance {
    sample_rate: f64,
    has_slider_section: bool,
    machine: AtomicCell<Option<Box<Machine>>>,
    /// Index into [`FAILURES`] plus one, or 0.
    failure: AtomicU8,
}

impl fmt::Debug for Instance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Instance")
            .field("sample_rate", &self.sample_rate)
            .field("failure", &self.failure())
            .finish_non_exhaustive()
    }
}

// Otherwise it would use a lock.
const _: () = assert!(AtomicCell::<Option<Box<Machine>>>::is_lock_free());

/// What can go wrong while a script plays.
const FAILURES: [ErrorKind; 2] = [ErrorKind::TooSlow, ErrorKind::NotANumber];

impl Instance {
    /// Prepares a script. This allocates and may take a while.
    ///
    /// # Errors
    /// Fails if the `@init` section takes too long.
    pub fn new(
        program: Arc<Program>,
        sample_rate: f64,
        values: &Values,
    ) -> Result<Self, ErrorKind> {
        let has_slider_section = program.has_slider_section();
        let machine = Machine::new(program, sample_rate, values)?;
        Ok(Self {
            sample_rate,
            has_slider_section,
            machine: AtomicCell::new(Some(Box::new(machine))),
            failure: AtomicU8::new(0),
        })
    }

    #[must_use]
    pub const fn sample_rate(&self) -> f64 {
        self.sample_rate
    }

    /// Whether the parameters can change while it plays. Otherwise a new instance is necessary.
    #[must_use]
    pub const fn takes_values(&self) -> bool {
        self.has_slider_section
    }

    /// Why the engine has stopped the script, if it has.
    #[must_use]
    pub fn failure(&self) -> Option<ErrorKind> {
        let code = usize::from(self.failure.load(Relaxed));
        FAILURES.get(code.wrapping_sub(1)).copied()
    }
}

/// A machine that the audio thread has taken out of its instance.
#[derive(Debug)]
struct Running {
    instance: Arc<Instance>,
    machine: Box<Machine>,
}

impl Running {
    fn start(instance: &Arc<Instance>, values: &Values) -> Option<Self> {
        let mut machine = instance.machine.take()?;
        machine.set_values(values);
        Some(Self {
            instance: Arc::clone(instance),
            machine,
        })
    }

    fn give_back(self) {
        // The place is empty, because this machine was taken from it. Nothing is freed here.
        self.instance.machine.store(Some(self.machine));
    }
}

/// The place in the engine where a script runs.
#[derive(Debug, Default)]
pub(crate) struct Stage {
    current: Option<Running>,
    next: Option<Running>,
    /// Whether `next` is about to replace `current`.
    is_changing: bool,
}

impl Stage {
    /// Switches to another script without a transition.
    pub fn restart(&mut self, script: Option<(&Arc<Instance>, &Values)>) {
        for running in [self.current.take(), self.next.take()] {
            running.into_iter().for_each(Running::give_back);
        }
        self.is_changing = false;
        self.current = script.and_then(|(instance, values)| Running::start(instance, values));
    }

    /// Begins a transition to another script. If it is the same one, only its parameters change.
    pub fn change(&mut self, script: Option<(&Arc<Instance>, &Values)>) {
        match (&mut self.current, script) {
            (None, None) => {}
            (Some(running), Some((instance, values)))
                if Arc::ptr_eq(&running.instance, instance) =>
            {
                running.machine.set_values(values);
            }
            (_, script) => {
                self.next = script.and_then(|(instance, values)| Running::start(instance, values));
                self.is_changing = true;
            }
        }
    }

    /// Ends a transition.
    pub fn finish_change(&mut self) {
        if self.is_changing {
            if let Some(old) = self.current.take() {
                old.give_back();
            }
            self.current = self.next.take();
            self.is_changing = false;
        }
    }

    /// Processes a frame. `weight` goes from 0 to 1 during a transition.
    #[inline]
    pub fn process(&mut self, frame: [f64; 2], weight: f64) -> [f64; 2] {
        let run = |running: &mut Option<Running>| match running {
            Some(running) => running.machine.process(frame),
            None => frame,
        };
        let mut output = run(&mut self.current);
        if self.is_changing {
            let next = run(&mut self.next);
            for (out, next) in output.iter_mut().zip(next) {
                *out += (next - *out) * weight;
            }
        }
        output
    }

    /// Call it once per block.
    pub fn finish_block(&mut self) {
        for running in [&mut self.current, &mut self.next].into_iter().flatten() {
            running.machine.flush_denormals();
            if let Some(failure) = running.machine.failure() {
                let code = FAILURES.iter().position(|f| *f == failure).unwrap_or(0) + 1;
                running.instance.failure.store(code as u8, Relaxed);
            }
        }
    }
}
