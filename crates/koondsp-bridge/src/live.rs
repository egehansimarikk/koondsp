// SPDX-License-Identifier: GPL-3.0-or-later
//! Numbers that both processes see at once, in a small mapped file.

#![allow(unsafe_code)]

use std::{
    fs, io,
    path::Path,
    sync::atomic::{AtomicU32, Ordering::Relaxed},
    time::Duration,
};

use koondsp_core::engine::Peaks;
use memmap2::{MmapOptions, MmapRaw};

const FILE: &str = "live.bin";
const SIZE: usize = 4096;
/// Changes together with the order of the numbers.
const LAYOUT: u32 = 1;
/// Weight of the newest cycle in the average load.
const LOAD_SHARE: f32 = 0.05;

/// Every bit pattern is valid for each of these, whoever writes them.
#[repr(C)]
struct Numbers {
    layout: AtomicU32,
    /// Counts changes of the sound.
    revision: AtomicU32,
    /// Counts up while the application runs.
    application: AtomicU32,
    /// Counts up while an engine runs.
    engine: AtomicU32,
    /// Bits of non-negative `f32` numbers, which sort like the numbers themselves.
    peaks: [AtomicU32; 4],
    match_gain: AtomicU32,
    sample_rate: AtomicU32,
    frames: AtomicU32,
    load: AtomicU32,
    late: AtomicU32,
    cycles: AtomicU32,
    /// Revision whose script was stopped, and why.
    script_revision: AtomicU32,
    script_failure: AtomicU32,
}

/// What an engine reports about its cycles.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Cycles {
    /// Counts up with every cycle.
    pub count: u32,
    pub sample_rate: u32,
    pub frames: u32,
    /// Share of the available time that the engine needs.
    pub load: f32,
    /// Cycles that took longer than the sound they made.
    pub late: u32,
}

#[derive(Debug)]
pub struct Live {
    /// Owns the memory that [`Self::numbers`] refers to. It is never resized.
    map: MmapRaw,
}

