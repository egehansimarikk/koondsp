// SPDX-License-Identifier: GPL-3.0-or-later
//! Lets the user choose for which outputs the audio service loads the engine.
//!
//! The changes themselves are made by this program, started once more as administrator. Whatever
//! lowers the protection of the audio service or replaces an effect of the manufacturer is only
//! done after asking.

use std::{cell::RefCell, path::PathBuf, rc::Rc, sync::Arc, time::Duration};

use koondsp_windows::{
    devices,
    setup::{self, Outcome, Task},
};
use slint::{ComponentHandle, Global, ModelRc, Timer, TimerMode, VecModel, Weak};

use crate::{
    AppWindow, Backend, Dialog, Notice, SetupDevice,
    app::{App, spawn},
    update,
};

const REFRESH_INTERVAL: Duration = Duration::from_secs(2);

/// What is known about the outputs now.
#[derive(Debug, Clone, Default, PartialEq)]
struct Overview {
    devices: Vec<Entry>,
    is_unprotected: bool,
}

#[derive(Debug, Clone, PartialEq)]
struct Entry {
    id: String,
    label: String,
    is_active: bool,
    is_attached: bool,
    /// Whether Windows leaves out its effects.
    is_disabled: bool,
    /// At which rate the engine runs, if the audio service has loaded it.
    sample_rate: Option<u32>,
}

/// Windows, or what stands in for it in tests. Both functions block.
trait System: Send + Sync {
    /// `None` while the audio service does not answer.
    fn overview(&self) -> Option<Overview>;
    /// `None` if the user has declined to do it as administrator.
    fn run(&self, task: &Task) -> Result<Option<Outcome>, String>;
}

struct Windows;

impl System for Windows {
    fn overview(&self) -> Option<Overview> {
        let devices = devices::outputs().ok()?.into_iter().map(|device| {
            let status = setup::status(&device.id);
            Entry {
                is_active: device.is_default,
                is_attached: status.is_attached,
                is_disabled: status.is_disabled,
                sample_rate: status.loaded.map(|loaded| loaded.sample_rate),
                id: device.id,
                label: device.name,
            }
        });
        Some(Overview {
            devices: devices.collect(),
            is_unprotected: setup::is_unprotected(),
        })
    }

    fn run(&self, task: &Task) -> Result<Option<Outcome>, String> {
        let code = koondsp_windows::run_elevated(&task.arguments()).map_err(|e| e.to_string())?;
        Ok(code.map(|code| Outcome::from_code(code.cast_signed())))
    }
}

pub struct Setup {
    ui: Weak<AppWindow>,
    app: Rc<App>,
    system: Arc<dyn System>,
    shown: RefCell<Overview>,
    rows: Rc<VecModel<SetupDevice>>,
    /// What waits for the consent of the user.
    pending: RefCell<Option<Task>>,
    timer: Timer,
}

impl Setup {
    /// Fills the section in the settings and keeps it up to date.
    pub fn start(ui: &AppWindow, app: &Rc<App>, program: PathBuf) {
        let setup = Self::new(ui, app, Arc::new(Windows));
        let backend = Backend::get(ui);
        if let Some(uninstaller) = update::uninstaller(&program) {
            backend.set_setup_can_uninstall(true);
            backend.on_uninstall(move || match koondsp_windows::open(&uninstaller) {
                // It cannot remove a program that runs.
                Ok(()) => crate::app::quit(),
                Err(e) => eprintln!("koondsp-ui: cannot start the uninstaller: {e}"),
            });
        }
        let refreshing = Rc::clone(&setup);
        let refresh = move || {
            let setup = Rc::clone(&refreshing);
            spawn(async move { setup.refresh().await });
        };
        refresh();
        setup
            .timer
            .start(TimerMode::Repeated, REFRESH_INTERVAL, refresh);
    }

    fn new(ui: &AppWindow, app: &Rc<App>, system: Arc<dyn System>) -> Rc<Self> {
        let setup = Rc::new(Self {
            ui: ui.as_weak(),
            app: Rc::clone(app),
            system,
            shown: RefCell::default(),
            rows: Rc::default(),
            pending: RefCell::default(),
            timer: Timer::default(),
        });
        let backend = Backend::get(ui);
        backend.set_on_windows(true);
        backend.set_setup_devices(ModelRc::from(setup.rows.clone()));
        let this = Rc::clone(&setup);
        backend.on_setup_attach(move |index| {
            if let Some(task) = this.attach(index) {
                let this = Rc::clone(&this);
                spawn(async move { this.run(task).await });
            }
        });
        let this = Rc::clone(&setup);
        backend.on_setup_restore(move |index| {
            // Every output, if there is no such row.
            let device = this.device(index).map(|entry| entry.id);
            let this = Rc::clone(&this);
            spawn(async move { this.run(Task::Restore { device }).await });
        });
        let this = Rc::clone(&setup);
        backend.on_setup_confirmed(move |dialog| {
            if let Some(task) = this.consent(dialog) {
                let this = Rc::clone(&this);
                spawn(async move { this.run(task).await });
            }
        });
        setup
    }

