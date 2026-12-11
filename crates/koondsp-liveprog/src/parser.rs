// SPDX-License-Identifier: GPL-3.0-or-later
//! Turns tokens into trees. Operators bind as in EEL2, where for example `^` comes after the sign,
//! so that `-2 ^ 2` is 4, and `&` binds more tightly than `==`.

use crate::{
    error::{Error, ErrorKind},
    lexer::{Token, tokenize},
};

/// Highest tree. Protects the stack against scripts made to overflow it.
const MAX_HEIGHT: u16 = 200;
/// The same for nested brackets, where each level needs more stack.
const MAX_NESTING: u16 = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Pow,
    Mod,
    ShiftLeft,
    ShiftRight,
    BitOr,
    BitAnd,
    BitXor,
    /// Equal up to 0.00001.
    Equal,
    NotEqual,
    Identical,
    NotIdentical,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Number(f64),
    Variable(String),
    /// `base[index]`
    Memory(Box<Node>, Box<Node>),
    /// The target is a variable or memory. With an operator, it is `target op= value`.
    Assign(Option<BinaryOp>, Box<Node>, Box<Node>),
    Binary(BinaryOp, Box<Node>, Box<Node>),
    Negate(Box<Node>),
    Not(Box<Node>),
    And(Box<Node>, Box<Node>),
    Or(Box<Node>, Box<Node>),
    If(Box<Node>, Box<Node>, Option<Box<Node>>),
    Block(Vec<Node>),
    Loop(Box<Node>, Box<Node>),
    /// Without a body, the condition is repeated until it is false.
    While(Box<Node>, Option<Box<Node>>),
    Call(String, Vec<Node>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Node {
    pub expr: Expr,
    pub line: u32,
    height: u16,
    /// Whether evaluating it may change a variable or the memory.
    pub has_effects: bool,
}

/// A function defined by the script.
#[derive(Debug, Clone, PartialEq)]
pub struct Function {
    pub name: String,
    pub params: Vec<String>,
    pub locals: Vec<String>,
    /// Variables that each instance has for itself.
    pub instance: Vec<String>,
    pub body: Node,
}

/// Parses one section. Functions are added to `functions` and replace earlier ones.
pub fn parse(
    code: &str,
    first_line: u32,
    functions: &mut Vec<Function>,
) -> Result<Vec<Node>, Error> {
    let tokens = tokenize(code, first_line)?;
    let mut parser = Parser {
        line: first_line,
        tokens: &tokens,
        nesting: 0,
    };
    let mut statements = Vec::new();
    while !parser.tokens.is_empty() {
        if parser.accept(";") {
            continue;
        }
        let is_function = matches!(parser.tokens, [(_, Token::Name(f)), (_, Token::Name(_)), ..] if f == "function");
        if is_function {
            let function = parser.function()?;
            functions.retain(|f| f.name != function.name);
            functions.push(function);
        } else {
            statements.push(parser.expression()?);
            if !parser.tokens.is_empty() {
                parser.expect(";")?;
            }
        }
    }
    Ok(statements)
}

struct Parser<'a> {
    tokens: &'a [(u32, Token)],
    /// Of the last token taken.
    line: u32,
    nesting: u16,
}

