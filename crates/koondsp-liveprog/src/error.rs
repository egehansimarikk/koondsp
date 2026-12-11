// SPDX-License-Identifier: GPL-3.0-or-later

use std::fmt;

use serde::{Deserialize, Serialize};

/// Why a script cannot be used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Error {
    /// One-based line of the script, if the problem is at a certain place.
    pub line: Option<u32>,
    pub kind: ErrorKind,
    /// The name or the piece of text in question.
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// There is no such script, or it cannot be read.
    Missing,
    Syntax,
    UnknownFunction,
    /// A function is called with the wrong number of arguments.
    Arguments,
    /// Part of EEL2, but not of what this crate implements.
    Unsupported,
    /// A function calls itself.
    Recursion,
    /// Too many instructions, variables, parameters or levels of nesting.
    TooLarge,
    /// There is no `@sample` section, so the script would do nothing.
    NoSample,
    /// The script needs more time than there is, or never ends.
    TooSlow,
    /// The output is not a number, and stays so.
    NotANumber,
}

impl Error {
    pub(crate) fn at(line: u32, kind: ErrorKind, detail: impl Into<String>) -> Self {
        Self {
            line: Some(line),
            kind,
            detail: detail.into(),
        }
    }

    /// An error of the script as a whole.
    #[must_use]
    pub const fn general(kind: ErrorKind) -> Self {
        Self {
            line: None,
            kind,
            detail: String::new(),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(line) = self.line {
            write!(f, "line {line}: ")?;
        }
        let detail = &self.detail;
        match self.kind {
            ErrorKind::Missing => write!(f, "the script cannot be read"),
            ErrorKind::Syntax => write!(f, "syntax error near \"{detail}\""),
            ErrorKind::UnknownFunction => write!(f, "unknown function \"{detail}\""),
            ErrorKind::Arguments => write!(f, "wrong number of arguments for \"{detail}\""),
            ErrorKind::Unsupported => write!(f, "{detail} is not supported"),
            ErrorKind::Recursion => write!(f, "\"{detail}\" calls itself"),
            ErrorKind::TooLarge => write!(f, "the script is too large"),
            ErrorKind::NoSample => write!(f, "the script has no @sample section"),
            ErrorKind::TooSlow => write!(f, "the script takes too long"),
            ErrorKind::NotANumber => write!(f, "the script yields no valid numbers"),
        }
    }
}

impl std::error::Error for Error {}
