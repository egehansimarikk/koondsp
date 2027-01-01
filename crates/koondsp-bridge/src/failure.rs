// SPDX-License-Identifier: GPL-3.0-or-later
//! Numbers for the reasons why a script does not play.

use koondsp_liveprog::ErrorKind;

/// The position plus one is the number. Only ever append to this.
const KINDS: [ErrorKind; 10] = [
    ErrorKind::Missing,
    ErrorKind::Syntax,
    ErrorKind::UnknownFunction,
    ErrorKind::Arguments,
    ErrorKind::Unsupported,
    ErrorKind::Recursion,
    ErrorKind::TooLarge,
    ErrorKind::NoSample,
    ErrorKind::TooSlow,
    ErrorKind::NotANumber,
];

pub fn to_number(kind: ErrorKind) -> u32 {
    let position = KINDS.iter().position(|k| *k == kind);
    position.map_or(u32::MAX, |p| p as u32 + 1)
}

/// `None` if nothing is wrong. Numbers of later versions count as [`ErrorKind::Unsupported`].
pub fn from_number(number: u32) -> Option<ErrorKind> {
    let index = number.checked_sub(1)? as usize;
    Some(KINDS.get(index).copied().unwrap_or(ErrorKind::Unsupported))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_reason_survives() {
        for kind in KINDS {
            assert_eq!(from_number(to_number(kind)), Some(kind));
        }
        assert_eq!(from_number(0), None);
        assert_eq!(from_number(99), Some(ErrorKind::Unsupported));
    }
}