impl Parser<'_> {
    fn next(&mut self) -> Option<&Token> {
        let ((line, token), rest) = self.tokens.split_first()?;
        self.line = *line;
        self.tokens = rest;
        Some(token)
    }

    fn accept(&mut self, symbol: &str) -> bool {
        let is_next = matches!(self.tokens.first(), Some((_, Token::Symbol(s))) if *s == symbol);
        if is_next {
            self.next();
        }
        is_next
    }

    fn accept_name(&mut self, name: &str) -> bool {
        let is_next = matches!(self.tokens.first(), Some((_, Token::Name(n))) if n == name);
        if is_next {
            self.next();
        }
        is_next
    }

    fn expect(&mut self, symbol: &str) -> Result<(), Error> {
        if self.accept(symbol) {
            Ok(())
        } else {
            Err(self.unexpected())
        }
    }

    /// The next token does not belong here.
    fn unexpected(&self) -> Error {
        let (line, text) = match self.tokens.first() {
            None => (self.line, String::new()),
            Some((line, token)) => {
                let text = match token {
                    Token::Number(n) => n.to_string(),
                    Token::Name(name) => name.clone(),
                    Token::Text => "\"…\"".to_owned(),
                    Token::Symbol(symbol) => (*symbol).to_owned(),
                };
                (*line, text)
            }
        };
        Error::at(line, ErrorKind::Syntax, text)
    }

    /// Builds a node and folds constants.
    fn node(&self, expr: Expr) -> Result<Node, Error> {
        let mut height = 0;
        let mut has_effects = false;
        let mut visit = |child: &Node| {
            height = height.max(child.height);
            has_effects |= child.has_effects;
        };
        match &expr {
            Expr::Number(_) | Expr::Variable(_) => {}
            Expr::Negate(a) | Expr::Not(a) | Expr::While(a, None) => visit(a),
            Expr::Memory(a, b)
            | Expr::Assign(_, a, b)
            | Expr::Binary(_, a, b)
            | Expr::And(a, b)
            | Expr::Or(a, b)
            | Expr::If(a, b, None)
            | Expr::Loop(a, b)
            | Expr::While(a, Some(b)) => {
                visit(a);
                visit(b);
            }
            Expr::If(a, b, Some(c)) => {
                visit(a);
                visit(b);
                visit(c);
            }
            Expr::Block(nodes) | Expr::Call(_, nodes) => nodes.iter().for_each(visit),
        }
        // Calls of built-in functions without effects are rare enough to be treated like others.
        has_effects |= matches!(expr, Expr::Assign(..) | Expr::Call(..));
        if height >= MAX_HEIGHT {
            return Err(Error::at(self.line, ErrorKind::TooLarge, ""));
        }
        let expr = match &expr {
            Expr::Negate(a) => a.number().map(|a| Expr::Number(-a)),
            Expr::Binary(op, a, b) => {
                let numbers = a.number().zip(b.number());
                numbers.map(|(a, b)| Expr::Number(op.apply(a, b)))
            }
            _ => None,
        }
        .unwrap_or(expr);
        Ok(Node {
            expr,
            line: self.line,
            height: height + 1,
            has_effects,
        })
    }

    fn enter(&mut self) -> Result<(), Error> {
        self.nesting += 1;
        if self.nesting > MAX_NESTING {
            return Err(Error::at(self.line, ErrorKind::TooLarge, ""));
        }
        Ok(())
    }

    /// `function name(a, b) local(x) instance(y) (body)`
    fn function(&mut self) -> Result<Function, Error> {
        self.next();
        let Some(Token::Name(name)) = self.next().cloned() else {
            return Err(self.unexpected());
        };
        let params = self.name_list()?;
        let mut function = Function {
            name,
            params,
            locals: Vec::new(),
            instance: Vec::new(),
            body: self.node(Expr::Number(0.0))?,
        };
        loop {
            if self.accept_name("local") || self.accept_name("static") {
                function.locals.extend(self.name_list()?);
            } else if self.accept_name("instance") {
                function.instance.extend(self.name_list()?);
            } else if self.accept_name("global") || self.accept_name("globals") {
                // A restriction that only serves the author.
                self.name_list()?;
            } else {
                break;
            }
        }
        self.expect("(")?;
        function.body = self.block()?;
        Ok(function)
    }

    /// `(a b, c)`. Commas are optional.
    fn name_list(&mut self) -> Result<Vec<String>, Error> {
        self.expect("(")?;
        let mut names = Vec::new();
        loop {
            match self.tokens.first() {
                Some((_, Token::Name(name))) => {
                    names.push(name.clone());
                    self.next();
                }
                Some((_, Token::Symbol(","))) => {
                    self.next();
                }
                Some((line, Token::Symbol(s @ ("*" | "#")))) => {
                    return Err(Error::at(*line, ErrorKind::Unsupported, *s));
                }
                _ => break,
            }
        }
        self.expect(")")?;
        Ok(names)
    }

    /// Statements up to the closing bracket, the opening one being gone already.
    fn block(&mut self) -> Result<Node, Error> {
        self.enter()?;
        let mut statements = Vec::new();
        while !self.accept(")") {
            if self.accept(";") {
                continue;
            }
            statements.push(self.expression()?);
            if !self.accept(";") {
                self.expect(")")?;
                break;
            }
        }
        self.nesting -= 1;
        match statements.len() {
            0 => self.node(Expr::Number(0.0)),
            1 => Ok(statements.remove(0)),
            _ => self.node(Expr::Block(statements)),
        }
    }

    /// Anything, including assignments and conditions.
    fn expression(&mut self) -> Result<Node, Error> {
        self.enter()?;
        let left = self.binary(0)?;
        let node = if self.accept("?") {
            let yes = if matches!(self.tokens.first(), Some((_, Token::Symbol(":")))) {
                self.node(Expr::Number(0.0))?
            } else {
                self.expression()?
            };
            let no = if self.accept(":") {
                Some(Box::new(self.expression()?))
            } else {
                None
            };
            self.node(Expr::If(Box::new(left), Box::new(yes), no))?
        } else if let Some(op) = self.assignment() {
            if !matches!(left.expr, Expr::Variable(_) | Expr::Memory(..)) {
                return Err(Error::at(self.line, ErrorKind::Syntax, "="));
            }
            let value = self.expression()?;
            self.node(Expr::Assign(op, Box::new(left), Box::new(value)))?
        } else {
            left
        };
        self.nesting -= 1;
        Ok(node)
    }

    /// The operator of an assignment, if there is one.
    fn assignment(&mut self) -> Option<Option<BinaryOp>> {
        let Some((_, Token::Symbol(symbol))) = self.tokens.first() else {
            return None;
        };
        let op = match *symbol {
            "=" => None,
            "+=" => Some(BinaryOp::Add),
            "-=" => Some(BinaryOp::Sub),
            "*=" => Some(BinaryOp::Mul),
            "/=" => Some(BinaryOp::Div),
            "%=" => Some(BinaryOp::Mod),
            "^=" => Some(BinaryOp::Pow),
            "|=" => Some(BinaryOp::BitOr),
            "&=" => Some(BinaryOp::BitAnd),
            "~=" => Some(BinaryOp::BitXor),
            "<<=" => Some(BinaryOp::ShiftLeft),
            ">>=" => Some(BinaryOp::ShiftRight),
            _ => return None,
        };
        self.next();
        Some(op)
    }

    /// A chain of binary operators that bind at least as tightly as `lowest`.
    fn binary(&mut self, lowest: u8) -> Result<Node, Error> {
        let mut left = self.unary()?;
        while let Some((_, Token::Symbol(symbol))) = self.tokens.first() {
            let symbol = *symbol;
            let Some(strength) = strength(symbol).filter(|s| *s >= lowest) else {
                break;
            };
            self.next();
            let first = Box::new(left);
            let second = Box::new(self.binary(strength + 1)?);
            let op = match symbol {
                "||" => {
                    left = self.node(Expr::Or(first, second))?;
                    continue;
                }
                "&&" => {
                    left = self.node(Expr::And(first, second))?;
                    continue;
                }
                "+" => BinaryOp::Add,
                "-" => BinaryOp::Sub,
                "*" => BinaryOp::Mul,
                "/" => BinaryOp::Div,
                "%" => BinaryOp::Mod,
                "^" => BinaryOp::Pow,
                "<<" => BinaryOp::ShiftLeft,
                ">>" => BinaryOp::ShiftRight,
                "|" => BinaryOp::BitOr,
                "&" => BinaryOp::BitAnd,
                "~" => BinaryOp::BitXor,
                "==" => BinaryOp::Equal,
                "!=" => BinaryOp::NotEqual,
                "===" => BinaryOp::Identical,
                "!==" => BinaryOp::NotIdentical,
                "<" => BinaryOp::Less,
                "<=" => BinaryOp::LessEqual,
                ">" => BinaryOp::Greater,
                _ => BinaryOp::GreaterEqual,
            };
            left = self.node(Expr::Binary(op, first, second))?;
        }
        Ok(left)
    }

    fn unary(&mut self) -> Result<Node, Error> {
        self.enter()?;
        let node = if self.accept("-") {
            let value = Box::new(self.unary()?);
            self.node(Expr::Negate(value))
        } else if self.accept("!") {
            let value = Box::new(self.unary()?);
            self.node(Expr::Not(value))
        } else if self.accept("+") {
            self.unary()
        } else {
            self.postfix()
        };
        self.nesting -= 1;
        node
    }

    /// A value and any number of `[index]` after it.
    fn postfix(&mut self) -> Result<Node, Error> {
        let mut node = self.primary()?;
        while self.accept("[") {
            let index = if self.accept("]") {
                self.node(Expr::Number(0.0))?
            } else {
                let index = self.expression()?;
                self.expect("]")?;
                index
            };
            node = self.node(Expr::Memory(Box::new(node), Box::new(index)))?;
        }
        Ok(node)
    }

    fn primary(&mut self) -> Result<Node, Error> {
        if self.accept("(") {
            return self.block();
        }
        if matches!(
            self.tokens.first(),
            None | Some((_, Token::Symbol(_) | Token::Text))
        ) {
            let error = self.unexpected();
            let text = matches!(self.tokens.first(), Some((_, Token::Text)));
            return Err(match error.detail.as_str() {
                "#" => Error::at(self.line, ErrorKind::Unsupported, "#"),
                _ if text => Error {
                    kind: ErrorKind::Unsupported,
                    ..error
                },
                _ => error,
            });
        }
        match self.next().cloned() {
            Some(Token::Number(number)) => self.node(Expr::Number(number)),
            Some(Token::Name(name)) => {
                if self.accept("(") {
                    self.call(name)
                } else {
                    self.node(Expr::Variable(name))
                }
            }
            _ => unreachable!("other tokens were refused above"),
        }
    }

    /// Arguments of a call, the opening bracket being gone already.
    fn call(&mut self, name: String) -> Result<Node, Error> {
        let line = self.line;
        let is_print = name == "printf";
        let mut args = Vec::new();
        while !self.accept(")") {
            if is_print && matches!(self.tokens.first(), Some((_, Token::Text))) {
                self.next();
            } else {
                args.push(self.argument()?);
            }
            if !self.accept(",") {
                self.expect(")")?;
                break;
            }
        }
        let wrong_count = || Error::at(line, ErrorKind::Arguments, &*name);
        let expr = match name.as_str() {
            // There is nowhere to print to.
            "printf" => Expr::Number(0.0),
            "loop" => {
                let [count, body] = args.try_into().map_err(|_| wrong_count())?;
                Expr::Loop(Box::new(count), Box::new(body))
            }
            "while" => {
                let [condition] = args.try_into().map_err(|_| wrong_count())?;
                let body = if self.accept("(") {
                    Some(Box::new(self.block()?))
                } else {
                    None
                };
                Expr::While(Box::new(condition), body)
            }
            _ => Expr::Call(name, args),
        };
        self.node(expr)
    }

    /// An argument may consist of several statements, as in `loop(n, a += 1; b += a;)`.
    fn argument(&mut self) -> Result<Node, Error> {
        let mut statements = vec![self.expression()?];
        while self.accept(";") {
            let is_end = matches!(
                self.tokens.first(),
                None | Some((_, Token::Symbol(")" | ",")))
            );
            if is_end {
                break;
            }
            if !matches!(self.tokens.first(), Some((_, Token::Symbol(";")))) {
                statements.push(self.expression()?);
            }
        }
        if statements.len() == 1 {
            Ok(statements.remove(0))
        } else {
            self.node(Expr::Block(statements))
        }
    }
}

