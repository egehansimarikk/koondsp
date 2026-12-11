// SPDX-License-Identifier: GPL-3.0-or-later
//! Serves the IPC protocol, one thread per client.

use std::{
    fs,
    io::{self, BufReader},
    os::unix::{
        fs::DirBuilderExt,
        net::{UnixListener, UnixStream},
    },
    path::Path,
    sync::{Arc, Mutex, PoisonError},
    thread,
    time::Duration,
};

use koondsp_ipc::{AudioStatus, Request, Response, read_message, write_message};

use crate::store::{Store, StoreError};

/// Binds the socket, replacing one left behind by a daemon that is no longer running.
pub fn bind(path: &Path) -> io::Result<UnixListener> {
    if let Some(dir) = path.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    match UnixListener::bind(path) {
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
            if UnixStream::connect(path).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "another instance is already running",
                ));
            }
            fs::remove_file(path)?;
            UnixListener::bind(path)
        }
        result => result,
    }
}

/// Accepts clients until the process ends.
pub fn serve(listener: &UnixListener, store: Store) {
    let store = Arc::new(Mutex::new(store));
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let store = Arc::clone(&store);
                thread::spawn(move || {
                    if let Err(e) = handle_client(stream, &store) {
                        eprintln!("koondsp-daemon: client error: {e}");
                    }
                });
            }
            Err(e) => {
                eprintln!("koondsp-daemon: cannot accept client: {e}");
                // Typically out of file descriptors. Do not spin until some are free again.
                thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

fn handle_client(stream: UnixStream, store: &Mutex<Store>) -> io::Result<()> {
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    loop {
        match read_message(&mut reader) {
            Ok(Some(request)) => {
                // Every store operation leaves valid data behind, even if a thread panicked.
                let mut store = store.lock().unwrap_or_else(PoisonError::into_inner);
                let response = respond(request, &mut store).unwrap_or_else(|e| Response::Error {
                    message: e.to_string(),
                });
                drop(store);
                write_message(&mut writer, &response)?;
            }
            Ok(None) => return Ok(()),
            Err(e) => {
                let message = e.to_string();
                // Best effort: the client may already be gone.
                let _ = write_message(&mut writer, &Response::Error { message });
                return Err(e);
            }
        }
    }
}

fn respond(request: Request, store: &mut Store) -> Result<Response, StoreError> {
    Ok(match request {
        Request::Status => Response::Status {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            audio: AudioStatus::Unavailable,
        },
        Request::GetState => Response::State {
            state: store.state().clone(),
        },
        Request::SetState { state } => {
            store.set_state(state)?;
            Response::Done
        }
        Request::ListProfiles => Response::Profiles {
            names: store.profiles()?,
        },
        Request::LoadProfile { name } => Response::Profile {
            preset: store.load_profile(&name)?,
        },
        Request::SaveProfile { name, preset } => {
            store.save_profile(&name, &preset)?;
            Response::Done
        }
        Request::DeleteProfile { name } => {
            store.delete_profile(&name)?;
            Response::Done
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use koondsp_core::Preset;
    use koondsp_ipc::{Client, DspState};

    #[test]
    fn clients_can_talk_to_the_server() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("run/daemon.sock");
        let store = Store::open(dir.path().join("config")).unwrap();
        let listener = bind(&socket).unwrap();
        assert!(bind(&socket).is_err(), "second instance must be refused");
        thread::spawn(move || serve(&listener, store));

        let mut a = Client::connect(&socket).unwrap();
        let mut b = Client::connect(&socket).unwrap();
        assert!(matches!(
            a.request(&Request::Status).unwrap(),
            Response::Status {
                audio: AudioStatus::Unavailable,
                ..
            }
        ));
        let state = DspState {
            enabled: false,
            preset: Preset {
                preamp_db: -2.0,
                filters: vec![],
            },
        };
        a.request(&Request::SetState {
            state: state.clone(),
        })
        .unwrap();
        assert_eq!(
            b.request(&Request::GetState).unwrap(),
            Response::State { state }
        );
        // An error response must leave the connection usable.
        let missing = Request::LoadProfile {
            name: "missing".into(),
        };
        assert!(b.request(&missing).is_err());
        assert_eq!(
            b.request(&Request::ListProfiles).unwrap(),
            Response::Profiles { names: vec![] }
        );
    }

    #[test]
    fn a_stale_socket_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        drop(bind(&socket).unwrap());
        assert!(socket.exists());
        assert!(bind(&socket).is_ok());
    }
}
