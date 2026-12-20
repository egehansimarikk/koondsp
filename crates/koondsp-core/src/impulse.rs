// SPDX-License-Identifier: GPL-3.0-or-later
//! Impulse responses from WAV files.

use std::{f64::consts::PI, io::Read};

use hound::{SampleFormat, WavReader};
use thiserror::Error;

/// Longest response that is read, in frames. Far more than the convolver can use.
const MAX_FRAMES: usize = 1 << 21;
/// Frames at the end that are quieter than this, relative to the peak, are dropped.
const SILENCE: f32 = 1e-5;
/// Width of the resampling filter to each side, in samples at the lower of both rates.
const ZERO_CROSSINGS: u32 = 32;
/// Shape of the Kaiser window. Suppresses everything outside the pass band by 90 dB.
const KAISER_BETA: f64 = 9.0;

#[derive(Debug, Error)]
pub enum ImpulseError {
    #[error("not a usable WAV file: {0}")]
    Wav(#[from] hound::Error),
    #[error("impulse responses need 1, 2 or 4 channels, but this file has {0}")]
    Channels(u16),
    #[error("the file has an impossible sample rate")]
    SampleRate,
    #[error("the file contains only silence")]
    Silent,
    #[error("the file contains invalid sample values")]
    InvalidSamples,
}

/// An impulse response at its original sample rate.
#[derive(Debug, Clone, PartialEq)]
pub struct Impulse {
    sample_rate: u32,
    /// One for both sides, two for left and right, or four for left to left, left to right,
    /// right to left and right to right ("true stereo"). All have the same length.
    channels: Vec<Vec<f32>>,
}

impl Impulse {
    /// Reads a WAV file with integer or 32-bit float samples.
    ///
    /// # Errors
    /// Fails if the file is damaged, has an unusable format or contains only silence.
    pub fn read(wav: impl Read) -> Result<Self, ImpulseError> {
        let reader = WavReader::new(wav)?;
        let spec = reader.spec();
        if !matches!(spec.channels, 1 | 2 | 4) {
            return Err(ImpulseError::Channels(spec.channels));
        }
        let limit = MAX_FRAMES * usize::from(spec.channels);
        let samples: Vec<f32> = match spec.sample_format {
            SampleFormat::Float => reader
                .into_samples::<f32>()
                .take(limit)
                .collect::<Result<_, _>>()?,
            SampleFormat::Int => {
                let scale = 0.5f64.powi(i32::from(spec.bits_per_sample) - 1);
                reader
                    .into_samples::<i32>()
                    .take(limit)
                    .map(|s| s.map(|s| (f64::from(s) * scale) as f32))
                    .collect::<Result<_, _>>()?
            }
        };
        let count = usize::from(spec.channels);
        let channels = (0..count)
            .map(|c| samples.iter().skip(c).step_by(count).copied().collect())
            .collect();
        Self::new(spec.sample_rate, channels)
    }

    /// # Errors
    /// Fails if the number of channels is unusable or there is nothing but silence.
    pub fn new(sample_rate: u32, mut channels: Vec<Vec<f32>>) -> Result<Self, ImpulseError> {
        if !matches!(channels.len(), 1 | 2 | 4) {
            let count = u16::try_from(channels.len()).unwrap_or(u16::MAX);
            return Err(ImpulseError::Channels(count));
        }
        if !(1000..=1_000_000).contains(&sample_rate) {
            return Err(ImpulseError::SampleRate);
        }
        if channels.iter().flatten().any(|x| !x.is_finite()) {
            return Err(ImpulseError::InvalidSamples);
        }
        let threshold = peak(&channels) * SILENCE;
        let is_audible = |x: &f32| x.abs() > threshold;
        let end = channels
            .iter()
            .filter_map(|c| c.iter().rposition(is_audible))
            .max()
            .ok_or(ImpulseError::Silent)?;
        for channel in &mut channels {
            channel.resize(end + 1, 0.0);
        }
        Ok(Self {
            sample_rate,
            channels,
        })
    }

    #[must_use]
    pub const fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    #[must_use]
    pub fn channels(&self) -> &[Vec<f32>] {
        &self.channels
    }

    /// Length without silence at the end, in seconds.
    #[must_use]
    pub fn seconds(&self) -> f64 {
        self.channels[0].len() as f64 / f64::from(self.sample_rate)
    }

    /// Makes the response louder or quieter.
    #[must_use]
    pub fn scaled(&self, gain: f64) -> Self {
        let scaled = |x: &f32| (f64::from(*x) * gain) as f32;
        let channels = self.channels.iter();
        Self {
            sample_rate: self.sample_rate,
            channels: channels.map(|c| c.iter().map(scaled).collect()).collect(),
        }
    }

