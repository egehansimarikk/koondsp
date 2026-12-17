// SPDX-License-Identifier: GPL-3.0-or-later
//! Kōon DSP background service.
//!
//! Threads and what they do:
//!
//! * The main thread runs the PipeWire event loop and follows devices ([`audio`]).
//! * PipeWire's own real-time thread runs the DSP engine. It shares no lock with anything else.
//! * One thread accepts clients, and each client has a thread ([`server`]).
//! * One thread writes changed settings to disk with a short delay.
//! * One thread waits for termination signals.
//! * With `--attached`, one thread waits for the process that started this one to end.

mod audio;
mod health;
mod server;
mod session;
mod store;

use std::{
    env, io,
    path::{Path, PathBuf},
    process::{self, ExitCode},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    thread,
    time::Duration,
};

use session::Session;
use signal_hook::{
    consts::{SIGINT, SIGTERM},
    iterator::Signals,
};
use store::Store;

/// Dragging a slider changes the settings many times per second; the disk need not see that.
const SAVE_INTERVAL: Duration = Duration::from_millis(500);

fn main() -> ExitCode {
    let is_attached = match env::args().nth(1).as_deref() {
        None => false,
        Some("--attached") => true,
        Some("--version" | "-V") => {
            println!("koondsp-daemon {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Some(other) => {
            eprintln!("koondsp-daemon: unknown argument \"{other}\"");
            eprintln!("usage: koondsp-daemon [--attached | --version]");
            eprintln!("  --attached  end as soon as standard input is closed");
            return ExitCode::from(2);
        }
    };

    match run(is_attached) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("koondsp-daemon: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(is_attached: bool) -> Result<(), Box<dyn std::error::Error>> {
    let socket = koondsp_ipc::socket_path().ok_or("XDG_RUNTIME_DIR is not set")?;
    let config = config_dir().ok_or("neither XDG_CONFIG_HOME nor HOME is set")?;
    let (store, persistent) = Store::open(config)?;
    let session = Arc::new(Mutex::new(Session::new(store, persistent)));

    let listener = server::bind(&socket)?;
    eprintln!("koondsp-daemon: listening on {}", socket.display());
    let serving = Arc::clone(&session);
    thread::spawn(move || server::serve(&listener, &serving));

    let saving = Arc::clone(&session);
    thread::spawn(move || {
        loop {
            thread::sleep(SAVE_INTERVAL);
            save(&saving);
        }
    });

    let mut signals = Signals::new([SIGTERM, SIGINT])?;
    let terminating = (Arc::clone(&session), socket.clone());
    thread::spawn(move || {
        if signals.forever().next().is_some() {
            terminate(&terminating.0, &terminating.1);
        }
    });
    if is_attached {
        // The other end closes in every case, even if the interface crashes.
        let terminating = Arc::clone(&session);
        thread::spawn(move || {
            let _ = io::copy(&mut io::stdin(), &mut io::sink());
            terminate(&terminating, &socket);
        });
    }

    audio::run(&session)
}

fn terminate(session: &Mutex<Session>, socket: &Path) -> ! {
    save(session);
    let _ = std::fs::remove_file(socket);
    process::exit(0)
}

fn save(session: &Mutex<Session>) {
    if let Err(e) = lock(session).save() {
        eprintln!("koondsp-daemon: cannot save settings: {e}");
    }
}

/// Locks the session. Its data stays valid even if another thread panicked while holding it.
fn lock(session: &Mutex<Session>) -> MutexGuard<'_, Session> {
    session.lock().unwrap_or_else(PoisonError::into_inner)
}

fn config_dir() -> Option<PathBuf> {
    env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| env::home_dir().map(|home| home.join(".config")))
        .map(|dir| dir.join("koondsp"))
}