impl Live {
    /// Opens the file in this directory and creates it if necessary.
    ///
    /// # Errors
    /// Fails if the file cannot be created or mapped.
    pub fn open(dir: &Path) -> io::Result<Self> {
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(FILE))?;
        if file.metadata()?.len() < SIZE as u64 {
            file.set_len(SIZE as u64)?;
        }
        Self::new(MmapOptions::new().len(SIZE).map_raw(&file)?)
    }

    /// Memory of this process alone, for an engine that cannot open the file.
    ///
    /// # Errors
    /// Fails if there is no memory.
    pub fn private() -> io::Result<Self> {
        Self::new(MmapOptions::new().len(SIZE).map_anon()?.into())
    }

    fn new(map: MmapRaw) -> io::Result<Self> {
        const { assert!(size_of::<Numbers>() <= SIZE) };
        if !map.as_ptr().cast::<Numbers>().is_aligned() || map.len() < SIZE {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let live = Self { map };
        let numbers = live.numbers();
        if numbers.layout.load(Relaxed) != LAYOUT {
            for number in [&numbers.match_gain, &numbers.load, &numbers.cycles]
                .into_iter()
                .chain(&numbers.peaks)
            {
                number.store(0, Relaxed);
            }
            numbers.layout.store(LAYOUT, Relaxed);
        }
        Ok(live)
    }

    fn numbers(&self) -> &Numbers {
        // SAFETY: the mapping is large enough and aligned, as `new` has checked, and lives as long
        // as `self`. All fields are atomics, which other processes may change at any time. Nobody
        // can shorten the file below the mapping on Windows, and the directory is ours elsewhere.
        unsafe { &*self.map.as_ptr().cast::<Numbers>() }
    }

    #[must_use]
    pub fn revision(&self) -> u32 {
        self.numbers().revision.load(Relaxed)
    }

    /// Tells engines that the sound has changed.
    pub fn announce(&self) {
        self.numbers().revision.fetch_add(1, Relaxed);
    }

    /// Shows that the application is there.
    pub fn beat_application(&self) {
        self.numbers().application.fetch_add(1, Relaxed);
    }

    #[must_use]
    pub fn application_beats(&self) -> u32 {
        self.numbers().application.load(Relaxed)
    }

    /// Shows that an engine is there.
    pub fn beat_engine(&self) {
        self.numbers().engine.fetch_add(1, Relaxed);
    }

    #[must_use]
    pub fn engine_beats(&self) -> u32 {
        self.numbers().engine.load(Relaxed)
    }

    pub fn add_peaks(&self, peaks: &Peaks) {
        let all = peaks.input.iter().chain(&peaks.output);
        for (number, peak) in self.numbers().peaks.iter().zip(all) {
            number.fetch_max(peak.max(0.0).to_bits(), Relaxed);
        }
    }

    /// Returns the peaks since the last call and starts over.
    #[must_use]
    pub fn take_peaks(&self) -> Peaks {
        let [a, b, c, d] = &self.numbers().peaks;
        let take = |number: &AtomicU32| finite(number.swap(0, Relaxed));
        Peaks {
            input: [take(a), take(b)],
            output: [take(c), take(d)],
        }
    }

    pub fn set_match_gain_db(&self, gain: f32) {
        self.numbers().match_gain.store(gain.to_bits(), Relaxed);
    }

    #[must_use]
    pub fn match_gain_db(&self) -> f32 {
        finite(self.numbers().match_gain.load(Relaxed))
    }

    /// Takes note of one cycle. Real-time safe: no locks, no allocation, no system calls.
    pub fn record(&self, sample_rate: u32, frames: usize, elapsed: Duration) {
        if frames == 0 || sample_rate == 0 {
            return;
        }
        let numbers = self.numbers();
        let load = (elapsed.as_secs_f64() * f64::from(sample_rate) / frames as f64) as f32;
        let previous = finite(numbers.load.load(Relaxed));
        let average = previous + (load - previous) * LOAD_SHARE;
        numbers.load.store(average.to_bits(), Relaxed);
        numbers.sample_rate.store(sample_rate, Relaxed);
        numbers.frames.store(frames as u32, Relaxed);
        numbers.cycles.fetch_add(1, Relaxed);
        if load > 1.0 {
            numbers.late.fetch_add(1, Relaxed);
        }
    }

    #[must_use]
    pub fn cycles(&self) -> Cycles {
        let numbers = self.numbers();
        Cycles {
            count: numbers.cycles.load(Relaxed),
            sample_rate: numbers.sample_rate.load(Relaxed),
            frames: numbers.frames.load(Relaxed),
            load: finite(numbers.load.load(Relaxed)),
            late: numbers.late.load(Relaxed),
        }
    }

    /// Says that the script of this revision does not play. `reason` is not zero.
    pub fn set_script_failure(&self, revision: u32, reason: u32) {
        let numbers = self.numbers();
        numbers.script_failure.store(reason, Relaxed);
        numbers.script_revision.store(revision, Relaxed);
    }

    /// Why the script of this revision does not play. Zero if nothing is known against it.
    #[must_use]
    pub fn script_failure(&self, revision: u32) -> u32 {
        let numbers = self.numbers();
        if numbers.script_revision.load(Relaxed) == revision {
            numbers.script_failure.load(Relaxed)
        } else {
            0
        }
    }
}

/// Other programs could write nonsense there.
fn finite(bits: u32) -> f32 {
    let value = f32::from_bits(bits);
    if value.is_finite() { value } else { 0.0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_processes_see_the_same_numbers() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (
            Live::open(dir.path()).unwrap(),
            Live::open(dir.path()).unwrap(),
        );
        a.announce();
        assert_eq!(b.revision(), 1);
        b.add_peaks(&Peaks {
            input: [0.5, 0.25],
            output: [0.1, 0.2],
        });
        b.add_peaks(&Peaks {
            input: [0.3, 0.75],
            output: [0.0, 0.0],
        });
        let peaks = a.take_peaks();
        assert_eq!((peaks.input, peaks.output), ([0.5, 0.75], [0.1, 0.2]));
        assert_eq!(a.take_peaks().input, [0.0; 2]);

        for _ in 0..500 {
            b.record(48_000, 480, Duration::from_millis(2));
        }
        b.record(48_000, 480, Duration::from_millis(11));
        let cycles = a.cycles();
        assert_eq!((cycles.count, cycles.late), (501, 1));
        assert!((cycles.load - 0.245).abs() < 0.01, "{}", cycles.load);

        b.set_script_failure(7, 3);
        assert_eq!((a.script_failure(7), a.script_failure(8)), (3, 0));
    }

    #[test]
    fn nonsense_in_the_file_is_harmless() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(FILE), vec![0xff; 100]).unwrap();
        let live = Live::open(dir.path()).unwrap();
        assert_eq!(live.take_peaks(), Peaks::default());
        assert_eq!(live.match_gain_db(), 0.0);
        assert_eq!(live.cycles().load, 0.0);
    }
}
