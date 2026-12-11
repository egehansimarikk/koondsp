// SPDX-License-Identifier: GPL-3.0-or-later
//! Turns trees into code for the register machine.
//!
//! Every variable, constant and intermediate result has its own slot. That works for functions
//! too, because they cannot call themselves: each one has fixed slots for its arguments and its
//! result. A function is compiled once for every instance it is used with.

use std::collections::HashMap;

use crate::{
    error::{Error, ErrorKind},
    parser::{BinaryOp, Expr, Function, Node},
};

/// Highest number of instructions.
const MAX_CODE: usize = 1 << 16;
/// Highest number of calls within calls.
pub const MAX_DEPTH: usize = 64;
/// Highest number of expressions within each other, through all calls. Protects the stack.
const MAX_NESTING: usize = 500;
/// Number of slots that a `u16` can address.
pub const MAX_SLOTS: usize = 1 << 16;

/// Slots with a fixed meaning.
pub const SAMPLES: [usize; 2] = [0, 1];
pub const SAMPLE_RATE: usize = 2;
const CHANNELS: Slot = 3;
const RESERVED: [&str; 4] = ["spl0", "spl1", "srate", "num_ch"];

type Slot = u16;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Op {
    Move {
        to: Slot,
        from: Slot,
    },
    Add {
        to: Slot,
        a: Slot,
        b: Slot,
    },
    Sub {
        to: Slot,
        a: Slot,
        b: Slot,
    },
    Mul {
        to: Slot,
        a: Slot,
        b: Slot,
    },
    Div {
        to: Slot,
        a: Slot,
        b: Slot,
    },
    Binary {
        op: BinaryOp,
        to: Slot,
        a: Slot,
        b: Slot,
    },
    Negate {
        to: Slot,
        a: Slot,
    },
    Not {
        to: Slot,
        a: Slot,
    },
    Math1 {
        function: Math1,
        to: Slot,
        a: Slot,
    },
    Math2 {
        function: Math2,
        to: Slot,
        a: Slot,
        b: Slot,
    },
    Random {
        to: Slot,
        limit: Slot,
    },
    Load {
        to: Slot,
        base: Slot,
        index: Slot,
    },
    Store {
        base: Slot,
        index: Slot,
        from: Slot,
    },
    Fill {
        start: Slot,
        value: Slot,
        count: Slot,
    },
    Copy {
        to: Slot,
        from: Slot,
        count: Slot,
    },
    Jump(u32),
    /// Like `Jump`, but backwards, where the machine checks how much has been done.
    Repeat(u32),
    JumpIfFalse {
        condition: Slot,
        to: u32,
    },
    /// Leaves a loop if the counter is below 1, and otherwise counts down.
    Count {
        counter: Slot,
        exit: u32,
    },
    Call(u32),
    Return,
    End,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Math1 {
    Sin,
    Cos,
    Tan,
    Asin,
    Acos,
    Atan,
    Sinh,
    Cosh,
    Tanh,
    Exp,
    Log,
    Log10,
    Sqrt,
    Sqr,
    InvSqrt,
    Abs,
    Sign,
    Floor,
    Ceil,
    DbToMag,
    MagToDb,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Math2 {
    Min,
    Max,
    Atan2,
    Hypot,
}

impl Math1 {
    fn by_name(name: &str) -> Option<Self> {
        Some(match name {
            "sin" => Self::Sin,
            "cos" => Self::Cos,
            "tan" => Self::Tan,
            "asin" => Self::Asin,
            "acos" => Self::Acos,
            "atan" => Self::Atan,
            "sinh" => Self::Sinh,
            "cosh" => Self::Cosh,
            "tanh" => Self::Tanh,
            "exp" => Self::Exp,
            "log" => Self::Log,
            "log10" => Self::Log10,
            "sqrt" => Self::Sqrt,
            "sqr" => Self::Sqr,
            "invsqrt" => Self::InvSqrt,
            "abs" => Self::Abs,
            "sign" => Self::Sign,
            "floor" => Self::Floor,
            "ceil" => Self::Ceil,
            "db2mag" => Self::DbToMag,
            "mag2db" => Self::MagToDb,
            _ => return None,
        })
    }

    #[inline]
    pub fn apply(self, a: f64) -> f64 {
        match self {
            Self::Sin => a.sin(),
            Self::Cos => a.cos(),
            Self::Tan => a.tan(),
            Self::Asin => a.asin(),
            Self::Acos => a.acos(),
            Self::Atan => a.atan(),
            Self::Sinh => a.sinh(),
            Self::Cosh => a.cosh(),
            Self::Tanh => a.tanh(),
            Self::Exp => a.exp(),
            Self::Log => a.ln(),
            Self::Log10 => a.log10(),
            // Rounding may push a result that should be 0 slightly below.
            Self::Sqrt => a.abs().sqrt(),
            Self::Sqr => a * a,
            Self::InvSqrt => a.sqrt().recip(),
            Self::Abs => a.abs(),
            Self::Sign => {
                if a == 0.0 {
                    0.0
                } else {
                    a.signum()
                }
            }
            Self::Floor => a.floor(),
            Self::Ceil => a.ceil(),
            Self::DbToMag => 10f64.powf(a / 20.0),
            Self::MagToDb => 20.0 * a.log10(),
        }
    }
}

impl Math2 {
    fn by_name(name: &str) -> Option<Self> {
        Some(match name {
            "min" => Self::Min,
            "max" => Self::Max,
            "atan2" => Self::Atan2,
            "hypot" => Self::Hypot,
            _ => return None,
        })
    }

    #[inline]
    pub fn apply(self, a: f64, b: f64) -> f64 {
        match self {
            Self::Min => a.min(b),
            Self::Max => a.max(b),
            Self::Atan2 => a.atan2(b),
            Self::Hypot => a.hypot(b),
        }
    }
}

/// Everything a machine needs to run.
#[derive(Debug, Clone, PartialEq)]
pub struct Code {
    pub ops: Vec<Op>,
    /// Where the sections start.
    pub init: u32,
    pub slider: Option<u32>,
    pub sample: u32,
    /// Slots of the parameters in their order.
    pub params: Vec<u16>,
    /// Values that slots have before anything runs.
    pub constants: Vec<(u16, f64)>,
    pub variables: Vec<u16>,
    pub uses_memory: bool,
}

pub fn compile(
    functions: &[Function],
    params: &[String],
    init: &[Node],
    slider: Option<&[Node]>,
    sample: &[Node],
) -> Result<Code, Error> {
    let mut compiler = Compiler {
        functions,
        chunks: Vec::new(),
        size: 0,
        slots: 0,
        variables: HashMap::new(),
        constants: HashMap::new(),
        others: Vec::new(),
        instances: HashMap::new(),
        uses_memory: false,
        nesting: 0,
    };
    for name in RESERVED {
        compiler.global(name)?;
    }
    let params = params.iter().map(|name| compiler.global(name));
    let params = params.collect::<Result<Vec<_>, _>>()?;
    let init = compiler.section(init)?;
    let slider = slider.map(|s| compiler.section(s)).transpose()?;
    let sample = compiler.section(sample)?;

    // Puts the chunks one after the other and turns their numbers into addresses.
    let mut starts = Vec::new();
    let mut length = 0;
    for chunk in &compiler.chunks {
        starts.push(length);
        length += chunk.len() as u32;
    }
    let mut ops = Vec::with_capacity(length as usize);
    for (chunk, start) in compiler.chunks.iter().zip(&starts) {
        ops.extend(chunk.iter().map(|op| match *op {
            Op::Jump(to) => Op::Jump(start + to),
            Op::Repeat(to) => Op::Repeat(start + to),
            Op::JumpIfFalse { condition, to } => Op::JumpIfFalse {
                condition,
                to: start + to,
            },
            Op::Count { counter, exit } => Op::Count {
                counter,
                exit: start + exit,
            },
            Op::Call(chunk) => Op::Call(starts[chunk as usize]),
            other => other,
        }));
    }
    let mut constants: Vec<(u16, f64)> = compiler
        .constants
        .iter()
        .map(|(bits, slot)| (*slot, f64::from_bits(*bits)))
        .collect();
    constants.push((CHANNELS, 2.0));
    constants.sort_by_key(|(slot, _)| *slot);
    let mut variables: Vec<u16> = compiler.variables.into_values().collect();
    variables.extend(compiler.others);
    variables.sort_unstable();
    Ok(Code {
        ops,
        init: starts[init],
        slider: slider.map(|s| starts[s]),
        sample: starts[sample],
        params,
        constants,
        variables,
        uses_memory: compiler.uses_memory,
    })
}

/// A function compiled for one instance.
#[derive(Debug, Clone)]
struct Instance {
    chunk: u32,
    params: Vec<Slot>,
    result: Slot,
    /// Levels of calls, including this one.
    depth: usize,
}

struct Compiler<'a> {
    functions: &'a [Function],
    chunks: Vec<Vec<Op>>,
    /// Instructions so far.
    size: usize,
    slots: usize,
    /// Global variables.
    variables: HashMap<String, Slot>,
    /// By the bits of the number.
    constants: HashMap<u64, Slot>,
    /// Arguments and local variables of functions.
    others: Vec<Slot>,
    /// By the index of the function and its namespace. `None` while it is being compiled.
    instances: HashMap<(usize, String), Option<Instance>>,
    uses_memory: bool,
    /// Expressions that are being evaluated right now, one within the other.
    nesting: usize,
}

/// What is being compiled: a section or a function.
#[derive(Default)]
struct Scope {
    ops: Vec<Op>,
    /// Slots for intermediate results that are not in use.
    free: Vec<Slot>,
    /// Arguments and local variables.
    names: HashMap<String, Slot>,
    instance: Vec<String>,
    /// What `this` refers to.
    namespace: String,
    /// Levels of calls made from here.
    depth: usize,
}

/// Slot that holds a result.
#[derive(Debug, Clone, Copy)]
struct Operand {
    slot: Slot,
    is_temporary: bool,
    is_constant: bool,
}

impl Compiler<'_> {
    fn section(&mut self, statements: &[Node]) -> Result<usize, Error> {
        let mut scope = Scope::default();
        for statement in statements {
            self.run(&mut scope, statement)?;
        }
        self.emit(&mut scope, Op::End)?;
        Ok(self.finish(scope) as usize)
    }

    fn finish(&mut self, scope: Scope) -> u32 {
        self.chunks.push(scope.ops);
        self.chunks.len() as u32 - 1
    }

    fn emit(&mut self, scope: &mut Scope, op: Op) -> Result<usize, Error> {
        self.size += 1;
        if self.size > MAX_CODE {
            return Err(Error::general(ErrorKind::TooLarge));
        }
        scope.ops.push(op);
        Ok(scope.ops.len() - 1)
    }

    fn slot(&mut self) -> Result<Slot, Error> {
        let slot = Slot::try_from(self.slots).map_err(|_| Error::general(ErrorKind::TooLarge))?;
        self.slots += 1;
        Ok(slot)
    }

    fn global(&mut self, name: &str) -> Result<Slot, Error> {
        if let Some(slot) = self.variables.get(name) {
            return Ok(*slot);
        }
        let slot = self.slot()?;
        self.variables.insert(name.to_owned(), slot);
        Ok(slot)
    }

    fn constant(&mut self, value: f64) -> Result<Operand, Error> {
        let slot = match self.constants.get(&value.to_bits()) {
            Some(slot) => *slot,
            None => {
                let slot = self.slot()?;
                self.constants.insert(value.to_bits(), slot);
                slot
            }
        };
        Ok(Operand {
            slot,
            is_temporary: false,
            is_constant: true,
        })
    }

    fn temporary(&mut self, scope: &mut Scope) -> Result<Operand, Error> {
        let slot = match scope.free.pop() {
            Some(slot) => slot,
            None => self.slot()?,
        };
        Ok(Operand {
            slot,
            is_temporary: true,
            is_constant: false,
        })
    }

    /// Finds the slot of a variable as seen from `scope`.
    fn variable(&mut self, scope: &Scope, name: &str) -> Result<Slot, Error> {
        match scope.names.get(name) {
            Some(slot) => Ok(*slot),
            None => self.global(&qualified(scope, name)),
        }
    }

    /// Evaluates a node only for its effects.
    fn run(&mut self, scope: &mut Scope, node: &Node) -> Result<(), Error> {
        if !node.has_effects && !matches!(node.expr, Expr::While(..)) {
            return Ok(());
        }
        match &node.expr {
            Expr::Block(nodes) => nodes.iter().try_for_each(|n| self.run(scope, n)),
            Expr::If(condition, yes, no) => {
                let skip = self.jump_if_false(scope, condition)?;
                self.run(scope, yes)?;
                if let Some(no) = no {
                    let end = self.emit(scope, Op::Jump(0))?;
                    land(scope, skip);
                    self.run(scope, no)?;
                    land(scope, end);
                } else {
                    land(scope, skip);
                }
                Ok(())
            }
            Expr::Loop(count, body) => {
                let count = self.operand(scope, count)?;
                let counter = self.temporary(scope)?;
                let floor = Op::Math1 {
                    function: Math1::Floor,
                    to: counter.slot,
                    a: count.slot,
                };
                self.emit(scope, floor)?;
                release(scope, count);
                let exit = self.emit(
                    scope,
                    Op::Count {
                        counter: counter.slot,
                        exit: 0,
                    },
                )?;
                self.run(scope, body)?;
                self.emit(scope, Op::Repeat(exit as u32))?;
                land(scope, exit);
                release(scope, counter);
                Ok(())
            }
            Expr::While(condition, body) => {
                let start = scope.ops.len() as u32;
                let exit = self.jump_if_false(scope, condition)?;
                if let Some(body) = body {
                    self.run(scope, body)?;
                }
                self.emit(scope, Op::Repeat(start))?;
                land(scope, exit);
                Ok(())
            }
            _ => {
                let result = self.operand(scope, node)?;
                release(scope, result);
                Ok(())
            }
        }
    }

    /// Returns the address of the jump, whose target is still missing.
    fn jump_if_false(&mut self, scope: &mut Scope, condition: &Node) -> Result<usize, Error> {
        let condition = self.operand(scope, condition)?;
        release(scope, condition);
        let jump = Op::JumpIfFalse {
            condition: condition.slot,
            to: 0,
        };
        self.emit(scope, jump)
    }

    /// Evaluates a node and returns where the result is. That may be a variable itself.
    fn operand(&mut self, scope: &mut Scope, node: &Node) -> Result<Operand, Error> {
        let variable = |slot| Operand {
            slot,
            is_temporary: false,
            is_constant: false,
        };
        match &node.expr {
            Expr::Number(number) => self.constant(*number),
            Expr::Variable(name) => self.variable(scope, name).map(variable),
            Expr::Assign(op, target, value) => match &target.expr {
                Expr::Memory(base, index) => self.store(scope, *op, base, index, value),
                Expr::Variable(name) => {
                    let slot = self.variable(scope, name)?;
                    if let Some(op) = op {
                        let value = self.operand(scope, value)?;
                        self.emit(scope, binary(*op, slot, slot, value.slot))?;
                        release(scope, value);
                    } else {
                        self.evaluate(scope, value, slot)?;
                    }
                    Ok(variable(slot))
                }
                _ => unreachable!("the parser accepts no other target"),
            },
            _ => {
                let result = self.temporary(scope)?;
                self.evaluate(scope, node, result.slot)?;
                Ok(result)
            }
        }
    }

    /// Like [`Self::operand`], for a result that is needed only after `others` have been
    /// evaluated. If these may change the variable, its value is copied.
    fn early_operand(
        &mut self,
        scope: &mut Scope,
        node: &Node,
        others: &[&Node],
    ) -> Result<Operand, Error> {
        let operand = self.operand(scope, node)?;
        let may_change = others.iter().any(|n| n.has_effects);
        if operand.is_temporary || operand.is_constant || !may_change {
            return Ok(operand);
        }
        let copy = self.temporary(scope)?;
        self.emit(
            scope,
            Op::Move {
                to: copy.slot,
                from: operand.slot,
            },
        )?;
        Ok(copy)
    }

    /// `base[index] = value`, or with an operator.
    fn store(
        &mut self,
        scope: &mut Scope,
        op: Option<BinaryOp>,
        base: &Node,
        index: &Node,
        value: &Node,
    ) -> Result<Operand, Error> {
        self.uses_memory = true;
        let base = self.early_operand(scope, base, &[index, value])?;
        let index = self.early_operand(scope, index, &[value])?;
        let mut value = self.operand(scope, value)?;
        if let Some(op) = op {
            let result = self.temporary(scope)?;
            let to = result.slot;
            let load = Op::Load {
                to,
                base: base.slot,
                index: index.slot,
            };
            self.emit(scope, load)?;
            self.emit(scope, binary(op, to, to, value.slot))?;
            release(scope, value);
            value = result;
        }
        let store = Op::Store {
            base: base.slot,
            index: index.slot,
            from: value.slot,
        };
        self.emit(scope, store)?;
        release(scope, index);
        release(scope, base);
        Ok(value)
    }

    /// Evaluates a node and writes the result to `to`, as the very last step. The slot may
    /// therefore be a variable that the node itself refers to.
    fn evaluate(&mut self, scope: &mut Scope, node: &Node, to: Slot) -> Result<(), Error> {
        self.nesting += 1;
        if self.nesting > MAX_NESTING {
            return Err(Error::at(node.line, ErrorKind::TooLarge, ""));
        }
        match &node.expr {
            Expr::Number(_) | Expr::Variable(_) | Expr::Assign(..) => {
                let value = self.operand(scope, node)?;
                if value.slot != to {
                    let from = value.slot;
                    self.emit(scope, Op::Move { to, from })?;
                }
                release(scope, value);
            }
            Expr::Memory(base, index) => {
                self.uses_memory = true;
                let (base, index) = self.pair(scope, base, index)?;
                let load = Op::Load {
                    to,
                    base: base.slot,
                    index: index.slot,
                };
                self.emit(scope, load)?;
            }
            Expr::Binary(op, a, b) => {
                let (a, b) = self.pair(scope, a, b)?;
                self.emit(scope, binary(*op, to, a.slot, b.slot))?;
            }
            Expr::Negate(a) => {
                let a = self.operand(scope, a)?;
                release(scope, a);
                self.emit(scope, Op::Negate { to, a: a.slot })?;
            }
            Expr::Not(a) => {
                let a = self.operand(scope, a)?;
                release(scope, a);
                self.emit(scope, Op::Not { to, a: a.slot })?;
            }
            Expr::And(a, b) => {
                let a_false = self.jump_if_false(scope, a)?;
                let b_false = self.jump_if_false(scope, b)?;
                self.set(scope, to, 1.0)?;
                let end = self.emit(scope, Op::Jump(0))?;
                land(scope, a_false);
                land(scope, b_false);
                self.set(scope, to, 0.0)?;
                land(scope, end);
            }
            Expr::Or(a, b) => {
                let a_false = self.jump_if_false(scope, a)?;
                self.set(scope, to, 1.0)?;
                let first_end = self.emit(scope, Op::Jump(0))?;
                land(scope, a_false);
                let b_false = self.jump_if_false(scope, b)?;
                self.set(scope, to, 1.0)?;
                let second_end = self.emit(scope, Op::Jump(0))?;
                land(scope, b_false);
                self.set(scope, to, 0.0)?;
                land(scope, first_end);
                land(scope, second_end);
            }
            Expr::If(condition, yes, no) => {
                let skip = self.jump_if_false(scope, condition)?;
                self.evaluate(scope, yes, to)?;
                let end = self.emit(scope, Op::Jump(0))?;
                land(scope, skip);
                match no {
                    Some(no) => self.evaluate(scope, no, to)?,
                    None => self.set(scope, to, 0.0)?,
                }
                land(scope, end);
            }
            Expr::Block(nodes) => {
                if let Some((last, others)) = nodes.split_last() {
                    others.iter().try_for_each(|n| self.run(scope, n))?;
                    self.evaluate(scope, last, to)?;
                }
            }
            Expr::Loop(..) | Expr::While(..) => {
                self.run(scope, node)?;
                self.set(scope, to, 0.0)?;
            }
            Expr::Call(name, args) => self.call(scope, name, args, node.line, to)?,
        }
        self.nesting -= 1;
        Ok(())
    }

    fn set(&mut self, scope: &mut Scope, to: Slot, value: f64) -> Result<(), Error> {
        let from = self.constant(value)?.slot;
        self.emit(scope, Op::Move { to, from })?;
        Ok(())
    }

    /// Two operands, whose slots may be used once more.
    fn pair(&mut self, scope: &mut Scope, a: &Node, b: &Node) -> Result<(Operand, Operand), Error> {
        let a = self.early_operand(scope, a, &[b])?;
        let b = self.operand(scope, b)?;
        release(scope, b);
        release(scope, a);
        Ok((a, b))
    }

    fn call(
        &mut self,
        scope: &mut Scope,
        name: &str,
        args: &[Node],
        line: u32,
        to: Slot,
    ) -> Result<(), Error> {
        let (namespace, short_name) = match name.rsplit_once('.') {
            Some((path, name)) => (qualified(scope, path), name),
            None => (name.to_owned(), name),
        };
        let function = self.functions.iter().position(|f| f.name == short_name);

        let expected = match function {
            Some(index) => self.functions[index].params.len(),
            None if name != short_name => {
                return Err(Error::at(line, ErrorKind::UnknownFunction, name));
            }
            None => match name {
                "pow" => 2,
                "memset" | "memcpy" => 3,
                "rand" | "freembuf" => 1,
                _ if Math1::by_name(name).is_some() => 1,
                _ if Math2::by_name(name).is_some() => 2,
                _ => return Err(Error::at(line, ErrorKind::UnknownFunction, name)),
            },
        };
        // `f(0)` and `f()` mean the same for functions without parameters.
        let args = if expected == 0 && args.len() == 1 && args[0].number().is_some() {
            &[]
        } else {
            args
        };
        if args.len() != expected {
            return Err(Error::at(line, ErrorKind::Arguments, name));
        }

        let mut operands = Vec::with_capacity(args.len());
        for (i, arg) in args.iter().enumerate() {
            let others: Vec<&Node> = args[i + 1..].iter().collect();
            operands.push(self.early_operand(scope, arg, &others)?);
        }
        let slots: Vec<Slot> = operands.iter().map(|o| o.slot).collect();

        if let Some(index) = function {
            let instance = self.instance(index, namespace, line)?;
            scope.depth = scope.depth.max(instance.depth);
            for (&to, &from) in instance.params.iter().zip(&slots) {
                self.emit(scope, Op::Move { to, from })?;
            }
            self.emit(scope, Op::Call(instance.chunk))?;
            let from = instance.result;
            self.emit(scope, Op::Move { to, from })?;
        } else {
            self.built_in(scope, name, &slots, to)?;
        }
        for operand in operands {
            release(scope, operand);
        }
        Ok(())
    }

    fn built_in(
        &mut self,
        scope: &mut Scope,
        name: &str,
        args: &[Slot],
        to: Slot,
    ) -> Result<(), Error> {
        let op = match (name, args) {
            ("pow", &[a, b]) => binary(BinaryOp::Pow, to, a, b),
            ("rand", &[limit]) => Op::Random { to, limit },
            // Memory cannot be given back.
            ("freembuf", &[from]) => Op::Move { to, from },
            ("memset" | "memcpy", &[a, b, count]) => {
                self.uses_memory = true;
                let op = if name == "memset" {
                    Op::Fill {
                        start: a,
                        value: b,
                        count,
                    }
                } else {
                    Op::Copy {
                        to: a,
                        from: b,
                        count,
                    }
                };
                self.emit(scope, op)?;
                Op::Move { to, from: a }
            }
            (_, &[a]) => Op::Math1 {
                function: Math1::by_name(name).expect("the name was checked"),
                to,
                a,
            },
            (_, args) => Op::Math2 {
                function: Math2::by_name(name).expect("the name was checked"),
                to,
                a: args[0],
                b: args[1],
            },
        };
        self.emit(scope, op)?;
        Ok(())
    }

    /// Compiles a function for a namespace, unless that has been done.
    fn instance(&mut self, index: usize, namespace: String, line: u32) -> Result<Instance, Error> {
        let function = &self.functions[index];
        let key = (index, namespace);
        match self.instances.get(&key) {
            Some(Some(instance)) => return Ok(instance.clone()),
            Some(None) => return Err(Error::at(line, ErrorKind::Recursion, &*function.name)),
            None => {}
        }
        self.instances.insert(key.clone(), None);
        let mut scope = Scope {
            namespace: key.1.clone(),
            instance: function.instance.clone(),
            ..Scope::default()
        };
        let mut params = Vec::new();
        for name in function.params.iter().chain(&function.locals) {
            let slot = self.slot()?;
            self.others.push(slot);
            scope.names.insert(name.clone(), slot);
            params.push(slot);
        }
        params.truncate(function.params.len());
        let result = self.slot()?;
        self.others.push(result);
        self.evaluate(&mut scope, &function.body, result)?;
        self.emit(&mut scope, Op::Return)?;
        let depth = scope.depth + 1;
        if depth > MAX_DEPTH {
            return Err(Error::at(line, ErrorKind::TooLarge, &*function.name));
        }
        let instance = Instance {
            chunk: self.finish(scope),
            params,
            result,
            depth,
        };
        self.instances.insert(key, Some(instance.clone()));
        Ok(instance)
    }
}

