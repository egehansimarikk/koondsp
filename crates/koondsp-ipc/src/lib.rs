// SPDX-License-Identifier: GPL-3.0-or-later
//! Protocol between `koondsp-daemon` and its clients.
//!
//! Messages are single lines of JSON over a Unix domain socket. A client sends one [`Request`]
//! and receives exactly one [`Response`], and may repeat that on the same connection.

use std::{
    env,
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    time::Duration,
};

use koondsp_core::Preset;
pub use koondsp_core::studio::OutputKind;
pub use koondsp_liveprog::{Error as ScriptError, Metadata as ScriptMetadata};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

/// Longest accepted message. Protects both sides from a peer that never sends a newline.
const MAX_MESSAGE_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    /// Cheap enough to be sent many times per second. Answered with [`Response::Live`].
    Poll,
    /// This and all following requests are answered with [`Response::State`] or an error.
    GetState,
    /// Turns processing on or bypasses it.
    SetEnabled {
        enabled: bool,
    },
    /// Whether a change of the output loads the profile assigned to it. While off, all devices
    /// share one sound, and the assignments are kept.
    SetAutoSwitch {
        enabled: bool,
    },
    /// Plays the original at the loudness of the processed sound, to compare the two. Ends when
    /// the client that asked for it disconnects.
    SetCompare {
        enabled: bool,
    },
    /// Turns the calibration of the built-in speakers on or off for the output in use. This is
    /// remembered for that output only. All others go on deciding by themselves. Has no effect on
    /// hardware without a calibration; see [`State::calibration`].
    SetCalibration {
        enabled: bool,
    },
    /// Changes the sound without saving it to a profile.
    SetPreset {
        preset: Preset,
    },
    /// Uses a profile for the current device if that has its own, otherwise for all devices
    /// without one. Here and in [`Request::AssignProfile`], the id of a factory preset is a valid
    /// name as well; see [`koondsp_core::factory`].
    SelectProfile {
        name: String,
    },
    /// Saves a preset as a profile and selects it. Fails if the name is taken, unless `replace`.
    SaveProfile {
        name: String,
        preset: Preset,
        replace: bool,
    },
    RenameProfile {
        from: String,
        to: String,
    },
    DeleteProfile {
        name: String,
    },
    /// Loads the profile whenever the device becomes the output. `None` removes the assignment.
    AssignProfile {
        device: String,
        profile: Option<String>,
    },
    /// Copies a WAV file into the collection of impulse responses and turns the convolver on with
    /// it. The path must be absolute.
    ImportImpulse {
        path: String,
    },
    DeleteImpulse {
        name: String,
    },
    /// Copies a script into the collection and turns it on with its default values. The path must
    /// be absolute. Mistakes in the script are reported in [`State::script`].
    ImportScript {
        path: String,
    },
    DeleteScript {
        name: String,
    },
    /// Reads the script in use again, because its file has changed. It then starts over.
    ReloadScript,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Live {
        /// Changes whenever [`State`] does.
        revision: u64,
        meters: Meters,
        #[serde(default)]
        health: Health,
    },
    State {
        state: Box<State>,
    },
    Error {
        kind: ErrorKind,
        message: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    InvalidName,
    NameTaken,
    NotFound,
    /// The file is not a WAV file that the convolver can use.
    InvalidImpulse,
    /// The file is not a script at all.
    InvalidScript,
    /// Anything else; the message has details.
    Other,
}

/// Highest amplitudes since the previous poll, left and right. 1.0 is full scale.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Meters {
    pub input: [f32; 2],
    pub output: [f32; 2],
    /// Gain in dB that makes the original as loud as the processed sound.
    #[serde(default)]
    pub match_gain_db: f32,
}

/// How the engine is doing. All zero until it has processed something.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Health {
    pub sample_rate: u32,
    /// Frames that PipeWire hands over at a time, its quantum.
    pub quantum: u32,
    /// Share of each cycle that the engine needs, where 1.0 is all of it.
    pub load: f32,
    /// Buffers that were dropped or not ready in time since the service started.
    pub dropouts: u32,
    /// Whether sound is playing right now.
    pub is_active: bool,
}

/// Whether the daemon is connected to PipeWire.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioStatus {
    #[default]
    Unavailable,
    Running,
}

/// Everything a client needs to show.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct State {
    pub revision: u64,
    pub version: String,
    pub audio: AudioStatus,
    pub enabled: bool,
    /// See [`Request::SetAutoSwitch`]. Services older than 0.1.2 always switch.
    #[serde(default = "switches_by_itself")]
    pub auto_switch: bool,
    /// See [`Request::SetCompare`].
    #[serde(default)]
    pub compare: bool,
    pub preset: Preset,
    /// Profile the preset came from.
    pub profile: Option<String>,
    /// Whether the preset differs from what the profile contains.
    pub modified: bool,
    /// Those that the user has saved. Factory presets are not listed.
    pub profiles: Vec<String>,
    pub devices: Vec<Device>,
    /// Names of all impulse responses in the collection.
    #[serde(default)]
    pub impulses: Vec<String>,
    /// The one the preset refers to, unless it cannot be read.
    #[serde(default)]
    pub impulse: Option<Impulse>,
    /// Names of the scripts in the collection. Built-in ones are not listed; see
    /// [`koondsp_liveprog::builtin`].
    #[serde(default)]
    pub scripts: Vec<String>,
    /// The one the preset refers to.
    #[serde(default)]
    pub script: Option<Script>,
    /// What the output in use is. Decides which values of a sound mode apply.
    #[serde(default)]
    pub output_kind: OutputKind,
    /// Missing on hardware without a calibration, without an output, and from services older than
    /// 0.1.2.
    #[serde(default)]
    pub calibration: Option<Calibration>,
}

