// SPDX-License-Identifier: GPL-3.0-or-later
//! The icon in the notification area of Windows.

use std::{
    cell::RefCell,
    sync::{Arc, mpsc},
    thread,
};

use tray_icon::{
    Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    menu::{CheckMenuItem, IsMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu},
};

use super::{Command, State, render_logo};

const ICON_SIZE: u32 = 32;

const WINDOW: &str = "window";
const ENABLED: &str = "enabled";
const QUIT: &str = "quit";
/// Followed by the name of a profile or the id of a factory preset.
const PROFILE: &str = "profile:";

thread_local! {
    /// Belongs to the thread of the event loop, which passes on the messages of Windows.
    static ITEM: RefCell<Option<Item>> = const { RefCell::new(None) };
}

/// Shows the icon once the event loop runs. Returns where to send changes. The icon disappears
/// together with the application.
pub fn start(commands: async_channel::Sender<Command>) -> mpsc::Sender<State> {
    let (sender, states) = mpsc::channel::<State>();
    thread::spawn(move || {
        while let Ok(state) = states.recv() {
            let commands = commands.clone();
            let shown = slint::invoke_from_event_loop(move || {
                ITEM.with_borrow_mut(|item| show(item, state, &commands));
            });
            if shown.is_err() {
                return;
            }
        }
    });
    sender
}

struct Item {
    icon: TrayIcon,
    state: State,
}

fn show(item: &mut Option<Item>, state: State, commands: &async_channel::Sender<Command>) {
    let result = match item {
        Some(item) => {
            item.state = state;
            item.refresh()
        }
        None => create(state, commands).map(|new| *item = Some(new)),
    };
    if let Err(e) = result {
        eprintln!("koondsp-ui: no tray icon: {e}");
    }
}

fn create(
    state: State,
    commands: &async_channel::Sender<Command>,
) -> Result<Item, Box<dyn std::error::Error>> {
    let clicked = commands.clone();
    TrayIconEvent::set_event_handler(Some(move |event| {
        // A double click consists of two of these, which must not undo each other.
        if let TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } = event
        {
            let _ = clicked.try_send(Command::ShowWindow);
        }
    }));
    let chosen = commands.clone();
    MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
        let chosen = chosen.clone();
        // The menu is still in use now.
        let _ = slint::invoke_from_event_loop(move || {
            ITEM.with_borrow(|item| {
                let Some(item) = item else { return };
                if let Some(command) = command(&event.id.0, &item.state) {
                    let _ = chosen.try_send(command);
                }
                // Windows has moved the check mark, which may not be what happens.
                if let Err(e) = item.refresh() {
                    eprintln!("koondsp-ui: cannot update the tray icon: {e}");
                }
            });
        });
    })));
    let icon = TrayIconBuilder::new()
        .with_menu_on_left_click(false)
        .build()?;
    let item = Item { icon, state };
    item.refresh()?;
    let _ = commands.try_send(Command::TrayAvailable(true));
    Ok(item)
}

impl Item {
    fn refresh(&self) -> Result<(), Box<dyn std::error::Error>> {
        let logo = render_logo(ICON_SIZE, self.state.enabled);
        let icon = Icon::from_rgba(logo, ICON_SIZE, ICON_SIZE)?;
        self.icon.set_icon(Some(icon))?;
        let text = format!("Kōon DSP\n{}", self.state.description());
        // Windows shows no more.
        let text: String = text.chars().take(120).collect();
        self.icon.set_tooltip(Some(text))?;
        self.icon.set_menu(Some(Box::new(menu(&self.state)?)));
        Ok(())
    }
}

/// What the entry with this id does.
fn command(id: &str, state: &State) -> Option<Command> {
    match id {
        WINDOW => Some(Command::ToggleWindow),
        ENABLED => Some(Command::SetEnabled(!state.enabled)),
        QUIT => Some(Command::Quit),
        _ => {
            let profile = id.strip_prefix(PROFILE)?;
            Some(Command::SelectProfile(profile.into()))
        }
    }
}

