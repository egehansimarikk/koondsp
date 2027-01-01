// SPDX-License-Identifier: GPL-3.0-or-later
//! The application on Windows. There is no daemon: the audio service loads the engine, which goes
//! on with the last sound while this program does not run.

pub mod autostart;
mod local;
mod setup;

use std::{env, error::Error, path::PathBuf, sync::Arc, thread};

use koondsp_windows::{instance, setup as system};
use slint::ComponentHandle;

use crate::{AppWindow, app::App, daemon::Link, settings::Settings, tray};

/// Argument that leaves the window hidden at first.
pub const BACKGROUND: &str = "--background";

/// Changes the settings of Windows if this is the program that [`setup`] has started as
/// administrator, and returns its exit code.
pub fn run_task() -> Option<i32> {
    let mut arguments = env::args_os().skip(1);
    if arguments.next()? != system::ARGUMENT {
        return None;
    }
    const USAGE: i32 = 2;
    Some(system::Task::parse(arguments).map_or(USAGE, |task| system::run(&task).code()))
}

pub fn run(program: PathBuf, is_background: bool) -> Result<(), Box<dyn Error>> {
    let (commands, received) = async_channel::unbounded();
    let waking = commands.clone();
    let wake = move || waking.send_blocking(tray::Command::ShowWindow).is_ok();
    match instance::claim(instance::NAME, wake) {
        Ok(instance::Instance::First) => {}
        Ok(instance::Instance::Second) => return Ok(()),
        Err(e) => eprintln!("koondsp-ui: cannot watch for other instances: {e}"),
    }

    let settings = Settings::load();
    let autostart = Arc::new(autostart::Autostart::default());
    let (done, set_up) = async_channel::bounded(1);
    let (shared, configured) = (Arc::clone(&autostart), settings.autostart_configured);
    thread::spawn(move || {
        let outcome = shared.set_up(configured).map_err(|e| e.to_string());
        // Nobody listens any more if the interface has ended already.
        let _ = done.send_blocking(outcome);
    });

    let session = local::Shared::default();
    let ui = AppWindow::new()?;
    let app = App::start(&ui, settings, Some(Link::start(session.connect())));
    app.attach_tray(tray::start(commands), received);
    app.attach_autostart(autostart, None, set_up);
    app.attach_updates(program.clone());
    setup::Setup::start(&ui, &app, program);
    if is_background {
        app.start_hidden();
    } else {
        ui.show()?;
    }
    // Goes on while the window is hidden.
    slint::run_event_loop_until_quit()?;
    app.finish();
    session.save();
    Ok(())
}