/// Correction of the built-in speakers, for the output in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Calibration {
    pub enabled: bool,
    /// Whether the output is the speakers it was made for, and not another one of this computer. If the user has not
    /// decided otherwise, it is on exactly then.
    pub is_suitable: bool,
}

const fn switches_by_itself() -> bool {
    true
}

/// What is known about the script in use.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Script {
    /// Missing if the script could not be compiled.
    pub metadata: Option<ScriptMetadata>,
    /// Why the script does not play, if it should.
    pub error: Option<ScriptError>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Impulse {
    /// 1 for mono, 2 for stereo, 4 for true stereo.
    pub channels: usize,
    /// Of the file. The response is converted if the sound card runs at another rate.
    pub sample_rate: u32,
    pub seconds: f64,
    /// Whether it is too long to be used entirely.
    pub is_shortened: bool,
}

/// An output that is connected now or has a profile assigned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Device {
    /// Stable across restarts and reconnections.
    pub id: String,
    /// Name to show to the user.
    pub label: String,
    pub connected: bool,
    /// Whether the sound currently goes here.
    pub active: bool,
    pub profile: Option<String>,
}

/// `$XDG_RUNTIME_DIR/koondsp/daemon.sock`, or `None` outside a user session.
#[must_use]
pub fn socket_path() -> Option<PathBuf> {
    env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("koondsp/daemon.sock"))
}

/// Reads one message. Returns `Ok(None)` when the peer has closed the connection.
///
/// # Errors
/// Fails on I/O errors, oversized messages and malformed JSON.
pub fn read_message<T: DeserializeOwned>(reader: &mut impl BufRead) -> io::Result<Option<T>> {
    let mut line = Vec::new();
    reader
        .take(MAX_MESSAGE_BYTES)
        .read_until(b'\n', &mut line)?;
    if line.is_empty() {
        return Ok(None);
    }
    if line.last() != Some(&b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "message is truncated or too long",
        ));
    }
    Ok(Some(serde_json::from_slice(&line)?))
}

/// # Errors
/// Fails if the message cannot be written.
pub fn write_message<T: Serialize>(writer: &mut impl Write, message: &T) -> io::Result<()> {
    let mut line = serde_json::to_vec(message)?;
    line.push(b'\n');
    writer.write_all(&line)
}

/// Blocking connection to the daemon.
#[derive(Debug)]
pub struct Client {
    stream: BufReader<UnixStream>,
}

impl Client {
    /// # Errors
    /// Fails if the daemon is not listening at `path`.
    pub fn connect(path: &Path) -> io::Result<Self> {
        let stream = UnixStream::connect(path)?;
        let timeout = Some(Duration::from_secs(2));
        stream.set_read_timeout(timeout)?;
        stream.set_write_timeout(timeout)?;
        Ok(Self {
            stream: BufReader::new(stream),
        })
    }

    /// Sends a request and waits for its response, which may be [`Response::Error`].
    ///
    /// # Errors
    /// Fails if the connection breaks. It must not be reused then.
    pub fn request(&mut self, request: &Request) -> io::Result<Response> {
        write_message(self.stream.get_mut(), request)?;
        match read_message(&mut self.stream)? {
            Some(response) => Ok(response),
            None => Err(io::ErrorKind::UnexpectedEof.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use koondsp_core::{Filter, FilterKind};

    #[test]
    fn messages_round_trip() {
        let request = Request::SaveProfile {
            name: "Kulaklık".into(),
            // These numbers have no short decimal form and must survive nevertheless.
            preset: Preset {
                preamp_db: -std::f64::consts::PI,
                filters: vec![Filter::new(
                    FilterKind::LowShelf,
                    105.0 / 7.0,
                    0.1 + 0.2,
                    0.7,
                )],
                ..Preset::default()
            },
            replace: true,
        };
        let mut wire = Vec::new();
        write_message(&mut wire, &request).unwrap();
        write_message(&mut wire, &Request::Poll).unwrap();

        let mut reader = wire.as_slice();
        assert_eq!(read_message(&mut reader).unwrap(), Some(request));
        assert_eq!(read_message(&mut reader).unwrap(), Some(Request::Poll));
        assert_eq!(read_message::<Request>(&mut reader).unwrap(), None);
    }

    #[test]
    fn broken_input_is_an_error() {
        for input in [
            "{\"type\":\"poll\"}",
            "nonsense\n",
            "{\"type\":\"reboot\"}\n",
        ] {
            assert!(read_message::<Request>(&mut input.as_bytes()).is_err());
        }
        let endless = vec![b' '; MAX_MESSAGE_BYTES as usize + 1];
        assert!(read_message::<Request>(&mut endless.as_slice()).is_err());
    }
}
