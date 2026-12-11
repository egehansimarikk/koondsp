// SPDX-License-Identifier: GPL-3.0-or-later
//! Desktop interface of Kōon DSP.

mod app;
mod autostart;
mod daemon;
mod engine;
mod graphic;
mod instance;
mod meter;
mod plot;
mod settings;
#[cfg(feature = "snapshot")]
mod snapshot;
mod theme;
mod tray;

// Generated code is exempt from the lints of this workspace.
#[allow(unsafe_code, clippy::all)]
mod generated {
    slint::include_modules!();
}
use generated::*;

use std::{env, error::Error, sync::Arc};

use slint::ComponentHandle;

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = env::args().skip(1);
    match args.next().as_deref() {
        None => {}
        Some("--version" | "-V") => {
            println!("koondsp-ui {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        #[cfg(feature = "snapshot")]
        Some("--snapshots") => {
            let dir = args.next().ok_or("--snapshots needs a directory")?;
            return snapshot::write_all(dir.as_ref());
        }
        Some(other) => return Err(format!("unknown argument \"{other}\"").into()),
    }

    let (commands, received) = async_channel::unbounded();
    if let Some(socket) = koondsp_ipc::socket_path() {
        match instance::claim(&socket.with_file_name("ui.sock"), commands.clone()) {
            Ok(instance::Instance::First) => {}
            Ok(instance::Instance::Second) => return Ok(()),
            Err(e) => eprintln!("koondsp-ui: cannot watch for other instances: {e}"),
        }
    }

    let autostart = Arc::new(autostart::Autostart::default());
    // Ends the engine, if it started one, at the end of this function.
    let engine = koondsp_ipc::socket_path().and_then(|socket| {
        let autostart = Arc::clone(&autostart);
        let program = autostart::daemon_path().ok()?;
        let is_needed = move || autostart.needs_child();
        Some(engine::Engine::start(program, socket, is_needed))
    });

    let ui = AppWindow::new()?;
    // Must match the .desktop file, so that Wayland compositors can find the icon.
    // Only possible once the first component has selected a platform.
    slint::set_xdg_app_id("io.github.egehansimarikk.koondsp")?;
    let app = app::App::start(
        &ui,
        settings::Settings::load(),
        Some(daemon::Link::start(koondsp_ipc::socket_path())),
    );
    app.attach_tray(tray::start(commands), received);
    app.attach_autostart(autostart, engine.as_ref().map(engine::Engine::status));
    ui.show()?;
    // Goes on while the window is hidden.
    slint::run_event_loop_until_quit()?;
    Ok(())
}
