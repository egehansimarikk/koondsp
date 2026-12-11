// SPDX-License-Identifier: GPL-3.0-or-later
//! Connects the user interface with the equalizer model, the solver and the daemon.

use std::{
    cell::RefCell,
    fs, io,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc,
    },
};

use koondsp_autoeq::{Alignment, Curve, Options, Target, aligned, deviation, solve};
use koondsp_core::{
    DEFAULT_SAMPLE_RATE, Effects, Filter, FilterKind, Preset, bass, crossfeed,
    eqapo::{self, ParseError},
    factory,
    graphic::{Layout, MAX_GAIN_DB},
    import,
    response::{POINTS_PER_OCTAVE, auto_preamp_db, chain_response_db, log_grid, standard_grid},
};
use koondsp_ipc::{AudioStatus, ErrorKind, Request, State};
use slint::{
    CloseRequestResponse, ComponentHandle, Global, Model as _, ModelRc, SharedString, VecModel,
    Weak,
};

use crate::{
    AppWindow, Backend, Band, Device, Dialog, GraphicBand, Impulse, Notice, Readout, Theme, Tick,
    TrayTexts,
    autostart::Autostart,
    daemon::{Event, Link},
    graphic::{self, Drag, Mode},
    meter::Meter,
    plot::Axes,
    settings::{Language, Settings},
    theme::{Accent, Preset as ThemePreset},
    tray::{self, Command},
};

const FS: f64 = DEFAULT_SAMPLE_RATE;
const MAX_BANDS: usize = 20;
const MAX_FILTER_GAIN: f64 = 24.0;
const FREQ_RANGE: (f64, f64) = (20.0, 20_000.0);
const Q_RANGE: (f64, f64) = (0.1, 20.0);
/// Distance from a node within which a press grabs it, in logical pixels.
const GRAB_RADIUS: f64 = 18.0;
/// Larger files cannot be presets or frequency responses.
const MAX_FILE_SIZE: u64 = 16 * 1024 * 1024;
/// `1/n` octave for each entry of the smoothing selector; 0 means off.
const SMOOTHING: [f64; 4] = [0.0, 12.0, 6.0, 3.0];
const ALIGNMENTS: [Alignment; 2] = [Alignment::Frequency(1000.0), Alignment::Band(100.0, 1000.0)];

struct Named {
    name: String,
    curve: Curve,
}

/// Curves on the standard grid, aligned to 0 dB at the reference.
struct Comparison {
    measured: Vec<f64>,
    target: Vec<f64>,
}

struct Model {
    enabled: bool,
    filters: Vec<Filter>,
    /// Used only while `auto_preamp` is off.
    manual_preamp: f64,
    auto_preamp: bool,
    effects: Effects,
    selected: Option<usize>,

    graphic_mode: Mode,
    graphic_selected: usize,
    /// Size of the area with the sliders.
    graphic_size: (f64, f64),
    graphic_drag: Option<Drag>,

    measurement: Option<Named>,
    custom_target: Option<Named>,
    /// Index into [`Target::ALL`]; one past the end is the custom target.
    target: usize,
    options: Options,
    solving: bool,

    grid: Vec<f64>,
    comparison: Option<Comparison>,
    eq: Vec<f64>,
    axes: Axes,
    dragging: bool,
    hover_x: f64,
    settings: Settings,

    /// What the daemon reported last.
    daemon: State,
    /// Profile to load if the user agrees to lose the current settings.
    wanted_profile: Option<String>,
    input_meter: Meter,
    output_meter: Meter,

    is_visible: bool,
    /// Whether a hidden window could be brought back from the tray.
    has_tray: bool,
}

impl Model {
    fn new(settings: Settings) -> Self {
        Self {
            enabled: true,
            filters: flat_bands(),
            manual_preamp: 0.0,
            auto_preamp: true,
            effects: Effects::default(),
            selected: None,
            graphic_mode: Mode::default(),
            graphic_selected: 5,
            graphic_size: (0.0, 0.0),
            graphic_drag: None,
            measurement: None,
            custom_target: None,
            target: 0,
            options: Options::default(),
            solving: false,
            grid: standard_grid(),
            comparison: None,
            eq: Vec::new(),
            axes: Axes::default(),
            dragging: false,
            hover_x: 0.0,
            settings,
            daemon: State::default(),
            wanted_profile: None,
            input_meter: Meter::default(),
            output_meter: Meter::default(),
            is_visible: true,
            has_tray: false,
        }
    }

    /// Filters of both equalizers, as far as they are in use.
    fn equalizer_filters(&self) -> Vec<Filter> {
        self.with_preamp(0.0).equalizer_filters()
    }

    /// The same together with the bass boost at its full effect.
    fn all_filters(&self) -> Vec<Filter> {
        let mut filters = self.equalizer_filters();
        let bass = Some(self.effects.bass).filter(|b| b.enabled);
        filters.extend(bass.map(|b| b.filter()));
        filters
    }

    fn preamp(&self) -> f64 {
        if self.auto_preamp {
            auto_preamp_db(&self.equalizer_filters(), FS)
        } else {
            self.manual_preamp
        }
    }

    fn preset(&self) -> Preset {
        self.with_preamp(self.preamp())
    }

    fn with_preamp(&self, preamp_db: f64) -> Preset {
        Preset {
            preamp_db,
            filters: self.filters.clone(),
            effects: self.effects.clone(),
        }
    }

    /// Replaces preamp and parametric filters. Recognises a preamp that was calculated for them.
    fn apply_equalizer(&mut self, preamp_db: f64, filters: Vec<Filter>) {
        self.auto_preamp = (preamp_db - auto_preamp_db(&filters, FS)).abs() < 0.02;
        self.manual_preamp = preamp_db;
        self.filters = filters;
        self.selected = None;
    }

    /// Replaces everything.
    fn apply_preset(&mut self, preset: Preset) {
        let expected = auto_preamp_db(&preset.equalizer_filters(), FS);
        self.apply_equalizer(preset.preamp_db, preset.filters);
        self.auto_preamp = (preset.preamp_db - expected).abs() < 0.02;
        self.effects = preset.effects;
        self.graphic_drag = None;
        self.limit_graphic_selection();
    }

    /// Takes over what the daemon plays. Returns whether anything changed.
    fn adopt(&mut self, preset: Preset) -> bool {
        if preset == self.preset() {
            return false;
        }
        if preset == Preset::default() {
            // Nothing was ever set. Show bands to start with instead of an empty graph.
            if self.is_flat() {
                return false;
            }
            self.reset_equalizer();
            self.effects = Effects::default();
            self.limit_graphic_selection();
        } else {
            self.apply_preset(preset);
        }
        true
    }

    fn is_flat(&self) -> bool {
        self.filters == flat_bands() && self.effects.is_default()
    }

    fn reset_equalizer(&mut self) {
        self.apply_equalizer(0.0, flat_bands());
    }

    fn set_graphic_layout(&mut self, layout: Layout) {
        let previous = self.effects.graphic.layout.frequencies();
        let freq = previous[self.graphic_selected.min(previous.len() - 1)];
        self.effects.graphic.set_layout(layout);
        let next = layout.frequencies().partition_point(|f| *f < freq);
        self.graphic_selected = next;
        self.graphic_drag = None;
        self.limit_graphic_selection();
    }

    fn limit_graphic_selection(&mut self) {
        let count = self.effects.graphic.layout.frequencies().len();
        self.graphic_selected = self.graphic_selected.min(count - 1);
    }

    fn graphic_axes(&self) -> Axes {
        let (width, height) = self.graphic_size;
        graphic::axes(self.effects.graphic.layout, width, height)
    }

    /// Band and gain at a position among the sliders.
    fn graphic_position(&self, x: f32, y: f32) -> (usize, f64) {
        let axes = self.graphic_axes();
        let band = graphic::band_at(self.effects.graphic.layout, &axes, x.into());
        (band, axes.db_at(y.into()))
    }

    /// Whether the settings exist nowhere else.
    fn has_unsaved_work(&self) -> bool {
        match self.daemon.profile {
            Some(_) => self.daemon.modified,
            None => self.preset() != Preset::default() && !self.is_flat(),
        }
    }

    /// Profiles as the interface lists them: the user's own, then the factory presets by id.
    fn profiles(&self) -> Vec<String> {
        let factory = factory::presets().iter().map(|f| f.id.clone());
        self.daemon
            .profiles
            .iter()
            .cloned()
            .chain(factory)
            .collect()
    }

    fn profile_name<'a>(&self, profile: &'a str) -> &'a str {
        match factory::find(profile) {
            Some(factory) => factory.name(self.settings.language.code()),
            None => profile,
        }
    }

    /// The profile in use, if it belongs to the user.
    fn own_profile(&self) -> Option<&String> {
        self.daemon
            .profile
            .as_ref()
            .filter(|p| !factory::is_factory(p))
    }

    /// Name for a copy of the factory preset in use that is neither taken nor invalid.
    fn suggested_name(&self) -> String {
        let profile = self.daemon.profile.as_ref();
        let Some(factory) = profile.and_then(|p| factory::find(p)) else {
            return String::new();
        };
        let name = factory
            .name(self.settings.language.code())
            .replace('/', "-");
        let mut candidate = name.clone();
        let mut number = 2;
        while self.daemon.profiles.contains(&candidate) {
            candidate = format!("{name} ({number})");
            number += 1;
        }
        candidate
    }

    fn active_device(&self) -> Option<&koondsp_ipc::Device> {
        self.daemon.devices.iter().find(|d| d.active)
    }

    fn target_curve(&self) -> Curve {
        match (Target::ALL.get(self.target), &self.custom_target) {
            (Some(target), _) => target.curve(),
            (None, Some(custom)) => custom.curve.clone(),
            (None, None) => Target::ALL[0].curve(),
        }
    }

    fn update_comparison(&mut self) {
        let target = self.target_curve();
        self.comparison = self.measurement.as_ref().map(|m| Comparison {
            measured: aligned(&m.curve, self.options.alignment, &self.grid),
            target: aligned(&target, self.options.alignment, &self.grid),
        });
    }

    fn predicted(&self) -> Option<Vec<f64>> {
        self.comparison.as_ref().map(|c| {
            c.measured
                .iter()
                .zip(&self.eq)
                .map(|(m, e)| m + e)
                .collect()
        })
    }

    /// Node position of a band. Filters without gain sit on the 0 dB line.
    fn node(&self, f: &Filter) -> (f64, f64) {
        let gain = if f.kind.uses_gain() { f.gain_db } else { 0.0 };
        (self.axes.x(f.freq), self.axes.y(gain))
    }

    fn selected_filter(&mut self) -> Option<&mut Filter> {
        self.selected.and_then(|i| self.filters.get_mut(i))
    }
}

/// Ten octave-spaced bands without effect, as a starting point.
fn flat_bands() -> Vec<Filter> {
    let flat = factory::find(factory::FLAT).expect("the flat preset always exists");
    flat.preset.filters.clone()
}

