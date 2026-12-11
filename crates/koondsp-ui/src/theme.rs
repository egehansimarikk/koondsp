// SPDX-License-Identifier: GPL-3.0-or-later
//! Material 3 color schemes, derived from a source color with Google's HCT algorithm.

use std::fmt;

use material_colors::{
    color::Rgb, dynamic_color::Variant, palette::TonalPalette, theme::ThemeBuilder,
};
use serde::{Deserialize, Serialize};
use slint::Color;

use crate::Scheme;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Preset {
    #[default]
    #[serde(rename = "dark")]
    MaterialDark,
    #[serde(rename = "light")]
    MaterialLight,
    #[serde(rename = "midnight")]
    KoonMidnight,
    #[serde(rename = "amoled")]
    Amoled,
    #[serde(rename = "amber")]
    StudioAmber,
}

impl Preset {
    /// In the order of the tiles on the settings page.
    pub const ALL: [Self; 5] = [
        Self::MaterialDark,
        Self::MaterialLight,
        Self::KoonMidnight,
        Self::Amoled,
        Self::StudioAmber,
    ];

    pub const fn is_dark(self) -> bool {
        !matches!(self, Self::MaterialLight)
    }

    /// Computes all color roles. `accent` replaces the preset's own source color but leaves
    /// the character of its surfaces alone.
    pub fn scheme(self, accent: Option<Accent>) -> Scheme {
        let (source, variant) = match self {
            Self::MaterialDark | Self::MaterialLight | Self::Amoled => {
                (0x67_50a4, Variant::TonalSpot)
            }
            Self::KoonMidnight => (0x4b_4de8, Variant::TonalSpot),
            Self::StudioAmber => (0xff_b000, Variant::Vibrant),
        };
        let source = accent.map_or(Rgb::from_u32(source), |a| Rgb::from_u32(a.0));
        let schemes = ThemeBuilder::with_source(source)
            .variant(variant)
            .build()
            .schemes;
        let s = if self.is_dark() {
            schemes.dark
        } else {
            schemes.light
        };

        let c = |rgb: Rgb| Color::from_rgb_u8(rgb.red, rgb.green, rgb.blue);
        let mut scheme = Scheme {
            primary: c(s.primary),
            on_primary: c(s.on_primary),
            primary_container: c(s.primary_container),
            on_primary_container: c(s.on_primary_container),
            secondary_container: c(s.secondary_container),
            on_secondary_container: c(s.on_secondary_container),
            surface: c(s.surface),
            surface_container_lowest: c(s.surface_container_lowest),
            surface_container_low: c(s.surface_container_low),
            surface_container: c(s.surface_container),
            surface_container_high: c(s.surface_container_high),
            surface_container_highest: c(s.surface_container_highest),
            on_surface: c(s.on_surface),
            on_surface_variant: c(s.on_surface_variant),
            outline: c(s.outline),
            outline_variant: c(s.outline_variant),
            inverse_surface: c(s.inverse_surface),
            inverse_on_surface: c(s.inverse_on_surface),
            error: c(s.error),
        };
        // Hue and chroma of surfaces that are more colorful than Material's own neutrals.
        let tinted = match self {
            Self::KoonMidnight => Some((281.0, 24.0)),
            Self::StudioAmber => Some((76.0, 9.0)),
            _ => None,
        };
        if let Some((hue, chroma)) = tinted {
            let neutral = TonalPalette::of(hue, chroma);
            for (surface, tone) in [
                (&mut scheme.surface_container_lowest, 4),
                (&mut scheme.surface, 6),
                (&mut scheme.surface_container_low, 10),
                (&mut scheme.surface_container, 12),
                (&mut scheme.surface_container_high, 17),
                (&mut scheme.surface_container_highest, 22),
            ] {
                *surface = c(neutral.tone(tone));
            }
        }
        if self == Self::Amoled {
            // Unlit pixels for the large areas; containers shift down one step to match.
            scheme.surface_container_highest = scheme.surface_container_high;
            scheme.surface_container_high = scheme.surface_container_low;
            scheme.surface_container = scheme.surface_container_lowest;
            for large in [
                &mut scheme.surface,
                &mut scheme.surface_container_low,
                &mut scheme.surface_container_lowest,
            ] {
                *large = Color::from_rgb_u8(0, 0, 0);
            }
        }
        scheme
    }
}

