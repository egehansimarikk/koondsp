// SPDX-License-Identifier: GPL-3.0-or-later
//! How the engine is doing. The real-time thread only stores a few numbers in atomics; whoever
//! asks does the rest.

use std::{
    sync::atomic::{AtomicU32, Ordering::Relaxed},
    time::{Duration, Instant},
};

use koondsp_bridge::live::Live;
use koondsp_ipc::Health;

/// Weight of the newest cycle in the average load.
const LOAD_SHARE: f32 = 0.05;
/// Without a cycle for this long, nothing is playing. Longer than the longest cycle.
const IDLE_AFTER: Duration = Duration::from_millis(500);

/// Written by the real-time thread alone.
#[derive(Debug, Default)]
pub struct Monitor {
    sample_rate: AtomicU32,
    quantum: AtomicU32,
    /// Bits of an `f32`.
    load: AtomicU32,
    dropouts: AtomicU32,
    cycles: AtomicU32,
}

impl Monitor {
    /// Takes note of one cycle in which `frames` frames took `elapsed` to process. `dropped`
    /// buffers came too late to be played.
    ///
    /// Real-time safe: no locks, no allocation.
    pub fn record(&self, sample_rate: f64, frames: usize, elapsed: Duration, dropped: u32) {
        let mut dropped = dropped;
        if frames > 0 && sample_rate > 0.0 {
            let load = (elapsed.as_secs_f64() * sample_rate / frames as f64) as f32;
            let previous = f32::from_bits(self.load.load(Relaxed));
            let average = previous + (load - previous) * LOAD_SHARE;
            self.load.store(average.to_bits(), Relaxed);
            self.sample_rate.store(sample_rate as u32, Relaxed);
            self.quantum.store(frames as u32, Relaxed);
            self.cycles.fetch_add(1, Relaxed);
            // Longer than the sound it made: it cannot have been on time.
            dropped += u32::from(load > 1.0);
        }
        if dropped > 0 {
            self.dropouts.fetch_add(dropped, Relaxed);
        }
    }
}

/// Turns the counters of a [`Monitor`], or of an engine in another process, into a [`Health`] report.
#[derive(Debug, Default)]
pub struct Reader {
    cycles: u32,
    /// When the count of cycles last changed.
    active_at: Option<Instant>,
}

impl Reader {
    pub fn read(&mut self, monitor: &Monitor) -> Health {
        let report = Health {
            sample_rate: monitor.sample_rate.load(Relaxed),
            quantum: monitor.quantum.load(Relaxed),
            load: f32::from_bits(monitor.load.load(Relaxed)),
            dropouts: monitor.dropouts.load(Relaxed),
            is_active: false,
        };
        self.judge(monitor.cycles.load(Relaxed), report)
    }

    pub fn read_remote(&mut self, live: &Live) -> Health {
        let cycles = live.cycles();
        let report = Health {
            sample_rate: cycles.sample_rate,
            quantum: cycles.frames,
            load: cycles.load,
            dropouts: cycles.late,
            is_active: false,
        };
        self.judge(cycles.count, report)
    }

    /// Without cycles, nothing is playing, and the load is that of the past.
    fn judge(&mut self, cycles: u32, report: Health) -> Health {
        if cycles != self.cycles {
            self.cycles = cycles;
            self.active_at = Some(Instant::now());
        }
        let is_active = self.active_at.is_some_and(|at| at.elapsed() < IDLE_AFTER);
        Health {
            load: if is_active { report.load } else { 0.0 },
            is_active,
            ..report
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_quantum_load_and_dropouts() {
        let monitor = Monitor::default();
        let mut reader = Reader::default();
        assert_eq!(reader.read(&monitor), Health::default());

        // 1024 frames at 48 kHz are about 21.3 ms, of which a fifth is used.
        for _ in 0..500 {
            monitor.record(48_000.0, 1024, Duration::from_micros(4267), 0);
        }
        let health = reader.read(&monitor);
        assert_eq!((health.sample_rate, health.quantum), (48_000, 1024));
        assert!((health.load - 0.2).abs() < 0.001, "{}", health.load);
        assert!(health.is_active);
        assert_eq!(health.dropouts, 0);

        monitor.record(48_000.0, 1024, Duration::from_millis(30), 2);
        monitor.record(48_000.0, 0, Duration::ZERO, 1);
        assert_eq!(reader.read(&monitor).dropouts, 4);
    }

    #[test]
    fn silence_has_no_load() {
        let monitor = Monitor::default();
        monitor.record(48_000.0, 256, Duration::from_millis(1), 0);
        let mut reader = Reader::default();
        assert!(reader.read(&monitor).load > 0.0);
        reader.active_at = Instant::now().checked_sub(IDLE_AFTER);
        let health = reader.read(&monitor);
        assert!(!health.is_active);
        assert_eq!((health.load, health.quantum), (0.0, 256));
    }
}
