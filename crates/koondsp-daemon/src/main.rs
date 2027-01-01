// SPDX-License-Identifier: GPL-3.0-or-later
//! Kōon DSP background service. Only Linux has one; see [`service`].

#[cfg(unix)]
mod audio;
#[cfg(unix)]
mod server;
#[cfg(unix)]
mod service;

#[cfg(unix)]
fn main() -> std::process::ExitCode {
    service::main()
}

#[cfg(not(unix))]
fn main() -> std::process::ExitCode {
    eprintln!("koondsp-daemon: not needed on this system; start the application instead");
    std::process::ExitCode::FAILURE
}