pub struct App {
    ui: Weak<AppWindow>,
    model: RefCell<Model>,
    bands: Rc<VecModel<Band>>,
    graphic_bands: Rc<VecModel<GraphicBand>>,
    link: Option<Link>,
    tray: RefCell<Option<Tray>>,
    /// Whether the engine will end together with the interface.
    engine_is_child: RefCell<Option<Arc<AtomicBool>>>,
}

struct Tray {
    states: mpsc::Sender<tray::State>,
    /// What it shows now.
    shown: tray::State,
}

impl App {
    /// Wires up all callbacks. `link` is `None` when the application runs without a daemon.
    pub fn start(
        ui: &AppWindow,
        settings: Settings,
        link: Option<(Link, async_channel::Receiver<Event>)>,
    ) -> Rc<Self> {
        let (link, events) = link.unzip();
        let app = Rc::new(Self {
            ui: ui.as_weak(),
            model: RefCell::new(Model::new(settings)),
            bands: Rc::default(),
            graphic_bands: Rc::default(),
            link,
            tray: RefCell::default(),
            engine_is_child: RefCell::default(),
        });

        let backend = Backend::get(ui);
        backend.set_bands(ModelRc::from(app.bands.clone()));
        backend.set_graphic_bands(ModelRc::from(app.graphic_bands.clone()));
        backend.set_version(env!("CARGO_PKG_VERSION").into());
        let accents: Vec<_> = Accent::PRESETS.iter().map(|a| a.color()).collect();
        backend.set_accent_presets(accents.as_slice().into());

        app.connect_equalizer(&backend);
        app.connect_graphic(&backend);
        app.connect_effects(&backend);
        app.connect_profiles(&backend);
        app.connect_plot(&backend);
        app.connect_autoeq(&backend);
        app.connect_settings(&backend);
        app.apply_settings();
        app.refresh_targets();
        app.refresh();

        if let Some(events) = events {
            let app = Rc::clone(&app);
            spawn(async move {
                while let Ok(event) = events.recv().await {
                    app.handle_daemon_event(event);
                }
            });
        }
        app
    }

    /// Takes part in the life of the window and shows an icon in the system tray. `commands`
    /// receives what the user does there.
    pub fn attach_tray(
        self: &Rc<Self>,
        states: mpsc::Sender<tray::State>,
        commands: async_channel::Receiver<Command>,
    ) {
        *self.tray.borrow_mut() = Some(Tray {
            states,
            shown: tray::State::default(),
        });
        self.refresh_tray();
        if let Some(ui) = self.ui.upgrade() {
            let app = Rc::clone(self);
            ui.window().on_close_requested(move || app.close_window());
        }
        let app = Rc::clone(self);
        spawn(async move {
            while let Ok(command) = commands.recv().await {
                app.handle_command(command);
            }
        });
    }

    /// Lets the user choose whether the engine starts on login. `is_child` tells whether it will
    /// end together with the interface.
    pub fn attach_autostart(
        self: &Rc<Self>,
        autostart: Arc<Autostart>,
        is_child: Option<Arc<AtomicBool>>,
    ) {
        *self.engine_is_child.borrow_mut() = is_child;
        let Some(ui) = self.ui.upgrade() else { return };
        let app = Rc::clone(self);
        let shared = Arc::clone(&autostart);
        Backend::get(&ui).on_set_autostart(move |enabled| {
            let app = Rc::clone(&app);
            let autostart = Arc::clone(&shared);
            spawn(async move { app.set_autostart(autostart, enabled).await });
        });
        let app = Rc::clone(self);
        spawn(async move {
            let enabled = blocking::unblock(move || autostart.is_enabled()).await;
            app.show_autostart(enabled.unwrap_or(app.model.borrow().settings.portal_autostart));
        });
    }

    async fn set_autostart(&self, autostart: Arc<Autostart>, enabled: bool) {
        let Some(ui) = self.ui.upgrade() else { return };
        let backend = Backend::get(&ui);
        // Nothing else can be chosen until this is done.
        backend.set_autostart(enabled);
        backend.set_autostart_ready(false);
        // An engine that runs without the service would be in its way.
        let start_now = !backend.get_daemon_connected();
        let (result, actual) = blocking::unblock(move || {
            let result = autostart.set(enabled, start_now);
            (result, autostart.is_enabled())
        })
        .await;
        let before = self.model.borrow().settings.portal_autostart;
        let enabled = match result {
            Ok(enabled) => enabled,
            Err(e) => {
                eprintln!("koondsp-ui: cannot change autostart: {e}");
                self.notify(Notice::AutostartFailed, &e.to_string(), 0);
                actual.unwrap_or(before)
            }
        };
        if actual.is_none() && enabled != before {
            let mut m = self.model.borrow_mut();
            m.settings.portal_autostart = enabled;
            m.settings.save();
        }
        self.show_autostart(enabled);
    }

    fn show_autostart(&self, enabled: bool) {
        let Some(ui) = self.ui.upgrade() else { return };
        let backend = Backend::get(&ui);
        backend.set_autostart(enabled);
        backend.set_autostart_ready(true);
    }

    fn close_window(&self) -> CloseRequestResponse {
        let keeps_running = {
            let m = self.model.borrow();
            m.settings.close_to_tray && m.has_tray
        };
        if keeps_running {
            self.set_visible(false);
        } else {
            quit();
        }
        CloseRequestResponse::HideWindow
    }

    pub fn handle_command(&self, command: Command) {
        let Some(ui) = self.ui.upgrade() else { return };
        match command {
            Command::ShowWindow => {
                // Wayland has no other way to raise a window that is behind others.
                if self.model.borrow().is_visible {
                    report(ui.hide());
                }
                report(ui.show());
                self.set_visible(true);
            }
            Command::ToggleWindow => {
                let is_visible = self.model.borrow().is_visible;
                report(if is_visible { ui.hide() } else { ui.show() });
                self.set_visible(!is_visible);
            }
            Command::SetEnabled(enabled) => self.set_enabled(enabled),
            Command::SelectProfile(name) => {
                self.select_profile(&name);
                // Nobody would see the question otherwise.
                let is_visible = self.model.borrow().is_visible;
                if Backend::get(&ui).get_dialog() != Dialog::None && !is_visible {
                    self.handle_command(Command::ShowWindow);
                }
            }
            Command::Quit => quit(),
            Command::TrayAvailable(is_available) => {
                self.model.borrow_mut().has_tray = is_available;
                Backend::get(&ui).set_tray_available(is_available);
            }
        }
    }

    fn set_visible(&self, is_visible: bool) {
        self.model.borrow_mut().is_visible = is_visible;
        if let Some(link) = &self.link {
            link.set_hidden(!is_visible);
        }
        self.refresh_tray();
    }

    /// Passes on what the tray shows, if it has changed.
    fn refresh_tray(&self) {
        let (Some(ui), Some(tray)) = (self.ui.upgrade(), &mut *self.tray.borrow_mut()) else {
            return;
        };
        let texts = TrayTexts::get(&ui);
        let m = self.model.borrow();
        let state = tray::State {
            is_window_visible: m.is_visible,
            is_connected: m.daemon.revision > 0,
            enabled: m.enabled,
            profiles: m.daemon.profiles.clone(),
            factory: factory::presets()
                .iter()
                .map(|f| tray::FactoryEntry {
                    id: f.id.clone(),
                    name: m.profile_name(&f.id).into(),
                })
                .collect(),
            profile: m.daemon.profile.clone(),
            texts: tray::Texts {
                show: texts.get_show().into(),
                hide: texts.get_hide().into(),
                enabled: texts.get_enabled().into(),
                bypassed: texts.get_bypassed().into(),
                profile: texts.get_profile().into(),
                factory: texts.get_factory().into(),
                quit: texts.get_quit().into(),
            },
        };
        if state != tray.shown {
            tray.shown = state.clone();
            // Fails if there is no tray, in which case nobody needs to know.
            let _ = tray.states.send(state);
        }
    }

    fn set_enabled(&self, enabled: bool) {
        self.model.borrow_mut().enabled = enabled;
        self.send(Request::SetEnabled { enabled });
        self.refresh();
        self.refresh_tray();
    }

    fn connect_equalizer(self: &Rc<Self>, backend: &Backend<'_>) {
        let app = Rc::clone(self);
        backend.on_set_dsp_enabled(move |enabled| app.set_enabled(enabled));
        let app = Rc::clone(self);
        backend.on_select_band(move |i| {
            {
                let mut m = app.model.borrow_mut();
                m.selected = usize::try_from(i).ok().filter(|i| *i < m.filters.len());
            }
            app.refresh();
        });
        let app = Rc::clone(self);
        backend.on_add_band(move || app.add_band());
        let remove = self.edit(|m, ()| {
            if let Some(i) = m.selected.filter(|i| *i < m.filters.len()) {
                m.filters.remove(i);
                m.selected = m.filters.len().checked_sub(1).map(|last| i.min(last));
            }
        });
        backend.on_remove_band(move || remove(()));
        let reset = self.edit(|m, ()| m.reset_equalizer());
        backend.on_reset_bands(move || reset(()));

        backend.on_set_band_enabled(self.edit_band(|f, on| f.enabled = on));
        backend.on_set_band_kind(self.edit_band(|f, kind: i32| {
            if let Some(&kind) = usize::try_from(kind)
                .ok()
                .and_then(|i| FilterKind::ALL.get(i))
            {
                f.kind = kind;
            }
        }));
        backend.on_set_band_freq(self.edit_band(|f, v| f.freq = limit(v, FREQ_RANGE)));
        backend.on_set_band_gain(
            self.edit_band(|f, v| f.gain_db = limit(v, (-MAX_FILTER_GAIN, MAX_FILTER_GAIN))),
        );
        backend.on_set_band_q(self.edit_band(|f, v| f.q = limit(v, Q_RANGE)));

        backend.on_set_preamp(self.edit(|m, v| m.manual_preamp = limit(v, (-30.0, 12.0))));
        backend.on_set_auto_preamp(self.edit(|m, on| {
            m.manual_preamp = m.preamp();
            m.auto_preamp = on;
        }));

        let app = Rc::clone(self);
        backend.on_import_preset(move || {
            let app = Rc::clone(&app);
            spawn(async move {
                if let Some(path) =
                    pick_file("AutoEQ, Equalizer APO", &["txt", "json", "csv"]).await
                {
                    app.import_preset(&path).await;
                }
            });
        });
        let app = Rc::clone(self);
        backend.on_export_preset(move || {
            let app = Rc::clone(&app);
            spawn(async move { app.export_preset().await });
        });
    }

