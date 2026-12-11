// SPDX-License-Identifier: GPL-3.0-or-later
//! Kōon DSP background service.
//!
//! Currently this owns the DSP settings and profiles and serves them over a Unix socket. The
//! PipeWire audio backend is not part of it yet, and [`AudioStatus::Unavailable`] tells clients.

mod server;
mod store;

use std::{env, path::PathBuf, process::ExitCode};

use store::Store;

fn main() -> ExitCode {
    match env::args().nth(1).as_deref() {
        None => {}
        Some("--version" | "-V") => {
            println!("koondsp-daemon {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Some(other) => {
            eprintln!("koondsp-daemon: unknown argument \"{other}\"");
            eprintln!("usage: koondsp-daemon [--version]");
            return ExitCode::from(2);
        }
    }

    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("koondsp-daemon: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let socket = koondsp_ipc::socket_path().ok_or("XDG_RUNTIME_DIR is not set")?;
    let config = config_dir().ok_or("neither XDG_CONFIG_HOME nor HOME is set")?;
    let store = Store::open(config)?;
    let listener = server::bind(&socket)?;
    eprintln!("koondsp-daemon: listening on {}", socket.display());
    eprintln!("koondsp-daemon: no audio backend in this version, system audio is not processed");
    server::serve(&listener, store);
    Ok(())
}

fn config_dir() -> Option<PathBuf> {
    env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| env::home_dir().map(|home| home.join(".config")))
        .map(|dir| dir.join("koondsp"))
}
