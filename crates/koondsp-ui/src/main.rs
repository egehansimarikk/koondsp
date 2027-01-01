// SPDX-License-Identifier: GPL-3.0-or-later
//! Desktop interface of Kōon DSP.

// Without it, Windows opens a console next to the window.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
#[cfg(unix)]
mod autostart;
mod daemon;
#[cfg(unix)]
mod engine;
mod graphic;
#[cfg(unix)]
mod instance;
mod meter;
mod plot;
mod settings;
#[cfg(feature = "snapshot")]
mod snapshot;
mod theme;
mod tray;
mod update;
#[cfg(windows)]
mod windows;
mod workspace;

// Generated code is exempt from the lints of this workspace.
#[allow(unsafe_code, clippy::all)]
mod generated {
    slint::include_modules!();
}
use generated::*;
#[cfg(windows)]
use windows::autostart;

use std::{env, error::Error};
#[cfg(unix)]
use std::{
    os::unix::process::CommandExt,
    process::Command,
    sync::{Arc, mpsc},
    thread,
};

#[cfg(unix)]
use slint::ComponentHandle;

fn main() -> Result<(), Box<dyn Error>> {
    #[cfg(windows)]
    if let Some(code) = windows::run_task() {
        std::process::exit(code);
    }
    // Read now: once an update has replaced the file, the system reports another path.
    let program = env::current_exe()?;
    let mut args = env::args().skip(1);
    match args.next().as_deref() {
        None => {}
        Some("--version" | "-V") => {
            println!("koondsp-ui {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("--check-update") => {
            update::print_check(&program)?;
            return Ok(());
        }
        #[cfg(feature = "snapshot")]
        Some("--snapshots") => {
            let dir = args.next().ok_or("--snapshots needs a directory")?;
            return snapshot::write_all(dir.as_ref());
        }
        #[cfg(windows)]
        Some(windows::BACKGROUND) => return windows::run(program, true),
        Some(other) => return Err(format!("unknown argument \"{other}\"").into()),
    }

    #[cfg(windows)]
    return windows::run(program, false);
    #[cfg(unix)]
    run(program)
}

#[cfg(unix)]
fn run(program: std::path::PathBuf) -> Result<(), Box<dyn Error>> {
    let (commands, received) = async_channel::unbounded();
    if let Some(socket) = koondsp_ipc::socket_path() {
        match instance::claim(&socket.with_file_name("ui.sock"), commands.clone()) {
            Ok(instance::Instance::First) => {}
            Ok(instance::Instance::Second) => return Ok(()),
            Err(e) => eprintln!("koondsp-ui: cannot watch for other instances: {e}"),
        }
    }

    let settings = settings::Settings::load();
    let autostart = Arc::new(autostart::Autostart::default());
    let (ready, is_ready) = mpsc::channel::<()>();
    // Ends the engine, if it started one, at the end of this function.
    let engine = koondsp_ipc::socket_path().and_then(|socket| {
        let autostart = Arc::clone(&autostart);
        let program = autostart::daemon_path().ok()?;
        let is_needed = move || {
            // Ends as soon as the sender is gone. Starting before would race with the service.
            let _ = is_ready.recv();
            autostart.needs_child()
        };
        Some(engine::Engine::start(program, socket, is_needed))
    });
    let set_up = set_up_autostart(Arc::clone(&autostart), &settings, ready);

    let ui = AppWindow::new()?;
    // Must match the .desktop file, so that Wayland compositors can find the icon.
    // Only possible once the first component has selected a platform.
    slint::set_xdg_app_id("io.github.egehansimarikk.koondsp")?;
    let app = app::App::start(
        &ui,
        settings,
        Some(daemon::Link::start(daemon::listening_at(
            koondsp_ipc::socket_path(),
        ))),
    );
    app.attach_tray(tray::start(commands), received);
    let is_child = engine.as_ref().map(engine::Engine::status);
    app.attach_autostart(autostart, is_child, set_up);
    app.attach_updates(program.clone());
    ui.show()?;
    // Goes on while the window is hidden.
    slint::run_event_loop_until_quit()?;
    app.finish();
    if app.wants_restart() {
        // Ends an engine of ours, so that the new interface starts the new one.
        drop(engine);
        // Only returns if it fails.
        return Err(Command::new(program).exec().into());
    }
    Ok(())
}

/// Runs [`autostart::Autostart::set_up`] in the background. Drops `ready` once the engine may be
/// started.
#[cfg(unix)]
fn set_up_autostart(
    autostart: Arc<autostart::Autostart>,
    settings: &settings::Settings,
    ready: mpsc::Sender<()>,
) -> async_channel::Receiver<Result<Option<bool>, String>> {
    let configured = settings.autostart_configured;
    let portal_autostart = settings.portal_autostart;
    let (done, result) = async_channel::bounded(1);
    thread::spawn(move || {
        let is_running = koondsp_ipc::socket_path()
            .is_some_and(|socket| koondsp_ipc::transport::is_listening(&socket));
        // The portal may ask the user, and the engine need not wait for the answer.
        let ready = (!autostart.uses_portal()).then_some(ready);
        let outcome = autostart.set_up(configured, portal_autostart, is_running);
        drop(ready);
        // Nobody listens any more if the interface has ended already.
        let _ = done.send_blocking(outcome.map_err(|e| e.to_string()));
    });
    result
}
