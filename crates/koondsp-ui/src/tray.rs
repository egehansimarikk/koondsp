// SPDX-License-Identifier: GPL-3.0-or-later
//! Icon in the system tray, as a StatusNotifierItem over D-Bus. Works on Wayland and X11.
//!
//! The tray knows nothing about the rest of the application. It shows the [`State`] it is given
//! and reports what the user does as [`Command`]s.

use std::{sync::mpsc, thread};

use ksni::{
    Icon, OfflineReason, ToolTip, Tray,
    blocking::TrayMethods,
    menu::{CheckmarkItem, MenuItem, RadioGroup, RadioItem, StandardItem, SubMenu},
};
use resvg::{
    tiny_skia::{Pixmap, Transform},
    usvg,
};

use crate::autostart;

const LOGO: &str = include_str!("../../../assets/icons/io.github.egehansimarikk.koondsp.svg");
/// Sizes that panels commonly use, in pixels.
const ICON_SIZES: [u32; 5] = [22, 24, 32, 48, 64];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Brings the window to the user.
    ShowWindow,
    ToggleWindow,
    SetEnabled(bool),
    SelectProfile(String),
    Quit,
    /// Whether the desktop has a place for the icon.
    TrayAvailable(bool),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct State {
    pub is_window_visible: bool,
    /// Without the daemon there is nothing to switch.
    pub is_connected: bool,
    pub enabled: bool,
    pub profiles: Vec<String>,
    pub factory: Vec<FactoryEntry>,
    /// Name of a profile or id of a factory preset.
    pub profile: Option<String>,
    pub texts: Texts,
}

impl State {
    /// What to call the profile in use.
    fn profile_name(&self) -> Option<&String> {
        let profile = self.profile.as_ref()?;
        let factory = self.factory.iter().find(|f| f.id == *profile);
        Some(factory.map_or(profile, |f| &f.name))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FactoryEntry {
    pub id: String,
    pub name: String,
}

/// Texts in the language of the interface.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Texts {
    pub show: String,
    pub hide: String,
    pub enabled: String,
    pub bypassed: String,
    pub profile: String,
    pub factory: String,
    pub quit: String,
}

/// Shows the icon from a background thread, so that a slow panel cannot hold up the interface.
/// Returns where to send changes. The icon disappears together with the application.
pub fn start(commands: async_channel::Sender<Command>) -> mpsc::Sender<State> {
    let (sender, states) = mpsc::channel::<State>();
    thread::spawn(move || {
        let Ok(state) = states.recv() else { return };
        // If there is no tray yet, `watcher_offline` corrects this at once.
        let _ = commands.send_blocking(Command::TrayAvailable(true));
        let item = Item {
            state,
            commands: commands.clone(),
            active_icon: render_logo(true),
            bypassed_icon: render_logo(false),
        };
        // The panel may start later than this application, or be restarted.
        let item = item
            .assume_sni_available(true)
            // A sandbox does not allow it, and nobody needs it.
            .disable_dbus_name(autostart::is_flatpak());
        match item.spawn() {
            Ok(handle) => {
                while let Ok(state) = states.recv() {
                    handle.update(|item| item.state = state);
                }
            }
            Err(e) => {
                eprintln!("koondsp-ui: no tray icon: {e}");
                let _ = commands.send_blocking(Command::TrayAvailable(false));
            }
        }
    });
    sender
}

struct Item {
    state: State,
    commands: async_channel::Sender<Command>,
    active_icon: Vec<Icon>,
    bypassed_icon: Vec<Icon>,
}

impl Item {
    fn send(&self, command: Command) {
        // Fails only while the application is closing.
        let _ = self.commands.try_send(command);
    }
}

impl Tray for Item {
    fn id(&self) -> String {
        "io.github.egehansimarikk.koondsp".into()
    }

    fn title(&self) -> String {
        "Kōon DSP".into()
    }

    // An icon name would only work where the application is installed.
    fn icon_pixmap(&self) -> Vec<Icon> {
        if self.state.enabled {
            self.active_icon.clone()
        } else {
            self.bypassed_icon.clone()
        }
    }

