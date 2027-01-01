// SPDX-License-Identifier: GPL-3.0-or-later
//! Icon in the system tray.
//!
//! The tray knows nothing about the rest of the application. It shows the [`State`] it is given
//! and reports what the user does as [`Command`]s.

#[cfg(windows)]
mod notification_area;
#[cfg(unix)]
mod status_notifier;

use resvg::{
    tiny_skia::{Pixmap, Transform},
    usvg,
};

#[cfg(windows)]
pub use notification_area::start;
#[cfg(unix)]
pub use status_notifier::start;

const LOGO: &str = include_str!("../../../assets/icons/io.github.egehansimarikk.koondsp.svg");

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

    /// Says in a few words what happens to the sound.
    fn description(&self) -> &str {
        if self.enabled {
            self.profile_name().unwrap_or(&self.texts.enabled)
        } else {
            &self.texts.bypassed
        }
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

/// Draws the logo as rows of red, green, blue and alpha, in shades of grey unless `is_active`.
fn render_logo(size: u32, is_active: bool) -> Vec<u8> {
    let logo = usvg::Tree::from_str(LOGO, &usvg::Options::default())
        .expect("the logo is part of the program");
    let mut pixmap = Pixmap::new(size, size).expect("the size is not zero");
    let scale = size as f32 / logo.size().width();
    let transform = Transform::from_scale(scale, scale);
    resvg::render(&logo, transform, &mut pixmap.as_mut());
    let pixels = pixmap.pixels().iter().flat_map(|pixel| {
        let color = pixel.demultiply();
        let [r, g, b] = [color.red(), color.green(), color.blue()];
        if is_active {
            [r, g, b, color.alpha()]
        } else {
            let grey = ((u32::from(r) * 3 + u32::from(g) * 6 + u32::from(b)) / 10) as u8;
            [grey, grey, grey, color.alpha()]
        }
    });
    pixels.collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn state() -> State {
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
    fn the_description_names_the_sound_or_says_that_there_is_none() {
        let mut state = state();
        state.texts.bypassed = "Bypassed".into();
        assert_eq!(state.description(), "Studio_IEM");
        state.profile = Some("factory/rock".into());
        assert_eq!(state.description(), "Rock & Metal");
        state.enabled = false;
        assert_eq!(state.description(), "Bypassed");
    }

    #[test]
    fn the_logo_turns_grey_when_bypassed() {
        let is_grey = |pixels: &[u8]| pixels.chunks(4).all(|p| p[0] == p[1] && p[1] == p[2]);
        let active = render_logo(32, true);
        assert_eq!(active.len(), 32 * 32 * 4);
        assert!(!is_grey(&active));
        // The corners are transparent, the middle is not.
        assert_eq!((active[3], active[(16 * 32 + 16) * 4 + 3]), (0, 255));
        assert!(is_grey(&render_logo(32, false)));
    }
}
