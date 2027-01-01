// SPDX-License-Identifier: GPL-3.0-or-later
//! Names of profiles, impulse responses and scripts.
//!
//! They double as file names, and profiles move between computers. New names therefore have to be
//! possible on Linux and on Windows alike. Older versions only looked at Linux, so what exists
//! there under another name can still be used.

/// Longest name, in bytes.
const MAX_LENGTH: usize = 200;
/// Characters that Windows does not allow in file names.
const FORBIDDEN: &[char] = &['<', '>', ':', '"', '/', '\\', '|', '?', '*'];

/// Whether a name stays inside its directory on Linux.
#[must_use]
pub fn is_safe(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_LENGTH
        && name.trim() == name
        && !name.starts_with('.')
        && !name.contains(|c: char| c == '/' || c.is_control())
}

/// Whether a name is possible, and safe, on every system.
#[must_use]
pub fn is_portable(name: &str) -> bool {
    is_safe(name) && !name.contains(FORBIDDEN) && !name.ends_with('.') && !is_device(name)
}

/// The most similar name that is portable, unless nothing is left or it is too long.
#[must_use]
pub fn to_portable(name: &str) -> String {
    let name = name.replace(|c: char| FORBIDDEN.contains(&c) || c.is_control(), "_");
    let name = name.trim_matches(|c: char| c == '.' || c.is_whitespace());
    if is_device(name) {
        format!("_{name}")
    } else {
        name.to_owned()
    }
}

/// Windows reserves these for devices, whatever follows after a dot.
fn is_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default().trim_end();
    let stem = stem.to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    let number = stem.strip_prefix("COM").or(stem.strip_prefix("LPT"));
    number.is_some_and(|n| {
        let mut chars = n.chars();
        let digit = chars.next();
        digit.is_some_and(|c| c.is_ascii_digit() || "¹²³".contains(c)) && chars.next().is_none()
    })
}

/// Last part of a path of either system, without this extension. `None` if it is not a path.
///
/// A backslash alone does not make a path, because Linux allows it in names.
pub(crate) fn from_path(text: &str, extension: &str) -> Option<String> {
    let mut start = text.chars();
    let has_drive = start.next().is_some_and(|c| c.is_ascii_alphabetic())
        && start.next() == Some(':')
        && start.next().is_some_and(|c| c == '\\' || c == '/');
    let is_windows = has_drive || text.starts_with('\\') || text.starts_with("..\\");
    let file = if is_windows {
        text.rsplit(['/', '\\']).next()
    } else {
        text.rsplit_once('/').map(|(_, file)| file)
    }?;
    let stem = file
        .rsplit_once('.')
        .filter(|(_, ending)| ending.eq_ignore_ascii_case(extension))
        .map_or(file, |(stem, _)| stem);
    Some(stem.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portable_names_work_on_both_systems() {
        for name in [
            "Kulaklık v1.2",
            "Comfort",
            "COM10",
            "Room (2)",
            "50% & more",
        ] {
            assert!(is_portable(name), "{name}");
            assert_eq!(to_portable(name), name);
        }
        for (name, similar) in [
            ("Room: large", "Room_ large"),
            ("..\\state", "_state"),
            ("a\tb", "a_b"),
            ("Why?", "Why_"),
            ("End.", "End"),
            (". . x . ", "x"),
            ("con", "_con"),
            ("COM1.old", "_COM1.old"),
            ("lpt³", "_lpt³"),
        ] {
            assert!(!is_portable(name), "{name}");
            let portable = to_portable(name);
            assert!(is_portable(&portable), "{name} became {portable}");
            assert_eq!(portable, similar);
        }
        for name in ["", "...", " "] {
            assert!(!is_portable(name) && to_portable(name).is_empty());
        }
    }

    #[test]
    fn names_of_older_versions_stay_safe() {
        for name in ["Room: large", "a\\b", "CON", "End."] {
            assert!(is_safe(name), "{name}");
        }
        for name in [
            "",
            "../state",
            "/etc/passwd",
            "a/b",
            ".hidden",
            "a\nb",
            " a",
        ] {
            assert!(!is_safe(name) && !is_portable(name), "{name:?}");
        }
    }

    #[test]
    fn paths_of_both_systems_are_recognised() {
        for path in [
            "/home/a/Big room.wav",
            "C:\\Users\\a\\Big room.WAV",
            "d:/sounds/Big room.wav",
            "\\\\server\\share\\Big room.wav",
            "..\\impulses\\Big room",
            "impulses/Big room.wav",
        ] {
            assert_eq!(
                from_path(path, "wav").as_deref(),
                Some("Big room"),
                "{path}"
            );
        }
        for name in ["Big room", "Big room.wav", "a\\b", "C: drive", "v1.2"] {
            assert_eq!(from_path(name, "wav"), None, "{name}");
        }
    }
}
