// SPDX-License-Identifier: GPL-3.0-or-later
//! Connects the user interface with the equalizer model, the solver and the daemon.

use std::{
    cell::RefCell,
    fs, io,
    path::{Path, PathBuf},
    rc::Rc,
};

use koondsp_autoeq::{Alignment, Curve, Options, Target, aligned, deviation, solve};
use koondsp_core::{
    DEFAULT_SAMPLE_RATE, Filter, FilterKind, Preset, eqapo,
    response::{auto_preamp_db, chain_response_db, standard_grid},
};
use koondsp_ipc::DspState;
use slint::{ComponentHandle, Global, Model as _, ModelRc, SharedString, VecModel, Weak};

use crate::{
    AppWindow, Backend, Band, Notice, Readout, Theme, Tick,
    daemon::{Event, Link},
    plot::Axes,
    settings::{Language, Settings},
    theme::{Accent, Preset as ThemePreset},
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
    selected: Option<usize>,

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
}

impl Model {
    fn new(settings: Settings) -> Self {
        Self {
            enabled: true,
            filters: flat_bands(),
            manual_preamp: 0.0,
            auto_preamp: true,
            selected: None,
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
        }
    }

    fn preamp(&self) -> f64 {
        if self.auto_preamp {
            auto_preamp_db(&self.filters, FS)
        } else {
            self.manual_preamp
        }
    }

    fn preset(&self) -> Preset {
        Preset {
            preamp_db: self.preamp(),
            filters: self.filters.clone(),
        }
    }

    fn apply_preset(&mut self, preset: Preset) {
        self.auto_preamp = (preset.preamp_db - auto_preamp_db(&preset.filters, FS)).abs() < 0.02;
        self.manual_preamp = preset.preamp_db;
        self.filters = preset.filters;
        self.selected = None;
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
    [
        31.5, 63.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16_000.0,
    ]
    .into_iter()
    .map(|f| Filter::new(FilterKind::Peaking, f, 0.0, 1.41))
    .collect()
}

pub struct App {
    ui: Weak<AppWindow>,
    model: RefCell<Model>,
    bands: Rc<VecModel<Band>>,
    link: Option<Link>,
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
            link,
        });

        let backend = Backend::get(ui);
        backend.set_bands(ModelRc::from(app.bands.clone()));
        backend.set_version(env!("CARGO_PKG_VERSION").into());
        let accents: Vec<_> = Accent::PRESETS.iter().map(|a| a.color()).collect();
        backend.set_accent_presets(accents.as_slice().into());

        app.connect_equalizer(&backend);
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

    fn connect_equalizer(self: &Rc<Self>, backend: &Backend<'_>) {
        backend.on_set_dsp_enabled(self.edit(|m, on| m.enabled = on));
        backend.on_select_band(self.edit(|m, i: i32| {
            m.selected = usize::try_from(i).ok().filter(|i| *i < m.filters.len());
        }));
        let app = Rc::clone(self);
        backend.on_add_band(move || app.add_band());
        let remove = self.edit(|m, ()| {
            if let Some(i) = m.selected.filter(|i| *i < m.filters.len()) {
                m.filters.remove(i);
                m.selected = m.filters.len().checked_sub(1).map(|last| i.min(last));
            }
        });
        backend.on_remove_band(move || remove(()));
        let reset = self.edit(|m, ()| {
            m.apply_preset(Preset {
                preamp_db: 0.0,
                filters: flat_bands(),
            });
        });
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
                if let Some(path) = pick_file("Equalizer APO", &["txt"]).await {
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
        let Ok(mut import) = eqapo::parse(&text) else {
            return self.notify(Notice::NoFiltersFound, &name, 0);
        };
        let excess = import.preset.filters.len().saturating_sub(MAX_BANDS);
        import.preset.filters.truncate(MAX_BANDS);
        self.model.borrow_mut().apply_preset(import.preset);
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
                self.model.borrow_mut().apply_preset(solution.preset);
                self.commit();
            }
            Err(e) => {
                eprintln!("koondsp-ui: {e}");
                self.refresh();
            }
        }
    }

    fn handle_daemon_event(&self, event: Event) {
        let Some(ui) = self.ui.upgrade() else { return };
        let backend = Backend::get(&ui);
        match event {
            Event::Connected { version, has_audio } => {
                backend.set_daemon_version(version.into());
                backend.set_daemon_has_audio(has_audio);
                backend.set_daemon_connected(true);
            }
            Event::Disconnected => {
                backend.set_daemon_connected(false);
                backend.set_daemon_has_audio(false);
            }
            Event::State(state) => {
                {
                    let mut m = self.model.borrow_mut();
                    m.enabled = state.enabled;
                    // A daemon that was never configured has no filters; keep the flat bands then.
                    if state.preset != Preset::default() {
                        m.apply_preset(state.preset);
                    }
                }
                self.refresh();
            }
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
        if let Some(link) = &self.link {
            let m = self.model.borrow();
            link.send(DspState {
                enabled: m.enabled,
                preset: m.preset(),
            });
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

        m.eq = chain_response_db(&m.filters, &m.grid, FS);
        let predicted = m.predicted();
        // A range that changes under the pointer would make the dragged node run away.
        if !m.dragging {
            let curves = m.comparison.iter().flat_map(|c| [&c.measured, &c.target]);
            let levels = curves.chain(&predicted).chain([&m.eq]).flatten().copied();
            m.axes.fit(levels);
        }

        let axes = m.axes;
        let ticks = |ticks: Vec<(f64, String, bool)>| {
            let ticks: Vec<Tick> = ticks
                .into_iter()
                .map(|(position, label, major)| Tick {
                    position: position as f32,
                    label: label.into(),
                    major,
                })
                .collect();
            ModelRc::from(ticks.as_slice())
        };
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
        // Changing rows in place keeps the elements alive while something is being dragged.
        if bands.len() == self.bands.row_count() {
            for (i, band) in bands.into_iter().enumerate() {
                if self.bands.row_data(i).as_ref() != Some(&band) {
                    self.bands.set_row_data(i, band);
                }
            }
        } else {
            self.bands.set_vec(bands);
        }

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

        drop(guard);
        self.refresh_readout();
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

fn limit(value: f32, (min, max): (f64, f64)) -> f64 {
    // f32 values such as 0.1 become 0.10000000149 in f64; four decimals are plenty.
    let value = (f64::from(value) * 1e4).round() / 1e4;
    if value.is_nan() {
        min
    } else {
        value.clamp(min, max)
    }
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
}