/// How tightly a binary operator binds.
fn strength(symbol: &str) -> Option<u8> {
    Some(match symbol {
        "||" | "&&" => 0,
        "==" | "!=" | "===" | "!==" | "<" | "<=" | ">" | ">=" => 1,
        "|" | "&" | "~" => 2,
        "+" => 3,
        "-" => 4,
        "*" => 5,
        "/" => 6,
        "%" | "<<" | ">>" => 7,
        "^" => 8,
        _ => return None,
    })
}

impl Node {
    pub fn number(&self) -> Option<f64> {
        match self.expr {
            Expr::Number(number) => Some(number),
            _ => None,
        }
    }
}

/// Numbers closer together than this count as equal, and those closer to 0 as false.
pub const CLOSE: f64 = 0.000_01;

impl BinaryOp {
    #[inline]
    pub fn apply(self, a: f64, b: f64) -> f64 {
        // Like EEL2: converts to whole numbers for everything that works on bits.
        let bits = |f: fn(i64, i64) -> i64| f(a as i64, b as i64) as f64;
        let truth = |t: bool| f64::from(u8::from(t));
        match self {
            Self::Add => a + b,
            Self::Sub => a - b,
            Self::Mul => a * b,
            Self::Div => a / b,
            Self::Pow => a.powf(b),
            Self::Mod => {
                bits(|a, b| a.unsigned_abs().checked_rem(b.unsigned_abs()).unwrap_or(0) as i64)
            }
            Self::ShiftLeft => bits(|a, b| a.wrapping_shl(b as u32)),
            Self::ShiftRight => bits(|a, b| a.wrapping_shr(b as u32)),
            Self::BitOr => bits(|a, b| a | b),
            Self::BitAnd => bits(|a, b| a & b),
            Self::BitXor => bits(|a, b| a ^ b),
            Self::Equal => truth((a - b).abs() < CLOSE),
            Self::NotEqual => truth((a - b).abs() >= CLOSE),
            Self::Identical => truth(a == b),
            Self::NotIdentical => truth(a != b),
            Self::Less => truth(a < b),
            Self::LessEqual => truth(a <= b),
            Self::Greater => truth(a > b),
            Self::GreaterEqual => truth(a >= b),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(code: &str) -> f64 {
        let nodes = parse(code, 1, &mut Vec::new()).unwrap();
        nodes[0].number().unwrap_or_else(|| panic!("{nodes:?}"))
    }

    fn error(code: &str) -> (u32, ErrorKind, String) {
        let error = parse(code, 1, &mut Vec::new()).unwrap_err();
        (error.line.unwrap(), error.kind, error.detail)
    }

    #[test]
    fn operators_bind_as_in_eel2() {
        for (code, expected) in [
            ("2 + 3 * 4", 14.0),
            ("10 - 4 - 3", 3.0),
            ("10 - 4 + 3", 9.0),
            ("2 * 12 / 4 * 3", 18.0),
            ("-2 ^ 2", 4.0),
            ("2 ^ 3 ^ 2", 64.0),
            ("6 & 3 == 2", 1.0),
            ("1 | 2 + 4", 7.0),
            ("7 % 4 * 2", 6.0),
            ("-7 % 4", 3.0),
            ("5 % 0", 0.0),
            ("1 << 4 >> 2", 4.0),
            ("5 ~ 1", 4.0),
            ("3 > 2", 1.0),
            ("3 - +1", 2.0),
            ("0.1 + 0.2 == 0.3", 1.0),
            ("0.1 + 0.2 === 0.3", 0.0),
        ] {
            assert_eq!(value(code), expected, "{code}");
        }
    }

    #[test]
    fn functions_are_collected() {
        let mut functions = Vec::new();
        let code =
            "function f() (1);\nfunction f(a b, c) local(x) instance(y z) global(w) (a;);\nf(1);";
        let nodes = parse(code, 1, &mut functions).unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(functions.len(), 1, "the second one replaces the first");
        assert_eq!(functions[0].params, ["a", "b", "c"]);
        assert_eq!(functions[0].instance, ["y", "z"]);
    }

    #[test]
    fn errors_name_place_and_reason() {
        use ErrorKind::{Arguments, Syntax, TooLarge, Unsupported};
        for (code, line, kind, detail) in [
            ("a = ;", 1, Syntax, ";"),
            ("a = 1\nb = 2", 2, Syntax, "b"),
            ("(a", 1, Syntax, ""),
            ("a[1", 1, Syntax, ""),
            ("1 = 2", 1, Syntax, "="),
            ("f(1, 2", 1, Syntax, ""),
            ("a)", 1, Syntax, ")"),
            ("\nloop(3)", 2, Arguments, "loop"),
            ("a = \"x\"", 1, Unsupported, "\"…\""),
            ("a = #x", 1, Unsupported, "#"),
            ("function f(x*) (1)", 1, Unsupported, "*"),
        ] {
            assert_eq!(error(code), (line, kind, detail.to_owned()), "{code}");
        }
        for code in [
            "(".repeat(10_000),
            "-".repeat(10_000),
            "a[".repeat(10_000),
            format!("{}1", "a=".repeat(10_000)),
            format!("{}1", "a+".repeat(10_000)),
            format!("a{}", "[0]".repeat(10_000)),
            format!("{}1", "a?b:".repeat(10_000)),
        ] {
            assert_eq!(error(&code).1, TooLarge);
        }
        parse(&format!("{}1", "a+".repeat(150)), 1, &mut Vec::new()).unwrap();
    }
}