    fn device(&self, index: i32) -> Option<Entry> {
        let index = usize::try_from(index).ok()?;
        self.shown.borrow().devices.get(index).cloned()
    }

    /// What to do for this output now. Asks the user first if the audio service is still protected.
    fn attach(&self, index: i32) -> Option<Task> {
        let task = Task::Attach {
            device: self.device(index)?.id,
            allow_unsigned: false,
            replace: false,
        };
        if self.shown.borrow().is_unprotected {
            return Some(task);
        }
        self.ask(task, Dialog::AllowUnsigned);
        None
    }

    fn ask(&self, task: Task, dialog: Dialog) {
        *self.pending.borrow_mut() = Some(task);
        self.app.show_dialog(dialog);
    }

    /// The task that the user has just agreed to.
    fn consent(&self, dialog: Dialog) -> Option<Task> {
        let mut task = self.pending.borrow_mut().take()?;
        if let Task::Attach {
            allow_unsigned,
            replace,
            ..
        } = &mut task
        {
            match dialog {
                Dialog::AllowUnsigned => *allow_unsigned = true,
                Dialog::ReplaceEffect => *replace = true,
                _ => return None,
            }
        }
        Some(task)
    }

    async fn run(&self, task: Task) {
        let Some(ui) = self.ui.upgrade() else { return };
        let backend = Backend::get(&ui);
        if backend.get_setup_busy() {
            return;
        }
        backend.set_setup_busy(true);
        let (system, running) = (Arc::clone(&self.system), task.clone());
        let result = blocking::unblock(move || system.run(&running)).await;
        backend.set_setup_busy(false);
        self.report(task, result);
        self.refresh().await;
    }

    fn report(&self, task: Task, result: Result<Option<Outcome>, String>) {
        let is_restoring = matches!(task, Task::Restore { .. });
        let (notice, detail) = match result {
            // Nobody needs to be told what they have just decided.
            Ok(None) => return,
            Ok(Some(Outcome::Done)) if is_restoring => (Notice::SetupRestored, String::new()),
            Ok(Some(Outcome::Done)) => (Notice::SetupDone, String::new()),
            Ok(Some(Outcome::NotLoaded)) => (Notice::SetupNotLoaded, String::new()),
            Ok(Some(Outcome::RolledBack)) => (Notice::SetupRolledBack, String::new()),
            Ok(Some(Outcome::Occupied)) => return self.ask(task, Dialog::ReplaceEffect),
            Ok(Some(Outcome::Failed(error))) => (Notice::SetupFailed, error.message()),
            Err(e) => (Notice::SetupFailed, e),
        };
        self.app.notify(notice, &detail, 0);
    }