    /// Converts the response to another rate without changing its frequency response.
    ///
    /// A band-limited response that starts with a sharp peak begins to swing shortly before it.
    /// Cutting that off would alter the treble, so the result starts up to 32 samples earlier
    /// than the original, which delays the sound by well under a millisecond.
    #[must_use]
    pub fn resampled(&self, sample_rate: u32) -> Self {
        if sample_rate == self.sample_rate {
            return self.clone();
        }
        let resampled = |c: &Vec<f32>| resample(c, self.sample_rate, sample_rate);
        let mut channels: Vec<Vec<f32>> = self.channels.iter().map(resampled).collect();
        // Not needed if the original is silent at its start anyway.
        let threshold = peak(&channels) * SILENCE;
        let is_silent = |i: &usize| channels.iter().all(|c| c[*i].abs() <= threshold);
        let lead = lead_frames(self.sample_rate, sample_rate);
        let silent = (0..lead).take_while(is_silent).count();
        for channel in &mut channels {
            channel.drain(..silent);
        }
        Self {
            sample_rate,
            channels,
        }
    }
}

fn peak(channels: &[Vec<f32>]) -> f32 {
    let samples = channels.iter().flatten();
    samples.fold(0.0, |peak, x| peak.max(x.abs()))
}

/// Half the width of the resampling filter in output samples.
fn lead_frames(from: u32, to: u32) -> usize {
    let frames = u64::from(ZERO_CROSSINGS) * u64::from(to.max(from)) / u64::from(from);
    // Downsampling: the zero crossings are those of the output.
    if to < from {
        ZERO_CROSSINGS as usize
    } else {
        frames as usize + 1
    }
}

/// Windowed-sinc interpolation. The result is delayed by [`lead_frames`].
fn resample(input: &[f32], from: u32, to: u32) -> Vec<f32> {
    let divisor = gcd(from, to);
    // Moving by `up` output samples means moving by `down` input samples.
    let (up, down) = (i64::from(to / divisor), i64::from(from / divisor));
    let ratio = f64::from(from) / f64::from(to);
    // Relative to the Nyquist frequency of the input.
    let cutoff = (1.0 / ratio).min(1.0);
    let half_width = f64::from(ZERO_CROSSINGS) / cutoff;
    let reach = half_width.ceil() as i64;
    let lead = lead_frames(from, to) as i64;
    let length = (input.len() as f64 / ratio).ceil() as i64 + 2 * lead;

    let window_scale = 1.0 / bessel_i0(KAISER_BETA);
    let kernel = |t: f64| {
        let x = t / half_width;
        if x.abs() >= 1.0 {
            return 0.0;
        }
        let window = bessel_i0(KAISER_BETA * (1.0 - x * x).sqrt()) * window_scale;
        cutoff * sinc(cutoff * t) * window
    };

    let mut output = vec![0.0; length as usize];
    // Output samples `up` apart lie at the same position between two input samples, so they
    // share their weights.
    for phase in 0..up.min(length) {
        let position = (phase - lead) * down;
        let fraction = position.rem_euclid(up) as f64 / up as f64;
        // The response is a filter: more samples for the same duration would make it louder.
        let weights: Vec<f64> = (1 - reach..=reach)
            .map(|offset| ratio * kernel(fraction - offset as f64))
            .collect();
        for n in (phase..length).step_by(up as usize) {
            let first = ((n - lead) * down).div_euclid(up) + 1 - reach;
            let sum: f64 = weights
                .iter()
                .zip(first..)
                .filter_map(|(w, i)| {
                    let x = input.get(usize::try_from(i).ok()?)?;
                    Some(w * f64::from(*x))
                })
                .sum();
            output[n as usize] = sum as f32;
        }
    }
    output
}

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 { a } else { gcd(b, a % b) }
}

fn sinc(x: f64) -> f64 {
    if x == 0.0 {
        1.0
    } else {
        (PI * x).sin() / (PI * x)
    }
}