    fn tool_tip(&self) -> ToolTip {
        let texts = &self.state.texts;
        let description = if self.state.enabled {
            self.state.profile_name().unwrap_or(&texts.enabled)
        } else {
            &texts.bypassed
        };
        ToolTip {
            title: self.title(),
            description: escape_markup(description),
            ..ToolTip::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.send(Command::ToggleWindow);
    }

    fn watcher_online(&self) {
        self.send(Command::TrayAvailable(true));
    }

    fn watcher_offline(&self, _reason: OfflineReason) -> bool {
        self.send(Command::TrayAvailable(false));
        // Keeps waiting for it to come back.
        true
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let State {
            is_window_visible,
            is_connected,
            enabled,
            profiles,
            factory,
            profile,
            texts,
        } = &self.state;
        let enabled = *enabled;
        let group = |names: Vec<&String>, current: Option<usize>, select: fn(&mut Self, usize)| {
            MenuItem::from(RadioGroup {
                selected: current.unwrap_or(usize::MAX),
                select: Box::new(select),
                options: names
                    .into_iter()
                    .map(|name| RadioItem {
                        label: escape_label(name),
                        ..Default::default()
                    })
                    .collect(),
            })
        };
        let mut choices = Vec::new();
        if !profiles.is_empty() {
            let current = profiles.iter().position(|p| Some(p) == profile.as_ref());
            choices.push(group(profiles.iter().collect(), current, |item, index| {
                if let Some(name) = item.state.profiles.get(index) {
                    item.send(Command::SelectProfile(name.clone()));
                }
            }));
            choices.push(MenuItem::Separator);
        }
        // Serves as a heading.
        choices.push(
            StandardItem {
                label: escape_label(&texts.factory),
                enabled: false,
                ..Default::default()
            }
            .into(),
        );
        let current = factory.iter().position(|f| Some(&f.id) == profile.as_ref());
        let names = factory.iter().map(|f| &f.name).collect();
        choices.push(group(names, current, |item, index| {
            if let Some(factory) = item.state.factory.get(index) {
                item.send(Command::SelectProfile(factory.id.clone()));
            }
        }));
        vec![
            StandardItem {
                label: escape_label(if *is_window_visible {
                    &texts.hide
                } else {
                    &texts.show
                }),
                activate: Box::new(|item: &mut Self| item.send(Command::ToggleWindow)),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            CheckmarkItem {
                label: escape_label(&texts.enabled),
                enabled: *is_connected,
                checked: enabled,
                activate: Box::new(move |item: &mut Self| {
                    item.send(Command::SetEnabled(!enabled));
                }),
                ..Default::default()
            }
            .into(),
            SubMenu {
                label: escape_label(&texts.profile),
                enabled: *is_connected,
                submenu: choices,
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: escape_label(&texts.quit),
                activate: Box::new(|item: &mut Self| item.send(Command::Quit)),
                ..Default::default()
            }
            .into(),
        ]
    }
}

/// In menus, a single underscore marks the access key.
fn escape_label(text: &str) -> String {
    text.replace('_', "__")
}

fn escape_markup(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Draws the logo in all sizes, in shades of grey unless `is_active`.
fn render_logo(is_active: bool) -> Vec<Icon> {
    let logo = usvg::Tree::from_str(LOGO, &usvg::Options::default())
        .expect("the logo is part of the program");
    let render = |size: u32| {
        let mut pixmap = Pixmap::new(size, size).expect("the size is not zero");
        let scale = size as f32 / logo.size().width();
        let transform = Transform::from_scale(scale, scale);
        resvg::render(&logo, transform, &mut pixmap.as_mut());
        let pixels = pixmap.pixels().iter().flat_map(|pixel| {
            let color = pixel.demultiply();
            let [r, g, b] = [color.red(), color.green(), color.blue()];
            if is_active {
                [color.alpha(), r, g, b]
            } else {
                let grey = ((u32::from(r) * 3 + u32::from(g) * 6 + u32::from(b)) / 10) as u8;
                [color.alpha(), grey, grey, grey]
            }
        });
        Icon {
            width: size as i32,
            height: size as i32,
            data: pixels.collect(),
        }
    };
    ICON_SIZES.map(render).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(state: State) -> (Item, async_channel::Receiver<Command>) {
        let (commands, receiver) = async_channel::unbounded();
        let item = Item {
            state,
            commands,
            active_icon: render_logo(true),
            bypassed_icon: render_logo(false),
        };
        (item, receiver)
    }

    fn state() -> State {
        State {
            is_window_visible: true,
            is_connected: true,
            enabled: true,
            profiles: vec!["A".into(), "Studio_IEM".into()],
            factory: vec![FactoryEntry {
                id: "factory/rock".into(),
                name: "Rock & Metal".into(),
            }],
            profile: Some("Studio_IEM".into()),
            texts: Texts {
                show: "Show".into(),
                hide: "Hide".into(),
                ..Texts::default()
            },
        }
    }

    #[test]
    fn menu_entries_send_commands() {
        let (mut item, commands) = item(state());
        let menu = item.menu();
        let MenuItem::Standard(window) = &menu[0] else {
            panic!("{menu:?}");
        };
        assert_eq!(window.label, "Hide");
        (window.activate)(&mut item);
        let MenuItem::Checkmark(dsp) = &menu[2] else {
            panic!("{menu:?}");
        };
        assert!(dsp.checked && dsp.enabled);
        (dsp.activate)(&mut item);
        let MenuItem::SubMenu(profiles) = &menu[3] else {
            panic!("{menu:?}");
        };
        let MenuItem::RadioGroup(group) = &profiles.submenu[0] else {
            panic!("{profiles:?}");
        };
        assert_eq!(group.selected, 1);
        assert_eq!(group.options[1].label, "Studio__IEM");
        (group.select)(&mut item, 0);
        (group.select)(&mut item, 7);
        let MenuItem::RadioGroup(group) = &profiles.submenu[3] else {
            panic!("{profiles:?}");
        };
        assert_eq!(group.selected, usize::MAX);
        assert_eq!(group.options[0].label, "Rock & Metal");
        (group.select)(&mut item, 0);
        (group.select)(&mut item, 1);
        let MenuItem::Standard(quit) = &menu[5] else {
            panic!("{menu:?}");
        };
        (quit.activate)(&mut item);
        item.activate(0, 0);

        let expected = [
            Command::ToggleWindow,
            Command::SetEnabled(false),
            Command::SelectProfile("A".into()),
            Command::SelectProfile("factory/rock".into()),
            Command::Quit,
            Command::ToggleWindow,
        ];
        for command in expected {
            assert_eq!(commands.try_recv().unwrap(), command);
        }
        assert!(commands.is_empty());
    }

    #[test]
    fn factory_presets_can_be_chosen_before_any_profile_exists() {
        let (item, _commands) = item(State {
            profiles: Vec::new(),
            profile: Some("factory/rock".into()),
            ..state()
        });
        let MenuItem::SubMenu(profiles) = &item.menu()[3] else {
            panic!("no profiles");
        };
        assert!(profiles.enabled && profiles.submenu.len() == 2);
        assert!(matches!(&profiles.submenu[1], MenuItem::RadioGroup(g) if g.selected == 0));
        assert_eq!(item.tool_tip().description, "Rock &amp; Metal");
    }

    #[test]
    fn without_a_daemon_only_the_window_can_be_controlled() {
        let (item, _commands) = item(State {
            is_window_visible: false,
            is_connected: false,
            ..state()
        });
        let menu = item.menu();
        assert!(matches!(&menu[0], MenuItem::Standard(i) if i.enabled && i.label == "Show"));
        assert!(matches!(&menu[2], MenuItem::Checkmark(i) if !i.enabled));
        assert!(matches!(&menu[3], MenuItem::SubMenu(i) if !i.enabled));
        assert!(matches!(&menu[5], MenuItem::Standard(i) if i.enabled));
    }

    #[test]
    fn the_icon_is_the_logo_and_turns_grey_when_bypassed() {
        let (mut item, _commands) = item(state());
        let icons = item.icon_pixmap();
        assert_eq!(icons.len(), ICON_SIZES.len());
        let is_grey = |icon: &Icon| icon.data.chunks(4).all(|p| p[1] == p[2] && p[2] == p[3]);
        for icon in &icons {
            assert_eq!(icon.data.len() as i32, icon.width * icon.height * 4);
            // The corners are transparent, the middle is not.
            let alpha = |x: i32, y: i32| icon.data[((y * icon.width + x) * 4) as usize];
            assert_eq!(alpha(0, 0), 0);
            assert_eq!(alpha(icon.width / 2, icon.height / 2), 255);
            assert!(!is_grey(icon));
        }
        item.state.enabled = false;
        assert!(item.icon_pixmap().iter().all(is_grey));
    }
}
