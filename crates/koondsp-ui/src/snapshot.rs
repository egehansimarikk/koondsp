// SPDX-License-Identifier: GPL-3.0-or-later
//! Renders every page in every theme to PNG files, without needing a display:
//!
//! `SLINT_BACKEND=headless-software koondsp-ui --snapshots DIRECTORY`

use std::{error::Error, fs::File, path::Path, rc::Rc, time::Duration};

use koondsp_core::{Preset as Sound, factory, graphic::Layout, reverb, studio};
use koondsp_ipc::{
    AudioStatus, Calibration, Device, Health, Impulse, Meters, OutputKind, Script, State,
};
use koondsp_liveprog::{Program, builtin};
use slint::{
    ComponentHandle, Global, LogicalPosition, Timer,
    platform::{PointerEventButton, WindowEvent},
};

use crate::{
    AppWindow, Backend, Dialog, SetupDevice,
    app::App,
    daemon::Event,
    settings::{Language, Settings},
    theme::Preset,
    tray::Command,
};

const SCRIPT: &str = "builtin/hadamVerb";
/// Name and index of each page, and whether the parametric one shows AutoEQ.
const PAGES: [(&str, i32, bool); 11] = [
    ("overview", 0, false),
    ("equalizer", 1, false),
    ("autoeq", 1, true),
    ("graphic", 2, false),
    ("bass", 3, false),
    ("stage", 4, false),
    ("reverb", 5, false),
    ("convolver", 6, false),
    ("liveprog", 7, false),
    ("studio", 8, false),
    ("settings", 9, false),
];