    async fn refresh(&self) {
        let system = Arc::clone(&self.system);
        let Some(overview) = blocking::unblock(move || system.overview()).await else {
            return;
        };
        let Some(ui) = self.ui.upgrade() else { return };
        // Replacing unchanged rows would disturb the keyboard focus.
        if *self.shown.borrow() == overview {
            return;
        }
        let rows = overview.devices.iter().map(|entry| SetupDevice {
            label: entry.label.as_str().into(),
            active: entry.is_active,
            attached: entry.is_attached,
            disabled: entry.is_disabled,
            rate: entry.sample_rate.map_or(0.0, |rate| rate as f32 / 1000.0),
        });
        self.rows.set_vec(rows.collect::<Vec<_>>());
        Backend::get(&ui).set_setup_unprotected(overview.is_unprotected);
        *self.shown.borrow_mut() = overview;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{Language, Settings};
    use slint::Model;
    use std::sync::Mutex;

    const DEVICE: &str = "{7b9c1c72-29fe-4f96-a6b3-115ee29a9cc4}";

    #[derive(Default)]
    struct Fake {
        overview: Mutex<Overview>,
        answers: Mutex<Vec<Result<Option<Outcome>, String>>>,
        tasks: Mutex<Vec<Task>>,
    }

    impl System for Fake {
        fn overview(&self) -> Option<Overview> {
            Some(self.overview.lock().unwrap().clone())
        }

        fn run(&self, task: &Task) -> Result<Option<Outcome>, String> {
            self.tasks.lock().unwrap().push(task.clone());
            self.answers.lock().unwrap().remove(0)
        }
    }

    struct Test {
        ui: AppWindow,
        setup: Rc<Setup>,
        system: Arc<Fake>,
    }

    impl Test {
        fn new(is_unprotected: bool) -> Self {
            i_slint_backend_testing::init_no_event_loop();
            let ui = AppWindow::new().unwrap();
            let settings = Settings {
                language: Language::English,
                ..Settings::default()
            };
            let app = App::start(&ui, settings, None);
            let system = Arc::new(Fake::default());
            *system.overview.lock().unwrap() = Overview {
                devices: vec![Entry {
                    id: DEVICE.into(),
                    label: "Speakers".into(),
                    is_active: true,
                    is_attached: false,
                    is_disabled: false,
                    sample_rate: None,
                }],
                is_unprotected,
            };
            let setup = Setup::new(&ui, &app, Arc::clone(&system) as Arc<dyn System>);
            pollster::block_on(setup.refresh());
            Self { ui, setup, system }
        }

        fn run(&self, task: Task, answer: Result<Option<Outcome>, String>) -> Notice {
            self.system.answers.lock().unwrap().push(answer);
            Backend::get(&self.ui).set_notice(Notice::None);
            pollster::block_on(self.setup.run(task));
            Backend::get(&self.ui).get_notice()
        }
    }

    fn attach(allow_unsigned: bool, replace: bool) -> Task {
        Task::Attach {
            device: DEVICE.into(),
            allow_unsigned,
            replace,
        }
    }

    #[test]
    fn nothing_is_weakened_or_replaced_without_consent() {
        let t = Test::new(false);
        let backend = Backend::get(&t.ui);
        assert_eq!(t.setup.attach(0), None);
        assert_eq!(backend.get_dialog(), Dialog::AllowUnsigned);
        assert!(t.system.tasks.lock().unwrap().is_empty());
        let task = t.setup.consent(Dialog::AllowUnsigned).unwrap();
        assert_eq!(task, attach(true, false));
        // One consent is good for one attempt.
        assert_eq!(t.setup.consent(Dialog::AllowUnsigned), None);

        assert_eq!(t.run(task, Ok(Some(Outcome::Occupied))), Notice::None);
        assert_eq!(backend.get_dialog(), Dialog::ReplaceEffect);
        let task = t.setup.consent(Dialog::ReplaceEffect).unwrap();
        assert_eq!(task, attach(true, true));
        assert_eq!(t.run(task, Ok(Some(Outcome::Done))), Notice::SetupDone);
        let tasks = t.system.tasks.lock().unwrap();
        assert_eq!(*tasks, [attach(true, false), attach(true, true)]);
    }

    #[test]
    fn an_audio_service_without_protection_needs_no_second_consent() {
        let t = Test::new(true);
        assert_eq!(t.setup.attach(0), Some(attach(false, false)));
        assert_eq!(t.setup.attach(1), None);
        assert_eq!(t.setup.attach(-1), None);
        assert_eq!(Backend::get(&t.ui).get_dialog(), Dialog::None);
    }

    #[test]
    fn results_are_reported_and_shown() {
        let t = Test::new(true);
        let restore = || Task::Restore { device: None };
        for (task, answer, expected) in [
            (attach(false, false), Ok(None), Notice::None),
            (
                attach(false, false),
                Ok(Some(Outcome::NotLoaded)),
                Notice::SetupNotLoaded,
            ),
            (
                attach(false, false),
                Ok(Some(Outcome::RolledBack)),
                Notice::SetupRolledBack,
            ),
            (restore(), Ok(Some(Outcome::Done)), Notice::SetupRestored),
            (restore(), Err("broken".into()), Notice::SetupFailed),
        ] {
            assert_eq!(t.run(task, answer), expected);
            assert!(!Backend::get(&t.ui).get_setup_busy());
        }
        assert_eq!(Backend::get(&t.ui).get_notice_detail(), "broken");

        {
            let mut overview = t.system.overview.lock().unwrap();
            overview.devices[0].is_attached = true;
            overview.devices[0].sample_rate = Some(44_100);
        }
        t.run(attach(false, false), Ok(Some(Outcome::Done)));
        let row = t.setup.rows.row_data(0).unwrap();
        assert!(row.attached && row.active);
        assert_eq!(row.rate, 44.1);
    }

    #[test]
    fn effects_turned_off_in_windows_are_shown_and_can_be_turned_on() {
        let t = Test::new(true);
        {
            let mut overview = t.system.overview.lock().unwrap();
            overview.devices[0].is_attached = true;
            overview.devices[0].is_disabled = true;
        }
        pollster::block_on(t.setup.refresh());
        let row = t.setup.rows.row_data(0).unwrap();
        assert!(row.attached && row.disabled);
        assert_eq!(t.setup.attach(0), Some(attach(false, false)));
    }
}
