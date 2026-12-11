// SPDX-License-Identifier: GPL-3.0-or-later
//! Keeps the daemon in step with the interface from a background thread.

use std::{io, path::PathBuf, sync::mpsc, thread, time::Duration};

use koondsp_ipc::{AudioStatus, Client, DspState, Request, Response};

/// How often the connection is checked while nothing else happens.
const POLL_INTERVAL: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Connected {
        version: String,
        has_audio: bool,
    },
    Disconnected,
    /// Settings the daemon already had when it was first reached.
    State(DspState),
}

/// Handle to the background thread. Dropping it lets the thread finish.
pub struct Link {
    updates: mpsc::Sender<DspState>,
}

impl Link {
    /// Starts the thread and returns the receiver for its events. The daemon is expected, sooner
    /// or later, to listen at `socket`.
    pub fn start(socket: Option<PathBuf>) -> (Self, async_channel::Receiver<Event>) {
        let (updates, update_receiver) = mpsc::channel();
        let (event_sender, events) = async_channel::unbounded();
        thread::spawn(move || run(socket.as_ref(), &update_receiver, &event_sender));
        (Self { updates }, events)
    }

    /// Queues new settings. If they change faster than they can be sent, only the last ones are.
    pub fn send(&self, state: DspState) {
        // The thread ends only together with the application.
        let _ = self.updates.send(state);
    }
}

fn run(
    socket: Option<&PathBuf>,
    updates: &mpsc::Receiver<DspState>,
    events: &async_channel::Sender<Event>,
) {
    let mut client: Option<Client> = None;
    let mut unsent: Option<DspState> = None;
    // Once the user has changed something, the interface is authoritative.
    let mut adopt_daemon_state = true;

    loop {
        let was_connected = client.is_some();
        match synchronise(socket, &mut client, &mut unsent, adopt_daemon_state) {
            Ok(new_events) => {
                for event in new_events {
                    adopt_daemon_state &= !matches!(event, Event::State(_));
                    if events.send_blocking(event).is_err() {
                        return;
                    }
                }
            }
            Err(_) => {
                client = None;
                if was_connected && events.send_blocking(Event::Disconnected).is_err() {
                    return;
                }
            }
        }

        match updates.recv_timeout(POLL_INTERVAL) {
            Ok(state) => {
                adopt_daemon_state = false;
                unsent = Some(updates.try_iter().last().unwrap_or(state));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Connects if necessary, checks that the daemon responds and delivers unsent settings.
fn synchronise(
    socket: Option<&PathBuf>,
    client: &mut Option<Client>,
    unsent: &mut Option<DspState>,
    adopt_daemon_state: bool,
) -> io::Result<Vec<Event>> {
    let mut events = Vec::new();
    let connection = match client {
        Some(connection) => connection,
        None => {
            let path = socket.ok_or(io::ErrorKind::NotFound)?;
            let mut connection = Client::connect(path)?;
            if let Response::Status { version, audio } = connection.request(&Request::Status)? {
                events.push(Event::Connected {
                    version,
                    has_audio: audio == AudioStatus::Running,
                });
            }
            if adopt_daemon_state
                && let Response::State { state } = connection.request(&Request::GetState)?
            {
                events.push(Event::State(state));
            }
            client.insert(connection)
        }
    };
    match unsent {
        Some(state) => {
            connection.request(&Request::SetState {
                state: state.clone(),
            })?;
            *unsent = None;
        }
        None => {
            connection.request(&Request::Status)?;
        }
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use koondsp_core::Preset;
    use koondsp_ipc::{read_message, write_message};
    use std::{io::BufReader, os::unix::net::UnixListener};

    #[test]
    fn adopts_the_daemons_state_then_sends_changes_and_notices_its_end() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let stored = DspState {
            enabled: false,
            preset: Preset::default(),
        };
        let reply = stored.clone();
        // Serves one client until it has sent new settings, then goes away.
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            loop {
                let response = match read_message(&mut reader).unwrap().unwrap() {
                    Request::Status => Response::Status {
                        version: "9".into(),
                        audio: AudioStatus::Running,
                    },
                    Request::GetState => Response::State {
                        state: reply.clone(),
                    },
                    Request::SetState { state } => {
                        write_message(&mut stream, &Response::Done).unwrap();
                        return state;
                    }
                    other => panic!("unexpected {other:?}"),
                };
                write_message(&mut stream, &response).unwrap();
            }
        });

        let (link, events) = Link::start(Some(socket));
        let connected = Event::Connected {
            version: "9".into(),
            has_audio: true,
        };
        assert_eq!(events.recv_blocking(), Ok(connected));
        assert_eq!(events.recv_blocking(), Ok(Event::State(stored)));
        let changed = DspState::default();
        link.send(changed.clone());
        assert_eq!(server.join().unwrap(), changed);
        assert_eq!(events.recv_blocking(), Ok(Event::Disconnected));
    }
}
