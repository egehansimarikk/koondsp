// SPDX-License-Identifier: GPL-3.0-or-later

use crate::error::{Error, ErrorKind};

#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    Number(f64),
    /// In lower case, because names are not case-sensitive. May contain dots.
    Name(String),
    Text,
    Symbol(&'static str),
}

/// Longest first, so that `==` is not read as two `=`.
const SYMBOLS: [&str; 43] = [
    "===", "!==", "<<=", ">>=", "==", "!=", "<=", ">=", "<<", ">>", "&&", "||", "+=", "-=", "*=",
    "/=", "%=", "^=", "|=", "&=", "~=", "+", "-", "*", "/", "%", "^", "|", "&", "~", "!", "<", ">",
    "=", "?", ":", ";", ",", "(", ")", "[", "]", "#",
];

/// Splits code into tokens with their line numbers. `first_line` is the one `code` starts at.
pub fn tokenize(code: &str, first_line: u32) -> Result<Vec<(u32, Token)>, Error> {
    let mut tokens = Vec::new();
    let mut line = first_line;
    let mut rest = code;
    while let Some(c) = rest.chars().next() {
        let length = if c == '\n' {
            line += 1;
            1
        } else if c.is_whitespace() || c == '\u{feff}' {
            c.len_utf8()
        } else if rest.starts_with("//") {
            rest.find('\n').unwrap_or(rest.len())
        } else if let Some(comment) = rest.strip_prefix("/*") {
            let Some(end) = comment.find("*/") else {
                return Err(Error::at(line, ErrorKind::Syntax, "/*"));
            };
            line += newlines(&comment[..end]);
            end + 4
        } else if c == '"' {
            let Some(end) = rest[1..].find('"') else {
                return Err(Error::at(line, ErrorKind::Syntax, "\""));
            };
            tokens.push((line, Token::Text));
            line += newlines(&rest[..=end]);
            end + 2
        } else if c == '$' {
            let length = 1 + word_length(&rest[1..]);
            let word = rest[1..length].to_ascii_lowercase();
            let value = constant(&word)
                .ok_or_else(|| Error::at(line, ErrorKind::Syntax, &rest[..length]))?;
            tokens.push((line, Token::Number(value)));
            length
        } else if c.is_ascii_digit() || c == '.' {
            let length = number_length(rest);
            let value = rest[..length]
                .parse()
                .map_err(|_| Error::at(line, ErrorKind::Syntax, &rest[..length]))?;
            tokens.push((line, Token::Number(value)));
            // JamesDSP scripts contain numbers as in C, such as `0.5f`.
            let has_suffix = word_length(&rest[length..]) == 1
                && rest[length..].starts_with(['f', 'F'])
                && rest[..length].contains('.');
            length + usize::from(has_suffix)
        } else if c.is_ascii_alphabetic() || c == '_' {
            let length = word_length(rest);
            let name = rest[..length].to_ascii_lowercase();
            tokens.push((line, Token::Name(name)));
            length
        } else if let Some(symbol) = SYMBOLS.iter().find(|s| rest.starts_with(**s)) {
            tokens.push((line, Token::Symbol(symbol)));
            symbol.len()
        } else {
            return Err(Error::at(line, ErrorKind::Syntax, c));
        };
        rest = &rest[length..];
    }
    Ok(tokens)
}

fn newlines(text: &str) -> u32 {
    text.bytes().filter(|b| *b == b'\n').count() as u32
}

/// Length of a name. A dot only belongs to it if more follows.
fn word_length(text: &str) -> usize {
    let bytes = text.as_bytes();
    let is_word = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
    let mut length = 0;
    while let Some(b) = bytes.get(length) {
        let is_inner_dot = *b == b'.' && length > 0 && bytes.get(length + 1).is_some_and(is_word);
        if !is_word(b) && !is_inner_dot {
            break;
        }
        length += 1;
    }
    length
}

fn number_length(text: &str) -> usize {
    let bytes = text.as_bytes();
    let digits = |from: usize| {
        let digits = bytes[from..].iter().take_while(|b| b.is_ascii_digit());
        from + digits.count()
    };
    let mut length = digits(0);
    if bytes.get(length) == Some(&b'.') {
        length = digits(length + 1);
    }
    if matches!(bytes.get(length), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(bytes.get(length + 1), Some(b'+' | b'-')));
        let end = digits((length + 1 + sign).min(bytes.len()));
        if end > length + 1 + sign {
            length = end;
        }
    }
    length
}

fn constant(word: &str) -> Option<f64> {
    match word {
        "pi" => Some(std::f64::consts::PI),
        "e" => Some(std::f64::consts::E),
        "eps" => Some(f64::EPSILON),
        "phi" => Some(std::f64::consts::GOLDEN_RATIO),
        _ => {
            let digits = word.strip_prefix('x')?;
            u32::from_str_radix(digits, 16).ok().map(f64::from)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(code: &str) -> Vec<Token> {
        let tokens = tokenize(code, 1).unwrap();
        tokens.into_iter().map(|(_, token)| token).collect()
    }

    #[test]
    fn numbers_names_and_symbols() {
        use Token::{Name, Number, Symbol};
        let expected = [
            Name("this.x1".into()),
            Symbol("+="),
            Number(0.5),
            Symbol("*"),
            Number(1000.0),
            Symbol("-"),
            Number(255.0),
            Symbol("==="),
            Number(std::f64::consts::PI),
        ];
        assert_eq!(tokens("This.X1 += .5*1e3 - $xFF === $PI"), expected);
        // Not an exponent.
        assert_eq!(tokens("2e")[1], Name("e".into()));
        assert_eq!(tokens("2.;"), [Number(2.0), Symbol(";")]);
        assert_eq!(tokens("0.5f"), [Number(0.5)]);
        assert_eq!(tokens("0.5 f").len(), 2);
    }

    #[test]
    fn lines_are_counted_through_comments() {
        let tokens = tokenize("a // b\n/* c\n\n */ d", 5).unwrap();
        let lines: Vec<u32> = tokens.iter().map(|(line, _)| *line).collect();
        assert_eq!(lines, [5, 8]);
    }

    #[test]
    fn broken_text_is_an_error_at_its_line() {
        for (code, line) in [
            ("a\n@", 2),
            ("/* a", 1),
            ("\n\"a", 2),
            ("$foo", 1),
            ("é", 1),
            ("$", 1),
            (".", 1),
        ] {
            let error = tokenize(code, 1).unwrap_err();
            assert_eq!((error.line, error.kind), (Some(line), ErrorKind::Syntax));
        }
    }
}
