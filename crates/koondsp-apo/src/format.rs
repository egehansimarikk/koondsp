// SPDX-License-Identifier: GPL-3.0-or-later
//! Formats of the sound, as the audio service describes them.

use windows::{
    Win32::{
        Foundation::E_POINTER,
        Media::{
            Audio::{
                Apo::{
                    AUDIOMEDIATYPE_EQUAL_FORMAT_DATA, AUDIOMEDIATYPE_EQUAL_FORMAT_TYPES,
                    AUDIOMEDIATYPE_EQUAL_FORMAT_USER_DATA, IAudioMediaType, IAudioMediaType_Impl,
                    UNCOMPRESSEDAUDIOFORMAT,
                },
                WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0,
            },
            KernelStreaming::WAVE_FORMAT_EXTENSIBLE,
            Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
        },
    },
    core::{BOOL, Ref, Result, implement},
};

const MAX_CHANNELS: u32 = 32;
const SAMPLE_RATES: std::ops::RangeInclusive<u32> = 8000..=384_000;
const SAMPLE_BYTES: u32 = 4;

/// Interleaved 32-bit floating point samples, the only kind that is processed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    pub sample_rate: u32,
    pub channels: u32,
    pub channel_mask: u32,
}

impl Format {
    /// `None` if this is something else.
    pub fn of(media_type: &IAudioMediaType) -> Option<Self> {
        let format = uncompressed(media_type)?;
        let is_float = format.guidFormatType == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
            && format.dwBytesPerSampleContainer == SAMPLE_BYTES
            && format.dwValidBitsPerSample == SAMPLE_BYTES * 8;
        let format = Self::similar(&format);
        (is_float && format.is_possible()).then_some(format)
    }

    /// The closest to this one that can be processed, if there is any.
    pub fn suggestion(media_type: &IAudioMediaType) -> Option<Self> {
        let format = Self::similar(&uncompressed(media_type)?);
        format.is_possible().then_some(format)
    }

    fn similar(format: &UNCOMPRESSEDAUDIOFORMAT) -> Self {
        Self {
            sample_rate: format.fFramesPerSecond as u32,
            channels: format.dwSamplesPerFrame,
            channel_mask: format.dwChannelMask,
        }
    }

    fn is_possible(&self) -> bool {
        (1..=MAX_CHANNELS).contains(&self.channels) && SAMPLE_RATES.contains(&self.sample_rate)
    }

    /// Whether the samples of both mean the same. Some describe the channels, some do not.
    pub fn matches(&self, other: &Self) -> bool {
        self.sample_rate == other.sample_rate && self.channels == other.channels
    }

    pub fn into_media_type(self) -> IAudioMediaType {
        let block = self.channels * SAMPLE_BYTES;
        MediaType(WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
                nChannels: self.channels as u16,
                nSamplesPerSec: self.sample_rate,
                nAvgBytesPerSec: self.sample_rate * block,
                nBlockAlign: block as u16,
                wBitsPerSample: SAMPLE_BYTES as u16 * 8,
                cbSize: (size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>()) as u16,
            },
            Samples: WAVEFORMATEXTENSIBLE_0 {
                wValidBitsPerSample: SAMPLE_BYTES as u16 * 8,
            },
            dwChannelMask: self.channel_mask,
            SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
        })
        .into()
    }
}

fn uncompressed(media_type: &IAudioMediaType) -> Option<UNCOMPRESSEDAUDIOFORMAT> {
    let mut format = UNCOMPRESSEDAUDIOFORMAT::default();
    // SAFETY: the audio service passes a valid object, and the result has its own memory.
    unsafe { media_type.GetUncompressedAudioFormat(&raw mut format) }.ok()?;
    Some(format)
}

/// What is suggested to the audio service.
#[implement(IAudioMediaType)]
struct MediaType(WAVEFORMATEXTENSIBLE);

impl IAudioMediaType_Impl for MediaType_Impl {
    fn IsCompressedFormat(&self) -> Result<BOOL> {
        Ok(false.into())
    }

    fn IsEqual(&self, other: Ref<'_, IAudioMediaType>) -> Result<u32> {
        let format = |media_type| Format::of(media_type);
        let own: IAudioMediaType = Format {
            sample_rate: self.0.Format.nSamplesPerSec,
            channels: self.0.Format.nChannels.into(),
            channel_mask: self.0.dwChannelMask,
        }
        .into_media_type();
        Ok(if format(other.ok()?) == format(&own) {
            AUDIOMEDIATYPE_EQUAL_FORMAT_TYPES
                | AUDIOMEDIATYPE_EQUAL_FORMAT_DATA
                | AUDIOMEDIATYPE_EQUAL_FORMAT_USER_DATA
        } else {
            0
        })
    }

    fn GetAudioFormat(&self) -> *mut WAVEFORMATEX {
        // Callers only read it, in spite of the type.
        (&raw const self.0).cast_mut().cast()
    }

    fn GetUncompressedAudioFormat(&self, format: *mut UNCOMPRESSEDAUDIOFORMAT) -> Result<()> {
        if format.is_null() {
            return Err(E_POINTER.into());
        }
        let value = UNCOMPRESSEDAUDIOFORMAT {
            guidFormatType: self.0.SubFormat,
            dwSamplesPerFrame: self.0.Format.nChannels.into(),
            dwBytesPerSampleContainer: SAMPLE_BYTES,
            dwValidBitsPerSample: SAMPLE_BYTES * 8,
            fFramesPerSecond: self.0.Format.nSamplesPerSec as f32,
            dwChannelMask: self.0.dwChannelMask,
        };
        // SAFETY: not null, and the caller promises that there is room.
        unsafe { format.write(value) };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_survive_the_way_through_the_interface() {
        let format = Format {
            sample_rate: 44_100,
            channels: 6,
            channel_mask: 0x3f,
        };
        let media_type = format.into_media_type();
        assert_eq!(Format::of(&media_type), Some(format));
        let other = Format {
            channels: 2,
            ..format
        };
        assert!(!format.matches(&other));
        let other = other.into_media_type();
        // SAFETY: both are objects of our own.
        unsafe {
            assert_eq!(media_type.IsEqual(&other).unwrap(), 0);
            assert_ne!(media_type.IsEqual(&format.into_media_type()).unwrap(), 0);
            let wave = media_type.GetAudioFormat().read_unaligned();
            assert_eq!({ wave.nAvgBytesPerSec }, 44_100 * 24);
        }
    }

    #[test]
    fn impossible_formats_are_recognised() {
        for (sample_rate, channels) in [(48_000, 0), (48_000, 33), (100, 2), (768_000, 2)] {
            let format = Format {
                sample_rate,
                channels,
                channel_mask: 0,
            };
            assert_eq!(Format::of(&format.into_media_type()), None);
        }
    }
}