pub fn write_all(dir: &Path) -> Result<(), Box<dyn Error>> {
    std::fs::create_dir_all(dir)?;
    let ui = AppWindow::new()?;
    let settings = Settings {
        theme: Preset::default(),
        accent: None,
        language: Language::English,
        close_to_tray: true,
        ..Settings::default()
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
    show_example(app);

    let backend = Backend::get(ui);
    backend.set_autostart(true);
    backend.set_autostart_ready(true);
    for (theme, name) in ["dark", "light", "midnight", "amoled", "amber"]
        .iter()
        .enumerate()
    {
        for (language, code) in ["en", "tr"].iter().enumerate() {
            backend.invoke_set_theme(theme as i32);
            backend.invoke_set_language(language as i32);
            for (page_name, page, show_autoeq) in PAGES {
                ui.set_page(page);
                ui.set_show_autoeq(show_autoeq);
                let has_selection = page_name == "equalizer";
                backend.invoke_select_band(if has_selection { 3 } else { -1 });
                settle().await;
                save(ui, &dir.join(format!("{page_name}-{name}-{code}.png")))?;
            }
            ui.set_page(0);
            for (dialog, dialog_name) in [
                (Dialog::Rename, "rename"),
                (Dialog::Delete, "delete"),
                (Dialog::DeleteImpulse, "delete-impulse"),
                (Dialog::DeleteScript, "delete-script"),
            ] {
                backend.set_dialog(dialog);
                settle().await;
                save(ui, &dir.join(format!("{dialog_name}-{name}-{code}.png")))?;
                backend.set_dialog(Dialog::None);
                settle().await;
            }
        }
    }

    // The smallest window, in the language with the longer words.
    ui.window().set_size(slint::LogicalSize::new(1020.0, 684.0));
    backend.invoke_set_theme(0);
    backend.invoke_set_graphic_enabled(true);
    for (name, page, show_autoeq) in PAGES {
        ui.set_page(page);
        ui.set_show_autoeq(show_autoeq);
        settle().await;
        save(ui, &dir.join(format!("{name}-small.png")))?;
    }

    // As on Windows.
    for (language, code) in ["en", "tr"].iter().enumerate() {
        backend.invoke_set_language(language as i32);
        show_windows(&backend);
        for (name, page) in [("windows", 9), ("windows-overview", 0)] {
            ui.set_page(page);
            backend.set_daemon_has_audio(page != 0);
            settle().await;
            save(ui, &dir.join(format!("{name}-{code}.png")))?;
        }
        for (dialog, name) in [
            (Dialog::AllowUnsigned, "allow-unsigned"),
            (Dialog::ReplaceEffect, "replace-effect"),
        ] {
            backend.set_dialog(dialog);
            settle().await;
            save(ui, &dir.join(format!("{name}-{code}.png")))?;
            backend.set_dialog(Dialog::None);
        }
    }
    backend.set_on_windows(false);

    // A script with a mistake.
    ui.set_page(7);
    show_broken_script(app);
    settle().await;
    save(ui, &dir.join("liveprog-problem.png"))?;

    // A factory preset with changes, and the list of all profiles.
    for (language, code) in ["en", "tr"].iter().enumerate() {
        backend.invoke_set_language(language as i32);
        show_factory_preset(app);
        let pages = PAGES.into_iter();
        for (name, page, show_autoeq) in pages.filter(|p| matches!(p.1, 0 | 1 | 8) && !p.2) {
            ui.set_page(page);
            ui.set_show_autoeq(show_autoeq);
            settle().await;
            save(ui, &dir.join(format!("{name}-factory-{code}.png")))?;
        }
        click(ui, LogicalPosition::new(300.0, 108.0));
        settle().await;
        save(ui, &dir.join(format!("profiles-{code}.png")))?;
        click(ui, LogicalPosition::new(600.0, 20.0));
    }
    Ok(())
}

fn save(ui: &AppWindow, file: &Path) -> Result<(), Box<dyn Error>> {
    let image = ui.window().take_snapshot()?;
    let mut encoder = png::Encoder::new(File::create(file)?, image.width(), image.height());
    encoder.set_color(png::ColorType::Rgba);
    encoder.write_header()?.write_image_data(image.as_bytes())?;
    Ok(())
}

fn click(ui: &AppWindow, position: LogicalPosition) {
    let button = PointerEventButton::Left;
    for event in [
        WindowEvent::PointerMoved { position },
        WindowEvent::PointerPressed { position, button },
        WindowEvent::PointerReleased { position, button },
    ] {
        ui.window().dispatch_event(event);
    }
}

fn show_windows(backend: &Backend<'_>) {
    let device = |label: &str, active, attached, disabled, rate| SetupDevice {
        label: label.into(),
        active,
        attached,
        disabled,
        rate,
    };
    let devices = [
        device("Speakers (Realtek(R) Audio)", true, true, false, 48.0),
        device("USB DAC", false, true, true, 0.0),
        device("Wireless headphones", false, false, false, 0.0),
    ];
    backend.set_on_windows(true);
    backend.set_setup_devices(devices.as_slice().into());
    backend.set_setup_can_uninstall(true);
}

fn show_factory_preset(app: &App) {
    let factory = &factory::presets()[1];
    let state = State {
        profile: Some(factory.id.clone()),
        preset: factory.preset.clone(),
        // As on any other computer
        calibration: None,
        ..example(app)
    };
    app.handle_daemon_event(Event::State {
        state: Box::new(state),
        handled: 0,
    });
}

fn show_broken_script(app: &App) {
    let mut state = example(app);
    state.script = Some(Script {
        metadata: None,
        error: Program::compile("@sample\nspl0 = fft(0, 1024);").err(),
    });
    app.handle_daemon_event(Event::State {
        state: Box::new(state),
        handled: 0,
    });
}

/// Stands in for a daemon.
fn show_example(app: &App) {
    app.handle_command(Command::TrayAvailable(true));
    app.handle_daemon_event(Event::State {
        state: Box::new(example(app)),
        handled: 0,
    });
    let meters = Meters {
        input: [0.35, 0.3],
        output: [0.22, 0.19],
        match_gain_db: -4.2,
    };
    let health = Health {
        sample_rate: 48_000,
        quantum: 1024,
        load: 0.021,
        dropouts: 0,
        is_active: true,
    };
    app.handle_daemon_event(Event::Meters(meters, health));
}

fn example(app: &App) -> State {
    let device = |label: &str, connected, active, profile: Option<&str>| Device {
        id: label.into(),
        label: label.into(),
        connected,
        active,
        profile: profile.map(Into::into),
    };
    State {
        revision: 1,
        version: env!("CARGO_PKG_VERSION").into(),
        audio: AudioStatus::Running,
        enabled: true,
        auto_switch: true,
        compare: false,
        preset: with_effects(app.preset()),
        profile: Some("Studio IEM".into()),
        modified: true,
        profiles: ["Laptop", "Studio IEM", "Wireless"].map(Into::into).into(),
        devices: vec![
            device("USB DAC", true, true, Some("Studio IEM")),
            device("Speakers", true, false, None),
            device("Wireless headphones", false, false, Some("Wireless")),
        ],
        impulses: vec!["Concert hall".into(), "Studio room".into()],
        impulse: Some(Impulse {
            channels: 4,
            sample_rate: 48_000,
            seconds: 1.84,
            is_shortened: false,
        }),
        scripts: vec!["gainControl".into(), "swapChannels".into()],
        script: builtin::find(SCRIPT).map(|script| Script {
            metadata: Program::compile(script.source)
                .ok()
                .map(|program| program.metadata().clone()),
            error: None,
        }),
        output_kind: OutputKind::Headphone,
        calibration: Some(Calibration {
            enabled: false,
            is_suitable: false,
        }),
    }
}

/// Turns effects on, without changing the predicted response under AutoEQ.
fn with_effects(mut sound: Sound) -> Sound {
    let effects = &mut sound.effects;
    effects.graphic.layout = Layout::ThirdOctave;
    let gain = |i: i32| (4.0 * (f64::from(i) / 5.0).cos() * 10.0).round() / 10.0;
    effects.graphic.gains = (0..31).map(gain).collect();
    effects.bass.gain_db = 4.5;
    effects.crossfeed.enabled = true;
    effects.convolver.enabled = true;
    effects.convolver.impulse = Some("Studio room".into());
    effects.convolver.gain_db = -2.0;
    effects.stereo.enabled = true;
    effects.stereo.width = 1.2;
    effects.reverb = reverb::Settings {
        enabled: true,
        ..reverb::Settings::PRESETS[3]
    };
    effects.compressor.enabled = true;
    effects.studio = studio::Settings::new("Music");
    effects.ddc.name = "DT 770 Pro".into();
    effects.ddc.sections_48000 = vec![[1.0, 0.0, 0.0, 0.0, 0.0]; 22];
    effects.liveprog.enabled = true;
    effects.liveprog.script = Some(SCRIPT.into());
    effects.liveprog.values = [("mix".to_owned(), 30.0)].into();
    sound
}

/// Gives layout and animations time to finish.
async fn settle() {
    let (done, wait) = async_channel::bounded(1);
    Timer::single_shot(Duration::from_millis(400), move || {
        let _ = done.try_send(());
    });
    let _ = wait.recv().await;
}