    fn connect_graphic(self: &Rc<Self>, backend: &Backend<'_>) {
        backend.on_set_graphic_enabled(self.edit(|m, on| m.effects.graphic.enabled = on));
        backend.on_set_graphic_layout(self.edit(|m, i: i32| {
            if let Some(&layout) = entry(&Layout::ALL, i) {
                m.set_graphic_layout(layout);
            }
        }));
        let app = Rc::clone(self);
        backend.on_set_graphic_mode(move |i| {
            if let Some(&mode) = entry(&Mode::ALL, i) {
                app.model.borrow_mut().graphic_mode = mode;
            }
            app.refresh();
        });
        let app = Rc::clone(self);
        backend.on_select_graphic_band(move |i| {
            {
                let mut m = app.model.borrow_mut();
                m.graphic_selected = usize::try_from(i).unwrap_or(0);
                m.limit_graphic_selection();
            }
            app.refresh();
        });
        let set_gain = self.edit(|m, (band, gain): (usize, f64)| {
            let graphic = &mut m.effects.graphic;
            // Drawing needs a movement; a typed number means just that band.
            let mode = match m.graphic_mode {
                Mode::Draw => Mode::Single,
                mode => mode,
            };
            let mut drag = Drag::new(mode, graphic.layout, &graphic.gains, band, gain);
            drag.move_to(band, gain, &mut graphic.gains);
            m.graphic_selected = band;
        });
        let app = Rc::clone(self);
        backend.on_set_graphic_gain(move |i, gain| {
            let layout = app.model.borrow().effects.graphic.layout;
            let band = usize::try_from(i).ok();
            if let Some(band) = band.filter(|b| *b < layout.frequencies().len()) {
                set_gain((band, limit(gain, (-MAX_GAIN_DB, MAX_GAIN_DB))));
            }
        });
        let reset = self.edit(|m, ()| {
            m.effects.graphic.gains.clear();
            m.graphic_drag = None;
        });
        backend.on_reset_graphic(move || reset(()));

        let app = Rc::clone(self);
        backend.on_graphic_resized(move |width, height| {
            app.model.borrow_mut().graphic_size = (width.into(), height.into());
            app.refresh();
        });
        let press = self.edit(|m, (x, y)| {
            let (band, gain) = m.graphic_position(x, y);
            let graphic = &mut m.effects.graphic;
            let drag = Drag::new(m.graphic_mode, graphic.layout, &graphic.gains, band, gain);
            let drag = m.graphic_drag.insert(drag);
            drag.move_to(band, gain, &mut graphic.gains);
            m.graphic_selected = drag.band();
        });
        backend.on_graphic_pressed(move |x, y| press((x, y)));
        let app = Rc::clone(self);
        backend.on_graphic_dragged(move |x, y| {
            {
                let m = &mut *app.model.borrow_mut();
                let (band, gain) = m.graphic_position(x, y);
                let Some(drag) = &mut m.graphic_drag else {
                    return;
                };
                drag.move_to(band, gain, &mut m.effects.graphic.gains);
                m.graphic_selected = drag.band();
            }
            app.commit();
        });
        let app = Rc::clone(self);
        backend.on_graphic_released(move || app.model.borrow_mut().graphic_drag = None);
    }

    fn connect_effects(self: &Rc<Self>, backend: &Backend<'_>) {
        backend.on_set_bass_enabled(self.edit(|m, on| m.effects.bass.enabled = on));
        backend
            .on_set_bass_freq(self.edit(|m, v| m.effects.bass.freq = limit(v, bass::FREQ_RANGE)));
        backend.on_set_bass_gain(
            self.edit(|m, v| m.effects.bass.gain_db = limit(v, bass::GAIN_RANGE)),
        );
        backend.on_set_bass_q(self.edit(|m, v| m.effects.bass.q = limit(v, bass::Q_RANGE)));

        backend.on_set_stereo_enabled(self.edit(|m, on| m.effects.stereo.enabled = on));
        backend.on_set_stereo_width(
            self.edit(|m, v| m.effects.stereo.width = limit(v, (0.0, 200.0)) / 100.0),
        );

        backend.on_set_crossfeed_enabled(self.edit(|m, on| m.effects.crossfeed.enabled = on));
        backend.on_set_crossfeed_preset(self.edit(|m, i: i32| {
            if let Some(preset) = entry(&crossfeed::Settings::PRESETS, i) {
                // Choosing one means wanting to hear it.
                m.effects.crossfeed = crossfeed::Settings {
                    enabled: true,
                    ..*preset
                };
            }
        }));
        backend.on_set_crossfeed_freq(
            self.edit(|m, v| m.effects.crossfeed.freq = limit(v, crossfeed::FREQ_RANGE)),
        );
        backend.on_set_crossfeed_feed(
            self.edit(|m, v| m.effects.crossfeed.feed_db = limit(v, crossfeed::FEED_RANGE)),
        );

        backend.on_set_convolver_enabled(self.edit(|m, on| m.effects.convolver.enabled = on));
        backend.on_set_convolver_gain(self.edit(|m, v| {
            m.effects.convolver.gain_db = limit(v, (-MAX_FILTER_GAIN, MAX_FILTER_GAIN));
        }));
        backend.on_select_impulse(self.edit(|m, i: i32| {
            if let Some(name) = entry(&m.daemon.impulses, i) {
                m.effects.convolver.impulse = Some(name.clone());
                m.effects.convolver.enabled = true;
            }
        }));
        let app = Rc::clone(self);
        backend.on_import_impulse(move || {
            let app = Rc::clone(&app);
            spawn(async move {
                if let Some(path) = pick_file("WAV", &["wav"]).await {
                    app.import_impulse(&path);
                }
            });
        });
    }

    /// The daemon copies the file and turns the convolver on.
    fn import_impulse(&self, path: &Path) {
        match path.to_str() {
            Some(path) => self.send(Request::ImportImpulse { path: path.into() }),
            // The protocol can only transport text.
            None => self.notify(Notice::CannotRead, &file_name(path), 0),
        }
    }

    fn connect_profiles(self: &Rc<Self>, backend: &Backend<'_>) {
        let app = Rc::clone(self);
        backend.on_select_profile(move |i| {
            let name = entry(&app.model.borrow().profiles(), i).cloned();
            if let Some(name) = name {
                app.select_profile(&name);
            }
        });
        let app = Rc::clone(self);
        backend.on_reset_to_flat(move || app.select_profile(factory::FLAT));
        let app = Rc::clone(self);
        backend.on_save_profile(move || {
            let profile = app.model.borrow().own_profile().cloned();
            match profile {
                Some(name) => app.save_profile(name),
                None => app.show_dialog(Dialog::SaveAs),
            }
        });
        let app = Rc::clone(self);
        backend.on_confirm_dialog(move |text| app.confirm_dialog(text.trim()));
        let app = Rc::clone(self);
        backend.on_profile_exists(move |name| {
            let m = app.model.borrow();
            m.daemon.profiles.iter().any(|p| p == name.trim())
        });
        let app = Rc::clone(self);
        backend.on_set_active_device_assigned(move |assigned| {
            let request = {
                let m = app.model.borrow();
                m.active_device().map(|device| Request::AssignProfile {
                    device: device.id.clone(),
                    profile: m.daemon.profile.clone().filter(|_| assigned),
                })
            };
            if let Some(request) = request {
                app.send(request);
            }
        });
        let app = Rc::clone(self);
        backend.on_assign_profile(move |device, profile| {
            let request = {
                let m = app.model.borrow();
                entry(&m.daemon.devices, device).map(|device| Request::AssignProfile {
                    device: device.id.clone(),
                    profile: entry(&m.profiles(), profile).cloned(),
                })
            };
            if let Some(request) = request {
                app.send(request);
            }
        });
    }

    /// Loads a profile, or first asks whether unsaved changes may be lost.
    fn select_profile(&self, name: &str) {
        let name = name.to_owned();
        let has_unsaved_work = {
            let mut m = self.model.borrow_mut();
            // Choosing the same profile again is the way to undo all changes to it.
            if m.daemon.profile.as_ref() == Some(&name) && !m.daemon.modified {
                return;
            }
            let has_unsaved_work = m.has_unsaved_work();
            if has_unsaved_work {
                m.wanted_profile = Some(name.clone());
            }
            has_unsaved_work
        };
        if has_unsaved_work {
            self.show_dialog(Dialog::Discard);
        } else {
            self.send(Request::SelectProfile { name });
        }
    }

    fn confirm_dialog(&self, text: &str) {
        let Some(ui) = self.ui.upgrade() else { return };
        let dialog = Backend::get(&ui).get_dialog();
        self.show_dialog(Dialog::None);
        let current = self.model.borrow().own_profile().cloned();
        match (dialog, current) {
            (Dialog::SaveAs, _) => self.save_profile(text.to_owned()),
            (Dialog::Rename, Some(from)) if from != text => self.send(Request::RenameProfile {
                from,
                to: text.to_owned(),
            }),
            (Dialog::Delete, Some(name)) => self.send(Request::DeleteProfile { name }),
            (Dialog::DeleteImpulse, _) => {
                let name = self.model.borrow().effects.convolver.impulse.clone();
                if let Some(name) = name {
                    self.send(Request::DeleteImpulse { name });
                }
            }
            (Dialog::Discard, _) => {
                let wanted = self.model.borrow_mut().wanted_profile.take();
                if let Some(name) = wanted {
                    self.send(Request::SelectProfile { name });
                }
            }
            _ => {}
        }
    }

    /// The user was told beforehand if this replaces a profile.
    fn save_profile(&self, name: String) {
        let preset = self.model.borrow().preset();
        self.send(Request::SaveProfile {
            name,
            preset,
            replace: true,
        });
    }

    fn show_dialog(&self, dialog: Dialog) {
        if let Some(ui) = self.ui.upgrade() {
            Backend::get(&ui).set_dialog(dialog);
        }
    }

    fn connect_plot(self: &Rc<Self>, backend: &Backend<'_>) {
        let app = Rc::clone(self);
        backend.on_plot_resized(move |width, height| {
            {
                let axes = &mut app.model.borrow_mut().axes;
                (axes.width, axes.height) = (width.into(), height.into());
            }
            app.refresh();
        });
        let app = Rc::clone(self);
        backend.on_plot_pressed(move |x, y| {
            {
                let mut m = app.model.borrow_mut();
                let distance = |f: &Filter| {
                    let (nx, ny) = m.node(f);
                    (nx - f64::from(x)).hypot(ny - f64::from(y))
                };
                let nearest = m
                    .filters
                    .iter()
                    .map(distance)
                    .enumerate()
                    .filter(|(_, d)| *d <= GRAB_RADIUS)
                    .min_by(|a, b| a.1.total_cmp(&b.1));
                if let Some((i, _)) = nearest {
                    m.selected = Some(i);
                    m.dragging = true;
                }
            }
            app.refresh();
        });
        let app = Rc::clone(self);
        backend.on_plot_dragged(move |x, y| {
            let changed = {
                let m = &mut *app.model.borrow_mut();
                m.hover_x = x.into();
                let (freq, gain) = (m.axes.freq_at(x.into()), m.axes.db_at(y.into()));
                let dragging = m.dragging;
                m.selected_filter().filter(|_| dragging).map(|f| {
                    f.freq = freq.round();
                    if f.kind.uses_gain() {
                        let gain = gain.clamp(-MAX_FILTER_GAIN, MAX_FILTER_GAIN);
                        f.gain_db = (gain * 10.0).round() / 10.0;
                    }
                })
            };
            if changed.is_some() {
                app.commit();
            }
        });
        let app = Rc::clone(self);
        backend.on_plot_released(move || {
            app.model.borrow_mut().dragging = false;
            app.refresh();
        });
        backend.on_plot_scrolled(self.edit_band(|f, amount: f32| {
            // One wheel notch is 60 pixels. Scrolling up narrows the filter.
            let q = f.q * f64::from(amount / 60.0 * 0.1).exp();
            f.q = (q.clamp(Q_RANGE.0, Q_RANGE.1) * 100.0).round() / 100.0;
        }));
        let app = Rc::clone(self);
        backend.on_plot_hovered(move |x| {
            app.model.borrow_mut().hover_x = x.into();
            app.refresh_readout();
        });
    }