/// Modified Bessel function of the first kind, order zero.
fn bessel_i0(x: f64) -> f64 {
    let quarter = x * x / 4.0;
    let (mut sum, mut term) = (1.0, 1.0);
    for k in 1..60 {
        term *= quarter / f64::from(k * k);
        sum += term;
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Biquad, Filter, FilterKind};
    use hound::{WavSpec, WavWriter};
    use std::io::Cursor;

    fn wav(channels: u16, bits: u16, format: SampleFormat, samples: &[f64]) -> Vec<u8> {
        let mut bytes = Cursor::new(Vec::new());
        let spec = WavSpec {
            channels,
            sample_rate: 44_100,
            bits_per_sample: bits,
            sample_format: format,
        };
        let mut writer = WavWriter::new(&mut bytes, spec).unwrap();
        for x in samples {
            match format {
                SampleFormat::Float => writer.write_sample(*x as f32).unwrap(),
                SampleFormat::Int => {
                    let full_scale = 2f64.powi(i32::from(bits) - 1);
                    writer.write_sample((x * full_scale) as i32).unwrap();
                }
            }
        }
        writer.finalize().unwrap();
        bytes.into_inner()
    }

    /// Response in dB, straight from the definition of the Fourier transform.
    fn level_db(response: &[f32], freq: f64, rate: f64) -> f64 {
        let (mut re, mut im) = (0.0, 0.0);
        for (n, x) in response.iter().enumerate() {
            let (sin, cos) = (2.0 * PI * freq * n as f64 / rate).sin_cos();
            re += f64::from(*x) * cos;
            im += f64::from(*x) * sin;
        }
        20.0 * re.hypot(im).log10()
    }

    #[test]
    fn wav_files_of_all_common_formats_are_read() {
        let samples = [0.5, -0.25, 0.125, 0.0, 0.0, 0.0, 0.0, 0.0];
        for (bits, format) in [
            (16, SampleFormat::Int),
            (24, SampleFormat::Int),
            (32, SampleFormat::Int),
            (32, SampleFormat::Float),
        ] {
            let stereo = Impulse::read(wav(2, bits, format, &samples).as_slice()).unwrap();
            assert_eq!(stereo.sample_rate(), 44_100);
            // Silence at the end is gone.
            assert_eq!(stereo.channels(), [vec![0.5, 0.125], vec![-0.25, 0.0]]);
            let quad = Impulse::read(wav(4, bits, format, &samples).as_slice()).unwrap();
            assert_eq!(quad.channels().len(), 4);
            assert_eq!(quad.channels()[2], [0.125]);
        }
    }

    #[test]
    fn unusable_files_are_refused() {
        let read = |bytes: &[u8]| Impulse::read(bytes).unwrap_err();
        assert!(matches!(read(b"RIFF nonsense"), ImpulseError::Wav(_)));
        let three = wav(3, 16, SampleFormat::Int, &[0.5; 3]);
        assert!(matches!(read(&three), ImpulseError::Channels(3)));
        let silent = wav(1, 16, SampleFormat::Int, &[0.0; 100]);
        assert!(matches!(read(&silent), ImpulseError::Silent));
        let broken = wav(1, 32, SampleFormat::Float, &[0.5, f64::NAN]);
        assert!(matches!(read(&broken), ImpulseError::InvalidSamples));
        let mut truncated = wav(1, 16, SampleFormat::Int, &[0.5; 100]);
        truncated.truncate(100);
        assert!(matches!(read(&truncated), ImpulseError::Wav(_)));
    }

    #[test]
    fn resampling_keeps_the_frequency_response() {
        // The response of an equalizer, which begins with its highest value.
        let filter = Filter::new(FilterKind::Peaking, 3000.0, 9.0, 2.0);
        for (from, to) in [
            (44_100, 48_000),
            (48_000, 44_100),
            (96_000, 48_000),
            (48_000, 192_000),
            (88_200, 96_000),
            (44_100, 384_000),
        ] {
            let mut biquad = Biquad::new(filter.coefficients(f64::from(from)));
            let mut x = 1.0;
            let response = (0..4000).map(|_| biquad.process(std::mem::take(&mut x)) as f32);
            let original = Impulse::new(from, vec![response.collect()]).unwrap();
            let resampled = original.resampled(to);
            assert_eq!(resampled.sample_rate(), to);
            for freq in [30.0, 1000.0, 3000.0, 10_000.0, 18_000.0] {
                let before = level_db(&original.channels()[0], freq, f64::from(from));
                let after = level_db(&resampled.channels()[0], freq, f64::from(to));
                assert!(
                    (before - after).abs() < 0.02,
                    "{from} to {to}, {freq} Hz: {before} {after}"
                );
            }
        }
    }

    #[test]
    fn resampling_adds_no_delay_behind_initial_silence() {
        let mut response = vec![0.0; 1000];
        response[441] = 1.0;
        let impulse = Impulse::new(44_100, vec![response]).unwrap();
        let resampled = impulse.resampled(48_000);
        let channel = &resampled.channels()[0];
        let loudest = channel.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1));
        assert_eq!(loudest.unwrap().0, 480);
    }
}