/// Full name of something that may belong to the instance.
fn qualified(scope: &Scope, name: &str) -> String {
    let namespace = &scope.namespace;
    if namespace.is_empty() {
        return name.to_owned();
    }
    if name == "this" {
        return namespace.clone();
    }
    if let Some(rest) = name.strip_prefix("this.") {
        return format!("{namespace}.{rest}");
    }
    let first = name.split('.').next().unwrap_or(name);
    if scope.instance.iter().any(|i| i == first) {
        return format!("{namespace}.{name}");
    }
    name.to_owned()
}

fn binary(op: BinaryOp, to: Slot, a: Slot, b: Slot) -> Op {
    match op {
        BinaryOp::Add => Op::Add { to, a, b },
        BinaryOp::Sub => Op::Sub { to, a, b },
        BinaryOp::Mul => Op::Mul { to, a, b },
        BinaryOp::Div => Op::Div { to, a, b },
        _ => Op::Binary { op, to, a, b },
    }
}

/// Lets a jump arrive at the next instruction.
fn land(scope: &mut Scope, jump: usize) {
    let target = scope.ops.len() as u32;
    match &mut scope.ops[jump] {
        Op::Jump(to) | Op::JumpIfFalse { to, .. } | Op::Count { exit: to, .. } => *to = target,
        other => unreachable!("{other:?} is no jump"),
    }
}

fn release(scope: &mut Scope, operand: Operand) {
    if operand.is_temporary {
        scope.free.push(operand.slot);
    }
}