    fn connect_autoeq(self: &Rc<Self>, backend: &Backend<'_>) {
        let app = Rc::clone(self);
        backend.on_load_measurement(move || {
            let app = Rc::clone(&app);
            spawn(async move {
                if let Some(path) = pick_file("TXT, CSV", &["txt", "csv"]).await {
                    app.load_measurement(&path).await;
                }
            });
        });
        let app = Rc::clone(self);
        backend.on_load_demo(move || app.load_demo());
        let app = Rc::clone(self);
        backend.on_load_target(move || {
            let app = Rc::clone(&app);
            spawn(async move {
                if let Some(path) = pick_file("TXT, CSV", &["txt", "csv"]).await {
                    app.load_target(&path).await;
                }
            });
        });
        backend.on_set_target(self.edit_options(|m, i: i32| {
            let count = Target::ALL.len() + usize::from(m.custom_target.is_some());
            if let Some(i) = usize::try_from(i).ok().filter(|i| *i < count) {
                m.target = i;
            }
        }));
        backend.on_set_band_count(self.edit_options(|m, n: i32| {
            m.options.bands = usize::try_from(n).unwrap_or(0).clamp(5, 12);
        }));
        backend.on_set_max_gain(
            self.edit_options(|m, v| m.options.max_gain_db = limit(v, (0.0, 12.0))),
        );
        backend.on_set_min_q(self.edit_options(|m, v| {
            m.options.min_q = limit(v, (0.3, 10.0));
            m.options.max_q = m.options.max_q.max(m.options.min_q);
        }));
        backend.on_set_max_q(self.edit_options(|m, v| {
            m.options.max_q = limit(v, (0.3, 10.0));
            m.options.min_q = m.options.min_q.min(m.options.max_q);
        }));
        backend.on_set_alignment(self.edit_options(|m, i: i32| {
            m.options.alignment = ALIGNMENTS[usize::from(i == 1)];
        }));
        backend.on_set_smoothing(self.edit_options(|m, i: i32| {
            if let Some(&s) = usize::try_from(i).ok().and_then(|i| SMOOTHING.get(i)) {
                m.options.smoothing = s;
            }
        }));
        backend.on_set_treble_damping(
            self.edit_options(|m, on: bool| m.options.treble_damping = f64::from(u8::from(on))),
        );
        let app = Rc::clone(self);
        backend.on_generate(move || {
            let app = Rc::clone(&app);
            spawn(async move { app.generate().await });
        });
    }

    fn connect_settings(self: &Rc<Self>, backend: &Backend<'_>) {
        backend.on_set_theme(self.edit_settings(|s, i: i32| {
            if let Some(&theme) = usize::try_from(i)
                .ok()
                .and_then(|i| ThemePreset::ALL.get(i))
            {
                s.theme = theme;
            }
        }));
        backend.on_set_accent(self.edit_settings(|s, hex: SharedString| {
            if hex.is_empty() {
                s.accent = None;
            } else if let Some(accent) = Accent::parse(&hex) {
                s.accent = Some(accent);
            }
        }));
        backend.on_set_accent_color(
            self.edit_settings(|s, color| s.accent = Some(Accent::from_color(color))),
        );
        backend.on_set_language(self.edit_settings(|s, i: i32| {
            if let Some(&language) = usize::try_from(i).ok().and_then(|i| Language::ALL.get(i)) {
                s.language = language;
            }
        }));
        backend.on_set_close_to_tray(self.edit_settings(|s, on| s.close_to_tray = on));
    }

    /// Callback that changes the equalizer and then updates the screen and the daemon.
    fn edit<T>(self: &Rc<Self>, change: impl Fn(&mut Model, T) + 'static) -> impl Fn(T) + 'static {
        let app = Rc::clone(self);
        move |value| {
            change(&mut app.model.borrow_mut(), value);
            app.commit();
        }
    }

    /// Like [`App::edit`], for the selected band.
    fn edit_band<T>(
        self: &Rc<Self>,
        change: impl Fn(&mut Filter, T) + 'static,
    ) -> impl Fn(T) + 'static {
        self.edit(move |m, value| {
            if let Some(f) = m.selected_filter() {
                change(f, value);
            }
        })
    }