/// In menus, a single ampersand marks the access key.
fn escape(text: &str) -> String {
    text.replace('&', "&&")
}

fn menu(state: &State) -> Result<Menu, tray_icon::menu::Error> {
    let State {
        is_window_visible,
        is_connected,
        enabled,
        profiles,
        factory,
        profile,
        texts,
    } = state;
    let choice = |id: &str, name: &str| {
        let is_current = profile.as_deref() == Some(id);
        let id = format!("{PROFILE}{id}");
        CheckMenuItem::with_id(id, escape(name), true, is_current, None)
    };
    let submenu = Submenu::new(escape(&texts.profile), *is_connected);
    for name in profiles {
        submenu.append(&choice(name, name))?;
    }
    if !profiles.is_empty() {
        submenu.append(&PredefinedMenuItem::separator())?;
    }
    // Serves as a heading.
    submenu.append(&MenuItem::new(escape(&texts.factory), false, None))?;
    for entry in factory {
        submenu.append(&choice(&entry.id, &entry.name))?;
    }

    let window = if *is_window_visible {
        &texts.hide
    } else {
        &texts.show
    };
    let menu = Menu::new();
    let items: [&dyn IsMenuItem; 6] = [
        &MenuItem::with_id(WINDOW, escape(window), true, None),
        &PredefinedMenuItem::separator(),
        &CheckMenuItem::with_id(
            ENABLED,
            escape(&texts.enabled),
            *is_connected,
            *enabled,
            None,
        ),
        &submenu,
        &PredefinedMenuItem::separator(),
        &MenuItem::with_id(QUIT, escape(&texts.quit), true, None),
    ];
    menu.append_items(&items)?;
    Ok(menu)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tray::tests::state;
    use tray_icon::menu::MenuItemKind;

    #[test]
    fn the_menu_shows_the_state_and_its_entries_have_commands() {
        let state = state();
        let items = menu(&state).unwrap().items();
        let MenuItemKind::MenuItem(window) = &items[0] else {
            panic!("no window");
        };
        assert_eq!(window.text(), "Hide");
        assert_eq!(command(&window.id().0, &state), Some(Command::ToggleWindow));
        let MenuItemKind::Check(dsp) = &items[2] else {
            panic!("no switch");
        };
        assert!(dsp.is_checked() && dsp.is_enabled());
        assert_eq!(
            command(&dsp.id().0, &state),
            Some(Command::SetEnabled(false))
        );
        let MenuItemKind::Submenu(profiles) = &items[3] else {
            panic!("no profiles");
        };
        let profiles = profiles.items();
        let choices: Vec<_> = profiles
            .iter()
            .filter_map(|item| item.as_check_menuitem())
            .map(|item| {
                (
                    item.text(),
                    item.is_checked(),
                    command(&item.id().0, &state),
                )
            })
            .collect();
        let select = |name: &str| Some(Command::SelectProfile(name.into()));
        assert_eq!(
            choices,
            [
                ("A".into(), false, select("A")),
                ("Studio_IEM".into(), true, select("Studio_IEM")),
                ("Rock && Metal".into(), false, select("factory/rock")),
            ]
        );
        assert_eq!(command(&items[5].id().0, &state), Some(Command::Quit));
        assert_eq!(command("other", &state), None);
    }

    #[test]
    fn without_a_session_only_the_window_can_be_controlled() {
        let state = State {
            is_connected: false,
            profiles: Vec::new(),
            ..state()
        };
        let items = menu(&state).unwrap().items();
        assert!(matches!(&items[2], MenuItemKind::Check(i) if !i.is_enabled()));
        assert!(matches!(&items[3], MenuItemKind::Submenu(i) if !i.is_enabled()));
        assert!(matches!(&items[5], MenuItemKind::MenuItem(i) if i.is_enabled()));
    }
}
