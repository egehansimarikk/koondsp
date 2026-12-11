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
use serde::{Deserialize, Serialize, de::DeserializeOwned};

/// Longest accepted message. Protects both sides from a peer that never sends a newline.
const MAX_MESSAGE_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Status,
    GetState,
    SetState { state: DspState },
    ListProfiles,
    LoadProfile { name: String },
    SaveProfile { name: String, preset: Preset },
    DeleteProfile { name: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Done,
    Status { version: String, audio: AudioStatus },
    State { state: DspState },
    Profiles { names: Vec<String> },
    Profile { preset: Preset },
    Error { message: String },
}

/// Whether system audio is passing through the DSP chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioStatus {
    /// This build of the daemon stores settings but has no audio backend.
    Unavailable,
    Running,
}

/// What the DSP chain should currently do.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DspState {
    pub enabled: bool,
    pub preset: Preset,
}

impl Default for DspState {
    fn default() -> Self {
        Self {
            enabled: true,
            preset: Preset::default(),
        }
    }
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

    /// Sends a request and waits for its response. [`Response::Error`] becomes an `Err`.
    ///
    /// After an I/O error the connection must not be reused.
    ///
    /// # Errors
    /// Fails if the connection breaks or the daemon reports an error.
    pub fn request(&mut self, request: &Request) -> io::Result<Response> {
        write_message(self.stream.get_mut(), request)?;
        match read_message(&mut self.stream)? {
            Some(Response::Error { message }) => Err(io::Error::other(message)),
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
        let request = Request::SetState {
            state: DspState {
                enabled: false,
                preset: Preset {
                    preamp_db: -3.5,
                    filters: vec![Filter::new(FilterKind::LowShelf, 105.0, 3.5, 0.7)],
                },
            },
        };
        let mut wire = Vec::new();
        write_message(&mut wire, &request).unwrap();
        write_message(&mut wire, &Request::Status).unwrap();

        let mut reader = wire.as_slice();
        assert_eq!(read_message(&mut reader).unwrap(), Some(request));
        assert_eq!(read_message(&mut reader).unwrap(), Some(Request::Status));
        assert_eq!(read_message::<Request>(&mut reader).unwrap(), None);
    }

    #[test]
    fn broken_input_is_an_error() {
        for input in [
            "{\"type\":\"status\"}",
            "nonsense\n",
            "{\"type\":\"reboot\"}\n",
        ] {
            assert!(read_message::<Request>(&mut input.as_bytes()).is_err());
        }
        let endless = vec![b' '; MAX_MESSAGE_BYTES as usize + 1];
        assert!(read_message::<Request>(&mut endless.as_slice()).is_err());
    }
}