    /// Callback that changes the AutoEQ inputs, which do not concern the daemon.
    fn edit_options<T>(
        self: &Rc<Self>,
        change: impl Fn(&mut Model, T) + 'static,
    ) -> impl Fn(T) + 'static {
        let app = Rc::clone(self);
        move |value| {
            {
                let mut m = app.model.borrow_mut();
                change(&mut m, value);
                m.update_comparison();
            }
            app.refresh();
        }
    }

    fn edit_settings<T>(
        self: &Rc<Self>,
        change: impl Fn(&mut Settings, T) + 'static,
    ) -> impl Fn(T) + 'static {
        let app = Rc::clone(self);
        move |value| {
            change(&mut app.model.borrow_mut().settings, value);
            app.apply_settings();
            // Without a daemon this is a test or snapshot run, which must not touch user files.
            if app.link.is_some() {
                app.model.borrow().settings.save();
            }
        }
    }

    fn add_band(&self) {
        {
            let mut m = self.model.borrow_mut();
            if m.filters.len() >= MAX_BANDS {
                drop(m);
                self.notify(Notice::BandLimit, "", MAX_BANDS);
                return;
            }
            let freq = largest_gap(&m.filters);
            m.filters
                .push(Filter::new(FilterKind::Peaking, freq, 0.0, 1.41));
            m.selected = Some(m.filters.len() - 1);
        }
        self.commit();
    }

    pub async fn import_preset(&self, path: &Path) {
        let name = file_name(path);
        let Ok(text) = read_text(path.to_owned()).await else {
            return self.notify(Notice::CannotRead, &name, 0);
        };
        let import = match import::parse(&text) {
            Ok(import) => import,
            Err(ParseError::FrequencyResponse) => {
                return self.notify(Notice::IsResponse, &name, 0);
            }
            Err(_) => return self.notify(Notice::NoFiltersFound, &name, 0),
        };
        let Preset {
            preamp_db,
            mut filters,
            ..
        } = import.preset;
        let excess = filters.len().saturating_sub(MAX_BANDS);
        filters.truncate(MAX_BANDS);
        self.model.borrow_mut().apply_equalizer(preamp_db, filters);
        self.commit();
        match import.warnings.len() + excess {
            0 => self.notify(Notice::Imported, &name, 0),
            skipped => self.notify(Notice::ImportedPartially, &name, skipped),
        }
    }

    async fn export_preset(&self) {
        let text = eqapo::write(&self.model.borrow().preset());
        let dialog = rfd::AsyncFileDialog::new()
            .add_filter("Equalizer APO", &["txt"])
            .set_file_name("koondsp.txt")
            .save_file();
        let Some(file) = dialog.await else { return };
        let path = file.path().to_owned();
        let name = file_name(&path);
        let result = blocking::unblock(move || fs::write(path, text)).await;
        let notice = if result.is_ok() {
            Notice::Exported
        } else {
            Notice::CannotWrite
        };
        self.notify(notice, &name, 0);
    }

    async fn load_curve(&self, path: &Path) -> Option<Named> {
        let name = file_name(path);
        let notice = match read_text(path.to_owned()).await {
            Err(_) => Notice::CannotRead,
            Ok(text) => match Curve::parse(&text) {
                Ok(curve) => return Some(Named { name, curve }),
                Err(_) => Notice::InvalidCurve,
            },
        };
        self.notify(notice, &name, 0);
        None
    }

    pub async fn load_measurement(&self, path: &Path) {
        if let Some(named) = self.load_curve(path).await {
            self.set_measurement(named);
        }
    }

    async fn load_target(&self, path: &Path) {
        if let Some(named) = self.load_curve(path).await {
            {
                let mut m = self.model.borrow_mut();
                m.custom_target = Some(named);
                m.target = Target::ALL.len();
                m.update_comparison();
            }
            self.refresh_targets();
            self.refresh();
        }
    }

    /// Loads an invented response, so that the solver can be tried without a measurement.
    pub fn load_demo(&self) {
        self.set_measurement(Named {
            // The interface shows a translated description instead.
            name: String::new(),
            curve: demo_curve(),
        });
    }

    fn set_measurement(&self, named: Named) {
        {
            let mut m = self.model.borrow_mut();
            m.measurement = Some(named);
            m.update_comparison();
        }
        self.refresh();
    }

    pub async fn generate(&self) {
        let (measured, target, options) = {
            let mut m = self.model.borrow_mut();
            let Some(measured) = m.measurement.as_ref().map(|n| n.curve.clone()) else {
                return;
            };
            if m.solving {
                return;
            }
            m.solving = true;
            (measured, m.target_curve(), m.options.clone())
        };
        self.refresh();
        let solution = blocking::unblock(move || solve(&measured, &target, &options)).await;
        self.model.borrow_mut().solving = false;
        match solution {
            Ok(solution) => {
                let Preset {
                    preamp_db, filters, ..
                } = solution.preset;
                self.model.borrow_mut().apply_equalizer(preamp_db, filters);
                self.commit();
            }
            Err(e) => {
                eprintln!("koondsp-ui: {e}");
                self.refresh();
            }
        }
    }

    #[cfg(feature = "snapshot")]
    pub fn preset(&self) -> Preset {
        self.model.borrow().preset()
    }

    pub fn handle_daemon_event(&self, event: Event) {
        let Some(ui) = self.ui.upgrade() else { return };
        let backend = Backend::get(&ui);
        match event {
            Event::State { state, handled } => {
                // Otherwise the user has gone on, and another state follows.
                let is_current = self.link.as_ref().is_none_or(|l| l.is_current(handled));
                self.show_state(&backend, *state, is_current);
            }
            Event::Meters(meters) => {
                let mut m = self.model.borrow_mut();
                backend.set_input_level(m.input_meter.update(meters.input));
                backend.set_output_level(m.output_meter.update(meters.output));
            }
            Event::Refused { kind, message } => {
                let notice = match kind {
                    ErrorKind::InvalidName => Notice::InvalidName,
                    ErrorKind::NameTaken => Notice::NameTaken,
                    ErrorKind::NotFound => Notice::ProfileMissing,
                    ErrorKind::InvalidImpulse => Notice::InvalidImpulse,
                    ErrorKind::Other => Notice::ServiceError,
                };
                self.notify(notice, &message, 0);
            }
            Event::Disconnected => {
                backend.set_daemon_connected(false);
                backend.set_daemon_has_audio(false);
                backend.set_dialog(Dialog::None);
                self.show_state(&backend, State::default(), false);
            }
        }
    }

    fn show_state(&self, backend: &Backend<'_>, state: State, adopt_sound: bool) {
        self.take_over_state(backend, state, adopt_sound);
        self.refresh_tray();
    }

    fn take_over_state(&self, backend: &Backend<'_>, state: State, adopt_sound: bool) {
        let mut guard = self.model.borrow_mut();
        let m = &mut *guard;
        let is_connected = state.revision > 0;
        backend.set_daemon_connected(is_connected);
        backend.set_daemon_has_audio(state.audio == AudioStatus::Running);
        backend.set_daemon_version(state.version.as_str().into());
        let is_child = self.engine_is_child.borrow();
        backend.set_engine_is_child(is_child.as_ref().is_some_and(|c| c.load(Relaxed)));

        // Replacing unchanged lists would close menus and disturb the keyboard focus.
        let profiles_changed = m.daemon.profiles != state.profiles;
        let devices_changed = profiles_changed || m.daemon.devices != state.devices;
        let impulses_changed = m.daemon.impulses != state.impulses;
        m.daemon = state;
        let state = &m.daemon;
        if profiles_changed {
            show_profile_names(backend, m);
        }
        let profiles = m.profiles();
        let index = |name: &Option<String>| {
            let position = |name| profiles.iter().position(|p| p == name);
            name.as_ref().and_then(position).map_or(-1, |i| i as i32)
        };
        if devices_changed {
            let devices: Vec<Device> = state
                .devices
                .iter()
                .map(|d| Device {
                    label: d.label.as_str().into(),
                    connected: d.connected,
                    active: d.active,
                    profile: index(&d.profile),
                })
                .collect();
            backend.set_devices(devices.as_slice().into());
        }
        if impulses_changed {
            let names: Vec<SharedString> = state.impulses.iter().map(Into::into).collect();
            backend.set_impulses(names.as_slice().into());
        }
        let impulse = state.impulse.as_ref().map(|i| Impulse {
            channels: i.channels as i32,
            sample_rate: i.sample_rate as f32 / 1000.0,
            seconds: i.seconds as f32,
            shortened: i.is_shortened,
        });
        backend.set_impulse_info(impulse.unwrap_or_default());
        backend.set_profile(index(&state.profile));
        backend.set_profile_modified(state.modified);
        show_current_profile(backend, m);
        let active = m.active_device();
        backend.set_active_device(active.map(|d| d.label.as_str()).unwrap_or_default().into());
        backend.set_active_device_assigned(active.is_some_and(|d| d.profile.is_some()));

        let mut needs_refresh = impulses_changed;
        if adopt_sound {
            needs_refresh |= m.enabled != m.daemon.enabled;
            m.enabled = m.daemon.enabled;
            let preset = m.daemon.preset.clone();
            needs_refresh |= m.adopt(preset);
        }
        drop(guard);
        if needs_refresh {
            self.refresh();
        }
    }

    fn notify(&self, notice: Notice, detail: &str, count: usize) {
        let Some(ui) = self.ui.upgrade() else { return };
        let backend = Backend::get(&ui);
        backend.set_notice_detail(detail.into());
        backend.set_notice_count(i32::try_from(count).unwrap_or(i32::MAX));
        backend.set_notice(notice);
    }

    /// Shows a change and hands it to the daemon.
    fn commit(&self) {
        self.refresh();
        let preset = self.model.borrow().preset();
        self.send(Request::SetPreset { preset });
    }

    fn send(&self, request: Request) {
        if let Some(link) = &self.link {
            link.send(request);
        }
    }

    fn apply_settings(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let settings = self.model.borrow().settings.clone();
        let theme = Theme::get(&ui);
        theme.set_dark(settings.theme.is_dark());
        theme.set_scheme(settings.theme.scheme(settings.accent));

        let backend = Backend::get(&ui);
        backend.set_theme_index(index_of(&ThemePreset::ALL, &settings.theme));
        backend.set_accent(
            settings
                .accent
                .map_or_else(SharedString::new, |a| SharedString::from(a.to_string())),
        );
        backend.set_language_index(index_of(&Language::ALL, &settings.language));
        if let Err(e) = slint::select_bundled_translation(settings.language.code()) {
            eprintln!("koondsp-ui: cannot switch language: {e}");
        }
        backend.set_close_to_tray(settings.close_to_tray);
        {
            let m = self.model.borrow();
            show_profile_names(&backend, &m);
            show_current_profile(&backend, &m);
        }
        self.refresh_tray();
    }

    fn refresh_targets(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let names: Vec<SharedString> = Target::ALL
            .iter()
            .map(|t| t.name().into())
            .chain(
                self.model
                    .borrow()
                    .custom_target
                    .iter()
                    .map(|c| c.name.as_str().into()),
            )
            .collect();
        Backend::get(&ui).set_target_names(names.as_slice().into());
    }

    /// Recomputes everything that is derived from the model and shows it.
    fn refresh(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let backend = Backend::get(&ui);
        let mut guard = self.model.borrow_mut();
        let m = &mut *guard;

        m.eq = chain_response_db(&m.all_filters(), &m.grid, FS);
        let predicted = m.predicted();
        // A range that changes under the pointer would make the dragged node run away.
        if !m.dragging {
            let curves = m.comparison.iter().flat_map(|c| [&c.measured, &c.target]);
            let levels = curves.chain(&predicted).chain([&m.eq]).flatten().copied();
            m.axes.fit(levels);
        }

        let axes = m.axes;
        backend.set_x_ticks(ticks(axes.x_ticks()));
        backend.set_y_ticks(ticks(axes.y_ticks()));

        let bands: Vec<Band> = m
            .filters
            .iter()
            .map(|f| {
                let (x, y) = m.node(f);
                let shown = Filter {
                    enabled: true,
                    ..*f
                };
                let response = chain_response_db(&[shown], &m.grid, FS);
                Band {
                    enabled: f.enabled,
                    kind: index_of(&FilterKind::ALL, &f.kind),
                    uses_gain: f.kind.uses_gain(),
                    freq: f.freq as f32,
                    gain: f.gain_db as f32,
                    q: f.q as f32,
                    curve: axes.line(&m.grid, &response).into(),
                    x: x as f32,
                    y: y as f32,
                }
            })
            .collect();
        let selected = m.selected.filter(|i| *i < bands.len());
        backend.set_current(selected.map(|i| bands[i].clone()).unwrap_or_default());
        backend.set_selected(selected.map_or(-1, |i| i as i32));
        update_rows(&self.bands, bands);

        backend.set_eq_curve(axes.line(&m.grid, &m.eq).into());
        backend.set_eq_area(axes.area(&m.grid, &m.eq).into());
        if let (Some(c), Some(predicted)) = (&m.comparison, &predicted) {
            backend.set_measured_curve(axes.line(&m.grid, &c.measured).into());
            backend.set_target_curve(axes.line(&m.grid, &c.target).into());
            backend.set_predicted_curve(axes.line(&m.grid, predicted).into());
            backend.set_deviation_before(deviation(&m.grid, &c.measured, &c.target) as f32);
            backend.set_deviation_after(deviation(&m.grid, predicted, &c.target) as f32);
        }

        backend.set_dsp_enabled(m.enabled);
        backend.set_preamp(m.preamp() as f32);
        backend.set_auto_preamp(m.auto_preamp);
        backend.set_has_measurement(m.comparison.is_some());
        backend.set_measurement_name(
            m.measurement
                .as_ref()
                .map_or_else(SharedString::new, |n| n.name.as_str().into()),
        );
        backend.set_target_index(m.target as i32);
        backend.set_band_count(m.options.bands as i32);
        backend.set_max_gain(m.options.max_gain_db as f32);
        backend.set_min_q(m.options.min_q as f32);
        backend.set_max_q(m.options.max_q as f32);
        backend.set_alignment(index_of(&ALIGNMENTS, &m.options.alignment));
        backend.set_smoothing(index_of(&SMOOTHING, &m.options.smoothing));
        backend.set_treble_damping(m.options.treble_damping > 0.0);
        backend.set_solving(m.solving);

        self.refresh_graphic(&backend, m);
        refresh_effects(&backend, m);

        drop(guard);
        self.refresh_readout();
    }

    fn refresh_graphic(&self, backend: &Backend<'_>, m: &Model) {
        let graphic = &m.effects.graphic;
        let axes = m.graphic_axes();
        let frequencies = graphic.layout.frequencies().iter().enumerate();
        let bands: Vec<GraphicBand> = frequencies
            .map(|(i, &freq)| GraphicBand {
                label: graphic::label(freq).into(),
                gain: graphic.gain(i) as f32,
                x: axes.x(freq) as f32,
                y: axes.y(graphic.gain(i)) as f32,
            })
            .collect();
        backend.set_graphic_selected(m.graphic_selected as i32);
        backend.set_graphic_current(bands.get(m.graphic_selected).cloned().unwrap_or_default());
        update_rows(&self.graphic_bands, bands);

        let freqs = log_grid(axes.min_freq, axes.max_freq, POINTS_PER_OCTAVE / 2);
        let filters: Vec<Filter> = graphic.filters().collect();
        let levels = chain_response_db(&filters, &freqs, FS);
        backend.set_graphic_curve(axes.line(&freqs, &levels).into());
        backend.set_graphic_area(axes.area(&freqs, &levels).into());
        backend.set_graphic_ticks(ticks(axes.y_ticks()));
        backend.set_graphic_enabled(graphic.enabled);
        backend.set_graphic_layout(index_of(&Layout::ALL, &graphic.layout));
        backend.set_graphic_mode(index_of(&Mode::ALL, &m.graphic_mode));
    }

    fn refresh_readout(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let m = self.model.borrow();
        let freq = m.axes.freq_at(m.hover_x);
        let i = m.grid.partition_point(|f| *f < freq).min(m.grid.len() - 1);
        let eq = m.eq.get(i).copied().unwrap_or(0.0);
        let (measured, target) = m
            .comparison
            .as_ref()
            .map_or((0.0, 0.0), |c| (c.measured[i], c.target[i]));
        Backend::get(&ui).set_readout(Readout {
            freq: freq as f32,
            measured: measured as f32,
            target: target as f32,
            predicted: (measured + eq) as f32,
            eq: eq as f32,
        });
    }
}

