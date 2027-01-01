// SPDX-License-Identifier: GPL-3.0-or-later
//! The engine between the buffers of the audio service. Runs on its real-time thread: no
//! allocation, no locks, no system calls.

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
    time::Instant,
};

use koondsp_bridge::live::Live;
use koondsp_core::{engine::Engine, limiter::Limiter};

/// Where the sound comes from and where it goes, as interleaved samples. Both may be the same.
#[derive(Debug, Clone, Copy)]
pub struct Buffers {
    /// Null for silence.
    pub input: *const f32,
    pub output: *mut f32,
    pub frames: usize,
}

#[derive(Debug)]
pub struct Dsp {
    engine: Box<Engine>,
    others: Delay,
    live: Arc<Live>,
    sample_rate: u32,
    channels: usize,
    /// Whether the engine has panicked. Nobody knows what state it is in, so it stays off.
    has_failed: bool,
}

/// Keeps the channels beyond the front pair in time with it.
#[derive(Debug)]
struct Delay {
    samples: Vec<f32>,
    position: usize,
}

impl Delay {
    fn swap(&mut self, sample: f32) -> f32 {
        let Some(slot) = self.samples.get_mut(self.position) else {
            return sample;
        };
        let delayed = std::mem::replace(slot, sample);
        self.position = (self.position + 1) % self.samples.len();
        delayed
    }
}

/// Delay of the engine in frames.
pub fn latency(sample_rate: u32) -> usize {
    Limiter::new(f64::from(sample_rate)).latency()
}

impl Dsp {
    pub fn new(engine: Box<Engine>, live: Arc<Live>, sample_rate: u32, channels: usize) -> Self {
        let others = channels.saturating_sub(2);
        Self {
            engine,
            others: Delay {
                samples: vec![0.0; others * latency(sample_rate)],
                position: 0,
            },
            live,
            sample_rate,
            channels,
            has_failed: false,
        }
    }

    /// Returns whether there is anything to be heard.
    ///
    /// # Safety
    /// Both buffers must have room for that many frames of [`Self::new`]'s number of channels, and
    /// must be either the same or apart from each other.
    pub unsafe fn process(&mut self, buffers: Buffers) -> bool {
        if !self.has_failed {
            let run = AssertUnwindSafe(|| {
                // SAFETY: as the caller promises.
                unsafe { self.run(buffers) }
            });
            if let Ok(is_audible) = catch_unwind(run) {
                return is_audible;
            }
            self.has_failed = true;
        }
        let Buffers {
            input,
            output,
            frames,
        } = buffers;
        let samples = frames * self.channels;
        // SAFETY: as the caller promises. `copy` allows that both are the same.
        unsafe {
            if input.is_null() {
                output.write_bytes(0, samples);
            } else {
                input.copy_to(output, samples);
            }
        }
        !input.is_null()
    }

    /// # Safety
    /// See [`Self::process`].
    unsafe fn run(&mut self, buffers: Buffers) -> bool {
        let start = Instant::now();
        let Buffers {
            input,
            output,
            frames,
        } = buffers;
        let Self {
            engine,
            others,
            channels,
            ..
        } = self;
        let channels = *channels;
        let sample = |frame: usize, channel: usize| {
            if input.is_null() {
                0.0
            } else {
                // SAFETY: the engine only asks for frames below `frames`, and the channel exists.
                unsafe { input.add(frame * channels + channel).read() }
            }
        };
        let mut is_audible = false;
        let mut put = |frame: usize, channel: usize, value: f32| {
            is_audible |= value != 0.0;
            // SAFETY: as above.
            unsafe { output.add(frame * channels + channel).write(value) };
        };
        engine.process(
            f64::from(self.sample_rate),
            frames,
            |frame| [sample(frame, 0), sample(frame, usize::from(channels > 1))],
            |frame, [left, right]| {
                // Each frame is read before it is written, so both buffers may be the same.
                for channel in 2..channels {
                    put(frame, channel, others.swap(sample(frame, channel)));
                }
                if channels == 1 {
                    put(frame, 0, (left + right) * 0.5);
                } else {
                    put(frame, 0, left);
                    put(frame, 1, right);
                }
            },
        );
        self.live.record(self.sample_rate, frames, start.elapsed());
        is_audible
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use koondsp_core::{Preset, engine};

    fn dsp(preset: Option<&Preset>, channels: usize) -> Dsp {
        let (mut controls, engine) = engine::create();
        if let Some(preset) = preset {
            controls.set(preset, true);
        }
        let live = Arc::new(Live::private().unwrap());
        Dsp::new(Box::new(engine), live, 48_000, channels)
    }

    /// Processes in place, in blocks of 10 ms.
    fn run(dsp: &mut Dsp, samples: &mut [f32]) -> bool {
        let mut is_audible = false;
        for block in samples.chunks_mut(480 * dsp.channels) {
            let pointer = block.as_mut_ptr();
            let buffers = Buffers {
                input: pointer,
                output: pointer,
                frames: block.len() / dsp.channels,
            };
            // SAFETY: both are the same block, which is as long as it says.
            is_audible |= unsafe { dsp.process(buffers) };
        }
        is_audible
    }

    #[test]
    fn all_channels_stay_in_time() {
        for channels in [1, 2, 6, 8] {
            let mut dsp = dsp(None, channels);
            let input: Vec<f32> = (0..4800 * channels)
                .map(|i| (i % 997) as f32 / 1e3)
                .collect();
            let mut samples = input.clone();
            assert!(run(&mut dsp, &mut samples));
            let delay = latency(48_000) * channels;
            assert_eq!(samples[delay..], input[..input.len() - delay]);
            assert!(samples[..delay].iter().all(|x| *x == 0.0));
            assert_eq!(dsp.live.cycles().count, 10);
        }
    }

    #[test]
    fn only_the_front_pair_is_processed() {
        let preset = Preset {
            preamp_db: -6.0206,
            ..Preset::default()
        };
        let mut dsp = dsp(Some(&preset), 4);
        let mut samples = vec![0.5; 48_000 * 4];
        run(&mut dsp, &mut samples);
        let last = &samples[samples.len() - 4..];
        assert!((last[0] - 0.25).abs() < 1e-5 && (last[1] - 0.25).abs() < 1e-5);
        assert_eq!(last[2..], [0.5, 0.5]);
    }

    #[test]
    fn silence_lets_the_rest_fade_out_first() {
        let mut dsp = dsp(None, 2);
        run(&mut dsp, &mut [0.5; 960]);
        let mut output = [1.0; 960];
        let buffers = Buffers {
            input: std::ptr::null(),
            output: output.as_mut_ptr(),
            frames: 480,
        };
        // SAFETY: there is room for 480 frames of two channels.
        assert!(unsafe { dsp.process(buffers) });
        assert!(output[..10].iter().all(|x| *x == 0.5));
        // SAFETY: as above.
        assert!(!unsafe { dsp.process(buffers) });
        assert!(output.iter().all(|x| *x == 0.0));
    }

    #[test]
    fn after_a_failure_the_sound_passes_through() {
        let mut dsp = dsp(None, 2);
        dsp.has_failed = true;
        let mut samples = [0.25; 960];
        assert!(run(&mut dsp, &mut samples));
        assert_eq!(samples, [0.25; 960]);
        let buffers = Buffers {
            input: std::ptr::null(),
            output: samples.as_mut_ptr(),
            frames: 480,
        };
        // SAFETY: there is room for 480 frames of two channels.
        assert!(!unsafe { dsp.process(buffers) });
        assert_eq!(samples, [0.0; 960]);
    }
}
