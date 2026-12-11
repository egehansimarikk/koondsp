// SPDX-License-Identifier: GPL-3.0-or-later
//! Renders every page in every theme to PNG files, without needing a display:
//!
//! `SLINT_BACKEND=headless-software koondsp-ui --snapshots DIRECTORY`

use std::{error::Error, fs::File, path::Path, rc::Rc, time::Duration};

use slint::{ComponentHandle, Global, Timer};

use crate::{
    AppWindow, Backend,
    app::App,
    settings::{Language, Settings},
    theme::Preset,
};

pub fn write_all(dir: &Path) -> Result<(), Box<dyn Error>> {
    std::fs::create_dir_all(dir)?;
    let ui = AppWindow::new()?;
    let settings = Settings {
        theme: Preset::default(),
        accent: None,
        language: Language::English,
    };
    let app = App::start(&ui, settings, None);
    app.load_demo();

    let dir = dir.to_owned();
    let weak = ui.as_weak();
    slint::spawn_local(async move {
        let result = shoot(&weak.unwrap(), &app, &dir).await;
        if let Err(e) = &result {
            eprintln!("koondsp-ui: snapshot failed: {e}");
        }
        let _ = slint::quit_event_loop();
    })?;
    ui.run()?;
    Ok(())
}

async fn shoot(ui: &AppWindow, app: &Rc<App>, dir: &Path) -> Result<(), Box<dyn Error>> {
    ui.window().set_size(slint::LogicalSize::new(1180.0, 800.0));
    settle().await;
    app.generate().await;

    let backend = Backend::get(ui);
    for (theme, name) in ["dark", "light", "midnight", "amoled", "amber"]
        .iter()
        .enumerate()
    {
        for (language, code) in ["en", "tr"].iter().enumerate() {
            backend.invoke_set_theme(theme as i32);
            backend.invoke_set_language(language as i32);
            for (page, page_name) in ["equalizer", "autoeq", "settings"].iter().enumerate() {
                ui.set_page(page as i32);
                backend.invoke_select_band(if page == 0 { 3 } else { -1 });
                settle().await;
                let file = dir.join(format!("{page_name}-{name}-{code}.png"));
                let image = ui.window().take_snapshot()?;
                let mut encoder =
                    png::Encoder::new(File::create(file)?, image.width(), image.height());
                encoder.set_color(png::ColorType::Rgba);
                encoder.write_header()?.write_image_data(image.as_bytes())?;
            }
        }
    }
    Ok(())
}

/// Gives layout and animations time to finish.
async fn settle() {
    let (done, wait) = async_channel::bounded(1);
    Timer::single_shot(Duration::from_millis(400), move || {
        let _ = done.try_send(());
    });
    let _ = wait.recv().await;
}