/// User-chosen source color, written as `#rrggbb`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
pub struct Accent(u32);

impl Accent {
    pub const PRESETS: [Self; 6] = [
        Self(0x25_7de0),
        Self(0x00_a888),
        Self(0x4c_9a2a),
        Self(0xe2_8a00),
        Self(0xd6_4545),
        Self(0xc2_3f8e),
    ];

    /// Accepts `#rrggbb` with or without the `#`.
    pub fn parse(text: &str) -> Option<Self> {
        let hex = text.trim();
        let hex = hex.strip_prefix('#').unwrap_or(hex);
        let is_hex = hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit());
        is_hex
            .then(|| u32::from_str_radix(hex, 16).ok())
            .flatten()
            .map(Self)
    }

    pub fn from_color(color: Color) -> Self {
        Self(u32::from_be_bytes([
            0,
            color.red(),
            color.green(),
            color.blue(),
        ]))
    }

    pub fn color(self) -> Color {
        let [_, r, g, b] = self.0.to_be_bytes();
        Color::from_rgb_u8(r, g, b)
    }
}

impl fmt::Display for Accent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{:06x}", self.0)
    }
}

impl From<Accent> for String {
    fn from(accent: Accent) -> Self {
        accent.to_string()
    }
}

impl TryFrom<String> for Accent {
    type Error = String;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        Self::parse(&text).ok_or_else(|| format!("\"{text}\" is not a color like #6750a4"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn luminance(c: Color) -> f64 {
        let l = |v: u8| {
            let v = f64::from(v) / 255.0;
            if v <= 0.040_45 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * l(c.red()) + 0.7152 * l(c.green()) + 0.0722 * l(c.blue())
    }

    fn contrast(a: Color, b: Color) -> f64 {
        let (a, b) = (luminance(a) + 0.05, luminance(b) + 0.05);
        a.max(b) / a.min(b)
    }

    #[test]
    fn text_is_readable_in_every_theme_with_any_accent() {
        let accents = Accent::PRESETS
            .into_iter()
            .chain(
                ["#000000", "#ffffff", "#ffff00"]
                    .into_iter()
                    .filter_map(Accent::parse),
            )
            .map(Some)
            .chain([None]);
        for accent in accents {
            for preset in Preset::ALL {
                let s = preset.scheme(accent);
                for (text, background) in [
                    (s.on_surface, s.surface),
                    (s.on_surface, s.surface_container_highest),
                    (s.on_surface_variant, s.surface_container),
                    (s.on_primary, s.primary),
                    (s.on_secondary_container, s.secondary_container),
                    (s.inverse_on_surface, s.inverse_surface),
                ] {
                    let ratio = contrast(text, background);
                    assert!(ratio >= 4.5, "{preset:?} {accent:?}: {ratio:.2}");
                }
            }
        }
    }

    #[test]
    fn presets_differ_as_advertised() {
        let black = Color::from_rgb_u8(0, 0, 0);
        assert_eq!(Preset::Amoled.scheme(None).surface, black);
        assert!(luminance(Preset::MaterialLight.scheme(None).surface) > 0.8);
        let midnight = Preset::KoonMidnight.scheme(None).surface;
        assert!(midnight.blue() > midnight.red() + 8, "{midnight:?}");
        let amber = Preset::StudioAmber.scheme(None).primary;
        assert!(amber.red() > 200 && amber.blue() < 140, "{amber:?}");
    }

    #[test]
    fn accents_parse_strictly() {
        assert_eq!(Accent::parse(" 6750A4 "), Accent::parse("#6750a4"));
        assert_eq!(Accent::parse("#6750a4").unwrap().to_string(), "#6750a4");
        for bad in ["", "#fff", "#12345g", "+12345", "#1234567", "ééé"] {
            assert_eq!(Accent::parse(bad), None, "{bad}");
        }
        let a = Accent::PRESETS[0];
        assert_eq!(Accent::from_color(a.color()), a);
    }
}