/// Lists all profiles. Only necessary after one was added or removed, or in another language.
fn show_profile_names(backend: &Backend<'_>, m: &Model) {
    let profiles = m.profiles();
    let names = profiles.iter().map(|p| m.profile_name(p).into());
    let names: Vec<SharedString> = names.collect();
    let own = m.daemon.profiles.len();
    backend.set_profiles(names.as_slice().into());
    backend.set_factory_presets(names[own..].into());
    backend.set_own_profile_count(own as i32);
}

fn show_current_profile(backend: &Backend<'_>, m: &Model) {
    let profile = m.daemon.profile.as_deref().unwrap_or_default();
    backend.set_profile_name(m.profile_name(profile).into());
    backend.set_profile_is_factory(factory::is_factory(profile));
    backend.set_profile_is_flat(profile == factory::FLAT);
    backend.set_suggested_profile_name(m.suggested_name().into());
}

fn refresh_effects(backend: &Backend<'_>, m: &Model) {
    let Effects {
        bass,
        convolver,
        stereo,
        crossfeed,
        ..
    } = &m.effects;
    backend.set_bass_enabled(bass.enabled);
    backend.set_bass_freq(bass.freq as f32);
    backend.set_bass_gain(bass.gain_db as f32);
    backend.set_bass_q(bass.q as f32);
    backend.set_stereo_enabled(stereo.enabled);
    backend.set_stereo_width((stereo.width * 100.0) as f32);
    backend.set_crossfeed_enabled(crossfeed.enabled);
    backend.set_crossfeed_freq(crossfeed.freq as f32);
    backend.set_crossfeed_feed(crossfeed.feed_db as f32);
    let preset = crossfeed::Settings::PRESETS
        .iter()
        .position(|p| (p.freq, p.feed_db) == (crossfeed.freq, crossfeed.feed_db));
    backend.set_crossfeed_preset(preset.map_or(-1, |i| i as i32));
    backend.set_convolver_enabled(convolver.enabled);
    backend.set_convolver_gain(convolver.gain_db as f32);
    let name = convolver.impulse.as_ref();
    let index = m.daemon.impulses.iter().position(|i| Some(i) == name);
    backend.set_impulse(index.map_or(-1, |i| i as i32));
    backend.set_impulse_name(name.map(String::as_str).unwrap_or_default().into());
}

fn ticks(ticks: Vec<(f64, String, bool)>) -> ModelRc<Tick> {
    let ticks: Vec<Tick> = ticks
        .into_iter()
        .map(|(position, label, major)| Tick {
            position: position as f32,
            label: label.into(),
            major,
        })
        .collect();
    ModelRc::from(ticks.as_slice())
}

/// Changes rows in place, which keeps the elements alive while something is being dragged.
fn update_rows<T: Clone + PartialEq + 'static>(model: &VecModel<T>, rows: Vec<T>) {
    if rows.len() != model.row_count() {
        model.set_vec(rows);
        return;
    }
    for (i, row) in rows.into_iter().enumerate() {
        if model.row_data(i).as_ref() != Some(&row) {
            model.set_row_data(i, row);
        }
    }
}

fn quit() {
    report(slint::quit_event_loop());
}

fn report<E: std::fmt::Display>(result: Result<(), E>) {
    if let Err(e) = result {
        eprintln!("koondsp-ui: {e}");
    }
}

fn limit(value: f32, (min, max): (f64, f64)) -> f64 {
    // f32 values such as 0.1 become 0.10000000149 in f64; four decimals are plenty.
    let value = (f64::from(value) * 1e4).round() / 1e4;
    if value.is_nan() {
        min
    } else {
        value.clamp(min, max)
    }
}

/// Looks up an index that came from the interface, where -1 stands for nothing.
fn entry<T>(list: &[T], index: i32) -> Option<&T> {
    list.get(usize::try_from(index).ok()?)
}

fn index_of<T: PartialEq>(all: &[T], value: &T) -> i32 {
    all.iter().position(|v| v == value).unwrap_or(0) as i32
}

/// Middle of the widest frequency range without a band.
fn largest_gap(filters: &[Filter]) -> f64 {
    let mut edges: Vec<f64> = filters.iter().map(|f| f.freq).collect();
    edges.extend([FREQ_RANGE.0, FREQ_RANGE.1]);
    edges.sort_by(f64::total_cmp);
    edges
        .windows(2)
        .max_by(|a, b| (a[1] / a[0]).total_cmp(&(b[1] / b[0])))
        .map_or(1000.0, |w| (w[0] * w[1]).sqrt().round())
}

