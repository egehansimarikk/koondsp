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
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use koondsp_ipc::{ErrorKind, Request, Response, read_message, write_message};

use crate::{lock, session::Session, store::StoreError};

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
pub fn serve(listener: &UnixListener, session: &Arc<Mutex<Session>>) {
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let session = Arc::clone(session);
                thread::spawn(move || {
                    if let Err(e) = handle_client(stream, &session) {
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

fn handle_client(stream: UnixStream, session: &Mutex<Session>) -> io::Result<()> {
    let mut is_comparing = false;
    let result = converse(stream, session, &mut is_comparing);
    // Nobody would know why the sound stays unprocessed.
    if is_comparing {
        let _ = lock(session).respond(Request::SetCompare { enabled: false });
    }
    result
}

/// Answers requests until the client goes away. `is_comparing` follows what it has asked for.
fn converse(
    stream: UnixStream,
    session: &Mutex<Session>,
    is_comparing: &mut bool,
) -> io::Result<()> {
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    loop {
        match read_message(&mut reader) {
            Ok(Some(request)) => {
                if let Request::SetCompare { enabled } = request {
                    *is_comparing = enabled;
                }
                let response = lock(session)
                    .respond(request)
                    .unwrap_or_else(|e| error_response(&e));
                write_message(&mut writer, &response)?;
            }
            Ok(None) => return Ok(()),
            Err(e) => {
                let response = Response::Error {
                    kind: ErrorKind::Other,
                    message: e.to_string(),
                };
                // Best effort: the client may already be gone.
                let _ = write_message(&mut writer, &response);
                return Err(e);
            }
        }
    }
}

fn error_response(error: &StoreError) -> Response {
    Response::Error {
        kind: match error {
            StoreError::InvalidName(_) => ErrorKind::InvalidName,
            StoreError::NameTaken(_) => ErrorKind::NameTaken,
            StoreError::NotFound(_) => ErrorKind::NotFound,
            StoreError::Impulse(_) => ErrorKind::InvalidImpulse,
            StoreError::NoScript => ErrorKind::InvalidScript,
            _ => ErrorKind::Other,
        },
        message: error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use koondsp_core::Preset;
    use koondsp_ipc::{Client, Request};

    #[test]
    fn clients_can_talk_to_the_server() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("run/daemon.sock");
        let (store, persistent) = Store::open(dir.path().join("config")).unwrap();
        let session = Arc::new(Mutex::new(Session::new(store, persistent)));
        let listener = bind(&socket).unwrap();
        assert!(bind(&socket).is_err(), "second instance must be refused");
        thread::spawn(move || serve(&listener, &session));

        let mut a = Client::connect(&socket).unwrap();
        let mut b = Client::connect(&socket).unwrap();
        let preset = Preset {
            preamp_db: -2.0,
            filters: vec![],
            ..Preset::default()
        };
        let set = Request::SetPreset {
            preset: preset.clone(),
        };
        let Response::State { state } = a.request(&set).unwrap() else {
            panic!("no state");
        };
        assert_eq!(state.preset, preset);
        assert_eq!(
            b.request(&Request::GetState).unwrap(),
            Response::State { state }
        );
        // An error response must leave the connection usable.
        let missing = Request::SelectProfile {
            name: "missing".into(),
        };
        assert!(matches!(
            b.request(&missing).unwrap(),
            Response::Error {
                kind: ErrorKind::NotFound,
                ..
            }
        ));
        assert!(matches!(
            b.request(&Request::Poll).unwrap(),
            Response::Live { .. }
        ));
    }

    #[test]
    fn a_comparison_ends_with_the_client_that_asked_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let (store, persistent) = Store::open(dir.path().join("config")).unwrap();
        let session = Arc::new(Mutex::new(Session::new(store, persistent)));
        let listener = bind(&socket).unwrap();
        thread::spawn(move || serve(&listener, &session));

        let compare = |client: &mut Client| match client.request(&Request::GetState).unwrap() {
            Response::State { state } => state.compare,
            other => panic!("{other:?}"),
        };
        let mut watching = Client::connect(&socket).unwrap();
        let mut asking = Client::connect(&socket).unwrap();
        asking
            .request(&Request::SetCompare { enabled: true })
            .unwrap();
        assert!(compare(&mut watching));
        drop(asking);
        let start = std::time::Instant::now();
        while compare(&mut watching) {
            assert!(start.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(10));
        }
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
