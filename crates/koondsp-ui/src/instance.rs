// SPDX-License-Identifier: GPL-3.0-or-later
//! Makes sure that there is only one interface per session.
//!
//! When its window is hidden in the tray, starting the application again must bring that window
//! back instead of opening a second one. A socket tells the running instance to do so.

use std::{io, path::Path, thread};

use koondsp_ipc::transport;

use crate::tray::Command;

#[derive(Debug, PartialEq, Eq)]
pub enum Instance {
    First,
    /// Another one is running and was asked to show its window.
    Second,
}

/// Registers this process, or wakes the one that is already there. Connecting is all it takes.
///
/// # Errors
/// Fails if the socket cannot be created.
pub fn claim(socket: &Path, commands: async_channel::Sender<Command>) -> io::Result<Instance> {
    let listener = match transport::listen(socket) {
        Ok(listener) => listener,
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => return Ok(Instance::Second),
        Err(e) => return Err(e),
    };
    thread::spawn(move || {
        for connection in listener.incoming() {
            if connection.is_err() || commands.send_blocking(Command::ShowWindow).is_err() {
                return;
            }
        }
    });
    Ok(Instance::First)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_instance_wakes_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("koondsp/ui.sock");
        let (sender, commands) = async_channel::unbounded();
        assert_eq!(claim(&socket, sender.clone()).unwrap(), Instance::First);
        assert!(commands.is_empty());
        assert_eq!(claim(&socket, sender).unwrap(), Instance::Second);
        assert_eq!(commands.recv_blocking().unwrap(), Command::ShowWindow);
    }

    #[test]
    fn a_stale_socket_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("ui.sock");
        drop(transport::listen(&socket).unwrap());
        let (sender, _commands) = async_channel::unbounded();
        assert_eq!(claim(&socket, sender).unwrap(), Instance::First);
    }
}