/// An in-ear headphone that never existed: the Harman target plus typical tuning faults.
fn demo_curve() -> Curve {
    let target = Target::HarmanIe2019.curve();
    let grid = standard_grid();
    let faults = chain_response_db(
        &[
            Filter::new(FilterKind::LowShelf, 110.0, -4.5, 0.7),
            Filter::new(FilterKind::Peaking, 260.0, 3.2, 0.8),
            Filter::new(FilterKind::Peaking, 1700.0, -2.6, 1.6),
            Filter::new(FilterKind::Peaking, 3400.0, 3.5, 2.4),
            Filter::new(FilterKind::Peaking, 5600.0, -5.0, 3.0),
            Filter::new(FilterKind::Peaking, 8200.0, 6.5, 4.5),
        ],
        &grid,
        FS,
    );
    let points = grid.iter().zip(faults).map(|(&f, fault)| {
        let ripple = 0.35 * (f.ln() * 9.0).sin() * (f / 3000.0).min(1.0);
        (f, target.at(f) + fault + ripple + 90.0)
    });
    Curve::new(points).expect("the demo curve covers the whole audible range")
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

async fn pick_file(description: &str, extensions: &[&str]) -> Option<PathBuf> {
    let file = rfd::AsyncFileDialog::new()
        .add_filter(description, extensions)
        .pick_file()
        .await?;
    Some(file.path().to_owned())
}

/// Reads a text file. Invalid UTF-8 is tolerated, because only ASCII content matters.
async fn read_text(path: PathBuf) -> io::Result<String> {
    blocking::unblock(move || {
        if fs::metadata(&path)?.len() > MAX_FILE_SIZE {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        Ok(String::from_utf8_lossy(&fs::read(&path)?).into_owned())
    })
    .await
}

fn spawn(future: impl Future<Output = ()> + 'static) {
    if let Err(e) = slint::spawn_local(future) {
        eprintln!("koondsp-ui: cannot run background task: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use i_slint_backend_testing::{ElementHandle, init_no_event_loop};

    fn start(language: Language) -> (AppWindow, Rc<App>) {
        init_no_event_loop();
        let ui = AppWindow::new().unwrap();
        let settings = Settings {
            theme: ThemePreset::default(),
            accent: None,
            language,
            close_to_tray: true,
            portal_autostart: false,
        };
        let app = App::start(&ui, settings, None);
        Backend::get(&ui).invoke_plot_resized(900.0, 300.0);
        (ui, app)
    }

    /// Types into the number field with this label.
    fn enter(ui: &AppWindow, label: &str, text: &str) {
        let field = ElementHandle::find_by_accessible_label(ui, label)
            .find(|e| {
                e.accessible_role() == Some(i_slint_backend_testing::AccessibleRole::TextInput)
            })
            .unwrap_or_else(|| panic!("no field {label}"));
        field.set_accessible_value(text);
    }

    fn check_typing(language: Language, label: &str, fraction: &str) {
        let (ui, app) = start(language);
        Backend::get(&ui).invoke_select_band(5);
        for (text, expected) in [(fraction, -3.5), ("4", 4.0), ("abc", 4.0), ("99", 24.0)] {
            enter(&ui, label, text);
            assert_eq!(app.model.borrow().filters[5].gain_db, expected, "{text}");
        }
    }

    #[test]
    fn numbers_can_be_typed_in_english() {
        check_typing(Language::English, "Gain", "-3.5");
    }

    #[test]
    fn numbers_can_be_typed_in_turkish() {
        check_typing(Language::Turkish, "Kazanç", "-3,5");
    }

    #[test]
    fn dragging_a_node_moves_its_band() {
        let (ui, app) = start(Language::English);
        let backend = Backend::get(&ui);
        let (x, y) = {
            let m = app.model.borrow();
            m.node(&m.filters[3])
        };
        let to = {
            let axes = app.model.borrow().axes;
            (axes.x(400.0), axes.y(6.0))
        };
        // Without a grabbed node nothing moves.
        backend.invoke_plot_dragged(to.0 as f32, to.1 as f32);
        assert_eq!(app.model.borrow().filters, flat_bands());

        backend.invoke_plot_pressed(x as f32 + 5.0, y as f32 - 5.0);
        backend.invoke_plot_dragged(to.0 as f32, to.1 as f32);
        backend.invoke_plot_released();
        assert_eq!(backend.get_selected(), 3);
        let band = app.model.borrow().filters[3];
        assert_eq!((band.freq, band.gain_db), (400.0, 6.0));
        // The automatic preamp follows.
        assert!((backend.get_preamp() + 6.0).abs() < 0.05);

        backend.invoke_plot_scrolled(60.0);
        assert!(app.model.borrow().filters[3].q > 1.41);
    }

    #[test]
    fn bands_can_be_added_and_removed_down_to_none() {
        let (ui, app) = start(Language::English);
        let backend = Backend::get(&ui);
        for _ in 0..MAX_BANDS {
            backend.invoke_add_band();
        }
        assert_eq!(app.model.borrow().filters.len(), MAX_BANDS);
        assert_eq!(backend.get_notice(), Notice::BandLimit);
        for _ in 0..=MAX_BANDS {
            backend.invoke_remove_band();
        }
        assert!(app.model.borrow().filters.is_empty());
        assert_eq!(backend.get_selected(), -1);
        // Editing without a selection must be harmless.
        backend.invoke_set_band_gain(3.0);
        backend.invoke_plot_pressed(10.0, 10.0);
    }

    #[test]
    fn generating_from_the_demo_improves_the_fit() {
        let (ui, app) = start(Language::English);
        let backend = Backend::get(&ui);
        backend.invoke_load_demo();
        assert!(backend.get_has_measurement());
        assert_eq!(
            backend.get_deviation_before(),
            backend.get_deviation_after()
        );
        pollster::block_on(app.generate());
        assert!(!backend.get_solving());
        assert!(backend.get_deviation_before() > 2.0);
        assert!(backend.get_deviation_after() < 0.5);
        assert!(backend.get_auto_preamp() && backend.get_preamp() < -1.0);
    }

    #[test]
    fn autostart_shows_what_was_achieved() {
        let (ui, app) = start(Language::English);
        let backend = Backend::get(&ui);
        assert!(!backend.get_autostart_ready());

        let dir = tempfile::tempdir().unwrap();
        let autostart = Arc::new(Autostart::in_directory(dir.path()));
        let set = |on| pollster::block_on(app.set_autostart(Arc::clone(&autostart), on));
        set(true);
        assert!(backend.get_autostart() && backend.get_autostart_ready());
        assert_eq!(autostart.is_enabled(), Some(true));
        set(false);
        assert!(!backend.get_autostart() && backend.get_autostart_ready());
        assert_eq!(backend.get_notice(), Notice::None);

        // A file where the directory should be
        let file = dir.path().join("file");
        fs::write(&file, "").unwrap();
        let broken = Arc::new(Autostart::in_directory(&file));
        pollster::block_on(app.set_autostart(broken, true));
        assert!(!backend.get_autostart() && backend.get_autostart_ready());
        assert_eq!(backend.get_notice(), Notice::AutostartFailed);
    }

    #[test]
    fn files_are_imported_and_problems_reported() {
        let (ui, app) = start(Language::English);
        let backend = Backend::get(&ui);
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str, text: &str| {
            let path = dir.path().join(name);
            fs::write(&path, text).unwrap();
            path
        };
        let import = |path: PathBuf| {
            pollster::block_on(app.import_preset(&path));
            backend.get_notice()
        };

        let good = "Preamp: -5 dB\nFilter 1: ON PK Fc 1000 Hz Gain 3 dB Q 1\n";
        assert_eq!(import(file("good.txt", good)), Notice::Imported);
        assert!(!backend.get_auto_preamp());
        assert_eq!(backend.get_preamp(), -5.0);
        let partial = file("partial.txt", &format!("{good}GraphicEQ: 20 1\n"));
        assert_eq!(import(partial), Notice::ImportedPartially);
        assert_eq!(backend.get_notice_count(), 1);
        assert_eq!(import(file("bad.txt", "hello")), Notice::NoFiltersFound);
        assert_eq!(import(dir.path().join("missing.txt")), Notice::CannotRead);
        assert_eq!(
            app.model.borrow().filters.len(),
            1,
            "failures keep the old settings"
        );

        pollster::block_on(app.load_measurement(&file("no.csv", "1 2")));
        assert_eq!(backend.get_notice(), Notice::InvalidCurve);
        assert!(!backend.get_has_measurement());
    }

    #[test]
    fn theme_and_language_change_at_runtime() {
        let (ui, _app) = start(Language::English);
        let backend = Backend::get(&ui);
        let count = |label| ElementHandle::find_by_accessible_label(&ui, label).count();
        assert!(count("Settings") > 0 && count("Ayarlar") == 0);
        backend.invoke_set_language(1);
        assert!(count("Settings") == 0 && count("Ayarlar") > 0);

        let theme = Theme::get(&ui);
        let dark = theme.get_scheme();
        backend.invoke_set_theme(1);
        assert!(!theme.get_dark());
        assert_ne!(theme.get_scheme(), dark);
        let before = theme.get_scheme().primary;
        backend.invoke_set_accent("#00a888".into());
        assert_ne!(theme.get_scheme().primary, before);
        backend.invoke_set_accent("nonsense".into());
        assert_eq!(backend.get_accent(), "#00a888");
        backend.invoke_set_accent("".into());
        assert_eq!(theme.get_scheme().primary, before);
    }

    struct Connected {
        ui: AppWindow,
        app: Rc<App>,
        requests: std::sync::mpsc::Receiver<Request>,
        state: State,
    }

    impl Connected {
        fn new() -> Self {
            let (link, requests) = Link::recording();
            let (ui, app) = start(Language::English);
            // No events arrive by themselves, so that no event loop is necessary.
            let app = Rc::new(App {
                ui: app.ui.clone(),
                model: RefCell::new(Model::new(app.model.borrow().settings.clone())),
                bands: Rc::default(),
                graphic_bands: Rc::default(),
                link: Some(link),
                tray: RefCell::default(),
                engine_is_child: RefCell::default(),
            });
            let backend = Backend::get(&ui);
            app.connect_equalizer(&backend);
            app.connect_graphic(&backend);
            app.connect_effects(&backend);
            app.connect_profiles(&backend);
            let device = |id: &str, active, profile: Option<&str>| koondsp_ipc::Device {
                id: id.into(),
                label: id.to_uppercase(),
                connected: true,
                active,
                profile: profile.map(Into::into),
            };
            let state = State {
                revision: 1,
                version: "9".into(),
                audio: AudioStatus::Running,
                enabled: true,
                preset: preset(-4.0),
                profile: Some("B".into()),
                modified: false,
                profiles: vec!["A".into(), "B".into()],
                devices: vec![device("jack", true, None), device("buds", false, Some("A"))],
                impulses: vec!["Hall".into(), "Room".into()],
                impulse: None,
            };
            let mut this = Self {
                ui,
                app,
                requests,
                state,
            };
            this.report(0);
            this
        }

        fn backend(&self) -> Backend<'_> {
            Backend::get(&self.ui)
        }

        fn report(&mut self, handled: u64) {
            self.state.revision += 1;
            let state = Box::new(self.state.clone());
            self.app
                .handle_daemon_event(Event::State { state, handled });
        }

        fn request(&self) -> Request {
            self.requests.try_recv().expect("a request must be sent")
        }
    }

    fn preset(gain: f64) -> Preset {
        Preset {
            preamp_db: -1.0,
            filters: vec![Filter::new(FilterKind::Peaking, 500.0, gain, 1.0)],
            ..Preset::default()
        }
    }

    #[test]
    fn the_daemons_state_is_shown_unless_the_user_is_ahead() {
        let mut t = Connected::new();
        let backend = t.backend();
        assert!(backend.get_daemon_connected() && backend.get_daemon_has_audio());
        assert_eq!(
            (backend.get_profile(), backend.get_active_device().as_str()),
            (1, "JACK")
        );
        assert_eq!(backend.get_devices().row_data(1).unwrap().profile, 0);
        assert_eq!(t.app.model.borrow().preset(), preset(-4.0));

        // An edit is on its way while an older state arrives.
        backend.invoke_select_band(0);
        assert!(t.requests.try_recv().is_err(), "selecting changes nothing");
        backend.invoke_set_band_gain(2.0);
        let Request::SetPreset { preset: sent } = t.request() else {
            panic!("expected the new sound");
        };
        assert_eq!(sent, preset(2.0));
        t.report(0);
        assert_eq!(t.app.model.borrow().preset(), preset(2.0));

        // The answer to the edit must not disturb the selection.
        t.state.preset = sent;
        t.state.modified = true;
        t.report(1);
        assert_eq!(t.backend().get_selected(), 0);
        assert!(t.backend().get_profile_modified());

        // The output has changed, and with it the sound.
        t.state.preset = preset(5.0);
        t.report(1);
        assert_eq!(t.app.model.borrow().preset(), preset(5.0));

        t.app.handle_daemon_event(Event::Disconnected);
        assert!(!t.backend().get_daemon_connected());
        assert_eq!(t.app.model.borrow().preset(), preset(5.0));
    }

    #[test]
    fn an_unconfigured_daemon_leaves_the_flat_bands() {
        let mut t = Connected::new();
        t.state.preset = Preset::default();
        t.report(0);
        assert_eq!(t.app.model.borrow().filters, flat_bands());
        // But if the user removes every band, that is meant.
        t.app.model.borrow_mut().filters.clear();
        t.report(0);
        assert!(t.app.model.borrow().filters.is_empty());
    }

    #[test]
    fn profiles_are_managed_through_the_daemon() {
        let mut t = Connected::new();
        t.backend().invoke_select_profile(0);
        assert_eq!(t.request(), Request::SelectProfile { name: "A".into() });

        // Unsaved changes are not thrown away without asking.
        t.state.modified = true;
        t.report(1);
        t.backend().invoke_select_profile(0);
        assert!(t.requests.try_recv().is_err());
        assert_eq!(t.backend().get_dialog(), Dialog::Discard);
        t.backend().invoke_confirm_dialog("".into());
        assert_eq!(t.request(), Request::SelectProfile { name: "A".into() });
        assert_eq!(t.backend().get_dialog(), Dialog::None);

        let save = |name: &str| Request::SaveProfile {
            name: name.into(),
            preset: preset(-4.0),
            replace: true,
        };
        t.backend().invoke_save_profile();
        assert_eq!(t.request(), save("B"));
        t.backend().set_dialog(Dialog::SaveAs);
        assert!(t.backend().invoke_profile_exists(" A ".into()));
        t.backend().invoke_confirm_dialog(" New ".into());
        assert_eq!(t.request(), save("New"));
        t.backend().set_dialog(Dialog::Rename);
        t.backend().invoke_confirm_dialog("C".into());
        let rename = Request::RenameProfile {
            from: "B".into(),
            to: "C".into(),
        };
        assert_eq!(t.request(), rename);
        t.backend().set_dialog(Dialog::Delete);
        t.backend().invoke_confirm_dialog("".into());
        assert_eq!(t.request(), Request::DeleteProfile { name: "B".into() });

        let assign = |device: &str, profile: Option<&str>| Request::AssignProfile {
            device: device.into(),
            profile: profile.map(Into::into),
        };
        t.backend().invoke_set_active_device_assigned(true);
        assert_eq!(t.request(), assign("jack", Some("B")));
        t.backend().invoke_set_active_device_assigned(false);
        assert_eq!(t.request(), assign("jack", None));
        t.backend().invoke_assign_profile(1, -1);
        assert_eq!(t.request(), assign("buds", None));

        t.backend().invoke_set_dsp_enabled(false);
        assert_eq!(t.request(), Request::SetEnabled { enabled: false });
    }

    #[test]
    fn factory_presets_are_chosen_changed_and_copied() {
        let mut t = Connected::new();
        let backend = t.backend();
        let vocal = factory::find("factory/vocal").unwrap();
        let select = |name: &str| Request::SelectProfile { name: name.into() };
        assert_eq!(backend.get_own_profile_count(), 2);
        assert_eq!(backend.get_profiles().row_count(), 14);
        assert_eq!(backend.get_factory_presets().row_count(), 12);

        // One click on the bar is enough.
        let find = |label: &str| ElementHandle::find_by_accessible_label(&t.ui, label).next();
        // This one only becomes visible by scrolling.
        assert!(find(vocal.name("en")).is_none());
        let more = find("More presets").expect("there must be a button for scrolling");
        more.invoke_accessible_default_action();
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_secs(1));
        let pill = find(vocal.name("en")).expect("the bar must show the preset");
        pill.invoke_accessible_default_action();
        assert_eq!(t.request(), select(&vocal.id));
        t.state.profile = Some(vocal.id.clone());
        t.state.preset = vocal.preset.clone();
        t.report(1);
        let backend = t.backend();
        assert_eq!(backend.get_profile(), 2 + 4);
        assert_eq!(backend.get_profile_name(), vocal.name("en"));
        assert!(backend.get_profile_is_factory() && !backend.get_profile_is_flat());
        // Curve and bands follow, and nothing is sent back.
        assert_eq!(t.app.model.borrow().preset(), vocal.preset);
        assert!(backend.get_auto_preamp() && !backend.get_eq_curve().is_empty());
        assert_eq!(t.app.bands.row_count(), vocal.preset.filters.len());
        assert!(t.requests.try_recv().is_err());

        // The preset itself cannot be renamed or deleted, whatever the interface allows.
        for dialog in [Dialog::Rename, Dialog::Delete] {
            backend.set_dialog(dialog);
            backend.invoke_confirm_dialog("x".into());
            assert!(t.requests.try_recv().is_err());
        }

        // Changes can only be saved as a copy, whose suggested name is free.
        t.state.modified = true;
        t.state.profiles.push("Vocal & Podcast Clarity".into());
        t.report(1);
        t.backend().invoke_save_profile();
        assert_eq!(t.backend().get_dialog(), Dialog::SaveAs);
        assert_eq!(
            t.backend().get_suggested_profile_name(),
            "Vocal & Podcast Clarity (2)"
        );
        t.backend().invoke_confirm_dialog("Mine".into());
        assert!(matches!(t.request(), Request::SaveProfile { name, .. } if name == "Mine"));

        t.backend().invoke_reset_to_flat();
        assert_eq!(t.backend().get_dialog(), Dialog::Discard);
        t.backend().invoke_confirm_dialog("".into());
        assert_eq!(t.request(), select(factory::FLAT));
        t.backend().invoke_assign_profile(1, 3);
        let assign = Request::AssignProfile {
            device: "buds".into(),
            profile: Some(factory::FLAT.into()),
        };
        assert_eq!(t.request(), assign);
    }

    #[test]
    fn every_factory_preset_is_taken_over_unchanged() {
        let mut t = Connected::new();
        for factory in factory::presets() {
            t.state.profile = Some(factory.id.clone());
            t.state.preset = factory.preset.clone();
            t.report(0);
            let m = t.app.model.borrow();
            assert_eq!(m.preset(), factory.preset, "{}", factory.id);
            assert!(m.auto_preamp && !m.has_unsaved_work(), "{}", factory.id);
            assert!(m.filters.len() <= MAX_BANDS);
            // Names of copies must be valid file names.
            assert!(!m.suggested_name().contains('/'));
        }
    }

    #[test]
    fn factory_presets_are_listed_before_the_engine_runs_and_translated() {
        let (ui, _app) = start(Language::English);
        let backend = Backend::get(&ui);
        let name = |i| backend.get_factory_presets().row_data(i).unwrap();
        assert_eq!(name(2), "Bass Boost");
        backend.invoke_set_language(1);
        assert_eq!(name(2), "Bas Güçlendirme");
        assert_eq!(backend.get_profiles().row_data(2).unwrap(), name(2));
    }

    #[test]
    fn a_new_profile_can_be_named_in_the_dialog() {
        let mut t = Connected::new();
        t.state.profile = None;
        t.report(0);
        t.backend().invoke_save_profile();
        let find = |label: &str| {
            ElementHandle::find_by_accessible_label(&t.ui, label)
                .find(|e| {
                    e.accessible_role() == Some(i_slint_backend_testing::AccessibleRole::Button)
                })
                .unwrap_or_else(|| panic!("no element {label}"))
        };
        // Nothing happens without a name.
        find("Save").invoke_accessible_default_action();
        assert!(t.requests.try_recv().is_err());
        enter(&t.ui, "Profile name", "Yeni");
        find("Save").invoke_accessible_default_action();
        let Request::SaveProfile { name, .. } = t.request() else {
            panic!("expected a saved profile");
        };
        assert_eq!(name, "Yeni");
    }

    #[test]
    fn effects_are_edited_and_sent() {
        let t = Connected::new();
        let backend = t.backend();
        let sent = || match t.request() {
            Request::SetPreset { preset } => preset.effects,
            other => panic!("{other:?}"),
        };
        backend.invoke_set_bass_enabled(true);
        assert!(sent().bass.enabled);
        backend.invoke_set_bass_gain(99.0);
        assert_eq!(sent().bass.gain_db, 18.0);
        assert!(backend.get_auto_preamp() || backend.get_preamp() == -1.0);

        backend.invoke_set_stereo_width(150.0);
        assert_eq!(sent().stereo.width, 1.5);
        assert_eq!(backend.get_stereo_width(), 150.0);

        backend.invoke_set_crossfeed_preset(2);
        let crossfeed = sent().crossfeed;
        assert!(crossfeed.enabled);
        assert_eq!((crossfeed.freq, crossfeed.feed_db), (650.0, 9.5));
        assert_eq!(backend.get_crossfeed_preset(), 2);
        backend.invoke_set_crossfeed_freq(800.0);
        assert_eq!(sent().crossfeed.freq, 800.0);
        assert_eq!(backend.get_crossfeed_preset(), -1);

        backend.invoke_select_impulse(1);
        let convolver = sent().convolver;
        assert!(convolver.enabled);
        assert_eq!(convolver.impulse.as_deref(), Some("Room"));
        assert_eq!(backend.get_impulse(), 1);
        backend.set_dialog(Dialog::DeleteImpulse);
        backend.invoke_confirm_dialog("".into());
        let delete = Request::DeleteImpulse {
            name: "Room".into(),
        };
        assert_eq!(t.request(), delete);
        t.app.import_impulse(Path::new("/tmp/a.wav"));
        let import = Request::ImportImpulse {
            path: "/tmp/a.wav".into(),
        };
        assert_eq!(t.request(), import);
    }

    #[test]
    fn a_deleted_impulse_response_is_shown_as_missing() {
        let mut t = Connected::new();
        t.state.preset.effects.convolver.impulse = Some("Room".into());
        t.report(0);
        assert_eq!(t.backend().get_impulse(), 1);
        t.state.impulses.pop();
        // Even if the sound itself is not taken over.
        t.report(7);
        assert_eq!(t.backend().get_impulse(), -1);
        assert_eq!(t.backend().get_impulse_name(), "Room");
    }

    #[test]
    fn the_graphic_equalizer_is_drawn_with_the_pointer() {
        let (ui, app) = start(Language::English);
        let backend = Backend::get(&ui);
        backend.invoke_graphic_resized(1000.0, 300.0);
        backend.invoke_set_graphic_enabled(true);
        // Ten bands of 100 pixels; 10 pixels are 1 dB.
        let gains = || app.model.borrow().effects.graphic.gains.clone();
        backend.invoke_graphic_pressed(250.0, 90.0);
        backend.invoke_graphic_dragged(655.0, 100.0);
        backend.invoke_graphic_released();
        backend.invoke_graphic_dragged(655.0, 0.0);
        assert_eq!(gains()[..4], [0.0, 0.0, 5.0, 0.0]);
        assert_eq!(backend.get_graphic_selected(), 2);
        assert_eq!(backend.get_graphic_current().label, "125");
        // The preamp makes room for it, and the graph of the other page shows it.
        assert!((backend.get_preamp() + 5.0).abs() < 0.05);

        backend.invoke_set_graphic_mode(2);
        backend.invoke_graphic_pressed(50.0, 150.0);
        backend.invoke_graphic_dragged(450.0, 110.0);
        backend.invoke_graphic_released();
        assert_eq!(gains()[..5], [0.0, 1.0, 2.0, 3.0, 4.0]);

        backend.invoke_set_graphic_layout(1);
        assert_eq!(backend.get_graphic_bands().row_count(), 31);
        assert_eq!(backend.get_graphic_current().label, "500");
        backend.invoke_set_graphic_mode(1);
        backend.invoke_set_graphic_gain(30, 6.0);
        assert!(gains()[30] == 6.0 && gains()[29] > 4.0 && gains()[20] == 0.0);
        backend.invoke_set_graphic_gain(31, 6.0);
        backend.invoke_select_graphic_band(99);
        assert_eq!(backend.get_graphic_selected(), 30);
        backend.invoke_reset_graphic();
        assert_eq!(backend.get_preamp(), 0.0);

        // Resetting the parametric bands leaves the effects alone.
        backend.invoke_set_graphic_gain(3, 2.0);
        backend.invoke_reset_bands();
        assert!(app.model.borrow().effects.graphic.enabled);
        assert!(backend.get_auto_preamp() && backend.get_preamp() < -1.0);
    }

    #[test]
    fn json_and_csv_presets_are_imported_without_touching_the_effects() {
        let (ui, app) = start(Language::English);
        let backend = Backend::get(&ui);
        backend.invoke_set_crossfeed_preset(0);
        let dir = tempfile::tempdir().unwrap();
        let import = |name: &str, text: &str| {
            let path = dir.path().join(name);
            fs::write(&path, text).unwrap();
            pollster::block_on(app.import_preset(&path));
            (backend.get_notice(), app.model.borrow().filters.len())
        };
        let json =
            r#"{"preamp": -3.0, "filters": [{"type": "PEAKING", "fc": 90, "q": 1, "gain": 3}]}"#;
        assert_eq!(import("a.json", json), (Notice::Imported, 1));
        assert!(backend.get_auto_preamp());
        let csv = "type,fc,gain,q\nPK,90,3,1\nLSC,100,2,0.7\n";
        assert_eq!(import("a.csv", csv), (Notice::Imported, 2));
        let response = "frequency,raw\n20,1\n";
        assert_eq!(import("b.csv", response), (Notice::IsResponse, 2));
        assert_eq!(import("b.json", "{"), (Notice::NoFiltersFound, 2));
        assert!(app.model.borrow().effects.crossfeed.enabled);
    }

    #[test]
    fn the_tray_follows_the_application_and_controls_it() {
        let mut t = Connected::new();
        let (states, shown) = mpsc::channel();
        *t.app.tray.borrow_mut() = Some(Tray {
            states,
            shown: tray::State::default(),
        });
        t.report(0);
        let state = shown.try_recv().unwrap();
        assert!(state.is_window_visible && state.is_connected && state.enabled);
        assert_eq!(state.profile.as_deref(), Some("B"));
        assert_eq!(state.texts.quit, "Quit");
        t.report(0);
        assert!(shown.try_recv().is_err(), "nothing has changed");

        t.app.handle_command(Command::SetEnabled(false));
        assert_eq!(t.request(), Request::SetEnabled { enabled: false });
        assert!(!t.backend().get_dsp_enabled());
        assert!(!shown.try_recv().unwrap().enabled);
        t.app.handle_command(Command::SelectProfile("A".into()));
        assert_eq!(t.request(), Request::SelectProfile { name: "A".into() });

        // Without a tray, a hidden window would be lost. Closing then means quitting.
        t.app.handle_command(Command::TrayAvailable(true));
        assert!(t.backend().get_tray_available());
        t.app.close_window();
        assert!(!shown.try_recv().unwrap().is_window_visible);

        // Unsaved changes bring the window back, because there is a question to answer.
        t.state.modified = true;
        t.state.enabled = false;
        t.report(2);
        t.app.handle_command(Command::SelectProfile("A".into()));
        assert!(t.requests.try_recv().is_err());
        assert_eq!(t.backend().get_dialog(), Dialog::Discard);
        assert!(t.app.model.borrow().is_visible);
        t.app.handle_command(Command::ToggleWindow);
        assert!(!t.app.model.borrow().is_visible);
    }
}
