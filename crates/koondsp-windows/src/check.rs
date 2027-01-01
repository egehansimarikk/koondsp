// SPDX-License-Identifier: GPL-3.0-or-later
//! Plays silence, to see whether a device still works and to make the audio service load its
//! effects.

use std::{
    thread,
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::ERROR_TIMEOUT,
        Media::Audio::{
            AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, IAudioClient, IAudioRenderClient,
        },
        System::Com::{CLSCTX_ALL, CoTaskMemFree},
    },
    core::Result,
};

use crate::devices::{self, Com};

/// In units of 100 ns
const BUFFER_DURATION: i64 = 2_000_000;
const TIMEOUT: Duration = Duration::from_secs(3);

/// Succeeds once the device has taken some of the silence.
pub fn play_silence(device: &str) -> Result<()> {
    let _com = Com::new()?;
    let device = devices::open(device)?;
    // SAFETY: valid objects, used in the order that their documentation demands.
    unsafe {
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        let format = client.GetMixFormat()?;
        let mode = AUDCLNT_SHAREMODE_SHARED;
        let result = client.Initialize(mode, 0, BUFFER_DURATION, 0, format, None);
        CoTaskMemFree(Some(format.cast()));
        result?;
        let frames = client.GetBufferSize()?;
        let renderer: IAudioRenderClient = client.GetService()?;
        renderer.GetBuffer(frames)?;
        renderer.ReleaseBuffer(frames, AUDCLNT_BUFFERFLAGS_SILENT.0.cast_unsigned())?;
        client.Start()?;
        let start = Instant::now();
        while client.GetCurrentPadding()? > frames / 2 {
            if start.elapsed() > TIMEOUT {
                return Err(ERROR_TIMEOUT.into());
            }
            thread::sleep(Duration::from_millis(10));
        }
        client.Stop()
    }
}
