// SPDX-License-Identifier: GPL-3.0-or-later
//! The connection between processes of one user: a Unix domain socket that only they can reach.
//!
//! Everything that depends on the kind of connection is here, so that another system only needs
//! another version of this file.

use std::{env, fs, io, os::unix::fs::DirBuilderExt, path::Path, path::PathBuf};

pub use std::os::unix::net::{UnixListener as Listener, UnixStream as Stream};

/// `$XDG_RUNTIME_DIR/koondsp/daemon.sock`, or `None` outside a user session.
#[must_use]
pub fn socket_path() -> Option<PathBuf> {
    env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("koondsp/daemon.sock"))
}

/// Whether somebody listens there.
#[must_use]
pub fn is_listening(path: &Path) -> bool {
    Stream::connect(path).is_ok()
}

/// Listens at a path, whose directory is created for this user alone. Replaces a socket left
/// behind by a process that is no longer running.
///
/// # Errors
/// Fails with [`io::ErrorKind::AddrInUse`] if another process listens there, or if the socket
/// cannot be created.
pub fn listen(path: &Path) -> io::Result<Listener> {
    if let Some(dir) = path.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    match Listener::bind(path) {
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
            if is_listening(path) {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "another instance is already running",
                ));
            }
            fs::remove_file(path)?;
            Listener::bind(path)
        }
        result => result,
    }
}
