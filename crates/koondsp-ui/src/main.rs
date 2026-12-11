// SPDX-License-Identifier: GPL-3.0-or-later
//! Desktop interface of Kōon DSP.

mod app;
mod daemon;
mod meter;
mod plot;
mod settings;
#[cfg(feature = "snapshot")]
mod snapshot;
mod theme;

// Generated code is exempt from the lints of this workspace.
#[allow(unsafe_code, clippy::all)]
mod generated {
    slint::include_modules!();
}
use generated::*;

use std::{env, error::Error};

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

    let ui = AppWindow::new()?;
    // Must match the .desktop file, so that Wayland compositors can find the icon.
    // Only possible once the first component has selected a platform.
    slint::set_xdg_app_id("io.github.egehansimarikk.koondsp")?;
    let _app = app::App::start(
        &ui,
        settings::Settings::load(),
        Some(daemon::Link::start(koondsp_ipc::socket_path())),
    );
    ui.run()?;
    Ok(())
}
