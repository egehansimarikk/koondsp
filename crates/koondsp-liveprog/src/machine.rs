// SPDX-License-Identifier: GPL-3.0-or-later

use std::{fmt, hint::black_box, sync::Arc};

use crate::{
    compiler::{MAX_DEPTH, MAX_SLOTS, Op, SAMPLE_RATE, SAMPLES},
    error::ErrorKind,
    parser::CLOSE,
    program::{Program, Values},
};

/// Numbers that fit in the memory of a script: 21 seconds at 48 kHz.
const MEMORY: usize = 1 << 20;
/// How much a script may do per second of sound. An instruction takes about a nanosecond.
const WORK_PER_SECOND: f64 = 300e6;
/// What it can save up for work that it does only now and then.
const MAX_WORK: i64 = 1_000_000;
/// Limit for `@init`, which does not run on the audio thread.
const INIT_WORK: i64 = 300_000_000;
/// Functions such as `sin` take as long as this many other instructions.
const FUNCTION_WORK: i64 = 8;
/// Frames without a valid result until a script is given up.
const MAX_INVALID: u32 = 4800;
/// Highest output. What is above cannot be meant and would only occupy the limiter.
const MAX_LEVEL: f64 = 100.0;

/// A running script with its variables and memory.
pub struct Machine {
    program: Arc<Program>,
    /// As many as a `u16` can address, so that no access has to be checked.
    slots: Box<[f64; MAX_SLOTS]>,
    memory: Vec<f64>,
    values: Values,
    /// Work that the script may still do, and what is added with every frame.
    work: i64,
    work_per_frame: i64,
    invalid: u32,
    random: u64,
    failure: Option<ErrorKind>,
}

impl fmt::Debug for Machine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Machine")
            .field("failure", &self.failure)
            .finish_non_exhaustive()
    }
}

impl Machine {
    /// Prepares a script for playing, which includes running `@init` and `@slider`. This
    /// allocates and may take a while, so it must not happen on the audio thread.
    ///
    /// # Errors
    /// Fails if the script takes too long.
    pub fn new(
        program: Arc<Program>,
        sample_rate: f64,
        values: &Values,
    ) -> Result<Self, ErrorKind> {
        let slots = vec![0.0; MAX_SLOTS].into_boxed_slice();
        let slots = slots.try_into().expect("the length is the same");
        let mut memory = Vec::new();
        if program.code.uses_memory {
            memory = vec![0.0; MEMORY];
            // The system only provides memory once it is written to. That must not happen later,
            // on the audio thread.
            for page in memory.chunks_mut(512) {
                page[0] = black_box(0.0);
            }
        }
        let mut machine = Self {
            program,
            slots,
            memory,
            values: *values,
            work: INIT_WORK,
            work_per_frame: (WORK_PER_SECOND / sample_rate) as i64,
            invalid: 0,
            random: 0x2545_f491_4f6c_dd1d,
            failure: None,
        };
        for (slot, value) in &machine.program.code.constants {
            machine.slots[usize::from(*slot)] = *value;
        }
        machine.slots[SAMPLE_RATE] = sample_rate;
        machine.write_values();
        machine.run(machine.program.code.init)?;
        if let Some(slider) = machine.program.code.slider {
            machine.run(slider)?;
        }
        machine.work = MAX_WORK;
        Ok(machine)
    }

    #[must_use]
    pub const fn program(&self) -> &Arc<Program> {
        &self.program
    }

    /// Why the script has been stopped, if it has. Sound then passes through unchanged.
    #[must_use]
    pub const fn failure(&self) -> Option<ErrorKind> {
        self.failure
    }

    /// Changes parameters and runs `@slider`. Without that section, only code in `@sample` that
    /// uses the parameters directly notices.
    pub fn set_values(&mut self, values: &Values) {
        if self.values == *values {
            return;
        }
        self.values = *values;
        self.write_values();
        if self.failure.is_none()
            && let Some(slider) = self.program.code.slider
        {
            self.failure = self.run(slider).err();
        }
    }

    fn write_values(&mut self) {
        for (slot, value) in self.program.code.params.iter().zip(self.values.iter()) {
            self.slots[usize::from(*slot)] = value;
        }
    }

    /// Runs `@sample` for one frame.
    #[inline]
    pub fn process(&mut self, frame: [f64; 2]) -> [f64; 2] {
        if self.failure.is_some() {
            return frame;
        }
        for (slot, x) in SAMPLES.into_iter().zip(frame) {
            self.slots[slot] = x;
        }
        self.work = (self.work + self.work_per_frame).min(MAX_WORK);
        if let Err(failure) = self.run(self.program.code.sample) {
            self.failure = Some(failure);
            return frame;
        }
        let output = SAMPLES.map(|slot| self.slots[slot]);
        if output.iter().all(|x| x.is_finite()) {
            self.invalid = 0;
            return output.map(|x| x.clamp(-MAX_LEVEL, MAX_LEVEL));
        }
        self.invalid += 1;
        if self.invalid > MAX_INVALID {
            self.failure = Some(ErrorKind::NotANumber);
        }
        frame
    }

    /// Clears vanishingly small variables, which would slow the processor down during silence.
    /// Call it once per block.
    pub fn flush_denormals(&mut self) {
        for slot in &self.program.code.variables {
            let x = &mut self.slots[usize::from(*slot)];
            if x.abs() < 1e-200 {
                *x = 0.0;
            }
        }
    }

    /// Executes code from an address to the end of the section.
    fn run(&mut self, start: u32) -> Result<(), ErrorKind> {
        let ops = self.program.code.ops.as_slice();
        let slots = &mut *self.slots;
        let memory = self.memory.as_mut_slice();
        let mut calls = [0u32; MAX_DEPTH];
        let mut depth = 0;
        let mut work = self.work;
        let mut next = start as usize;
        macro_rules! slot {
            ($slot:expr) => {
                slots[usize::from($slot)]
            };
        }
        let result = loop {
            let op = ops[next];
            next += 1;
            work -= 1;
            match op {
                Op::Move { to, from } => slot!(to) = slot!(from),
                Op::Add { to, a, b } => slot!(to) = slot!(a) + slot!(b),
                Op::Sub { to, a, b } => slot!(to) = slot!(a) - slot!(b),
                Op::Mul { to, a, b } => slot!(to) = slot!(a) * slot!(b),
                Op::Div { to, a, b } => slot!(to) = slot!(a) / slot!(b),
                Op::Binary { op, to, a, b } => {
                    work -= 1;
                    slot!(to) = op.apply(slot!(a), slot!(b));
                }
                Op::Negate { to, a } => slot!(to) = -slot!(a),
                Op::Not { to, a } => slot!(to) = f64::from(u8::from(slot!(a).abs() < CLOSE)),
                Op::Math1 { function, to, a } => {
                    work -= FUNCTION_WORK;
                    slot!(to) = function.apply(slot!(a));
                }
                Op::Math2 { function, to, a, b } => {
                    work -= FUNCTION_WORK;
                    slot!(to) = function.apply(slot!(a), slot!(b));
                }
                Op::Random { to, limit } => {
                    self.random ^= self.random << 13;
                    self.random ^= self.random >> 7;
                    self.random ^= self.random << 17;
                    let fraction = (self.random >> 11) as f64 / (1u64 << 53) as f64;
                    slot!(to) = slot!(limit) * fraction;
                }
                Op::Load { to, base, index } => {
                    let address = address(slot!(base) + slot!(index));
                    slot!(to) = memory.get(address).copied().unwrap_or(0.0);
                }
                Op::Store { base, index, from } => {
                    let address = address(slot!(base) + slot!(index));
                    if let Some(cell) = memory.get_mut(address) {
                        let x = slot!(from);
                        // Fading echoes must not slow the processor down.
                        *cell = if x.abs() < 1e-200 { 0.0 } else { x };
                    }
                }
                Op::Fill {
                    start,
                    value,
                    count,
                } => {
                    let range = range(slot!(start), slot!(count), memory.len());
                    work -= range.len() as i64 / 4;
                    if work < 0 {
                        break Err(ErrorKind::TooSlow);
                    }
                    memory[range].fill(slot!(value));
                }
                Op::Copy { to, from, count } => {
                    let source = range(slot!(from), slot!(count), memory.len());
                    let target = range(slot!(to), slot!(count), memory.len());
                    let length = source.len().min(target.len());
                    work -= length as i64 / 4;
                    if work < 0 {
                        break Err(ErrorKind::TooSlow);
                    }
                    memory.copy_within(source.start..source.start + length, target.start);
                }
                Op::Jump(to) => next = to as usize,
                Op::Repeat(to) => {
                    if work < 0 {
                        break Err(ErrorKind::TooSlow);
                    }
                    next = to as usize;
                }
                Op::JumpIfFalse { condition, to } => {
                    if slot!(condition).abs() < CLOSE {
                        next = to as usize;
                    }
                }
                Op::Count { counter, exit } => {
                    if slot!(counter) >= 1.0 {
                        slot!(counter) -= 1.0;
                    } else {
                        next = exit as usize;
                    }
                }
                Op::Call(to) => {
                    // The compiler has made sure that there are enough levels.
                    calls[depth] = next as u32;
                    depth += 1;
                    next = to as usize;
                }
                Op::Return => {
                    depth -= 1;
                    next = calls[depth] as usize;
                }
                Op::End => {
                    break if work < 0 {
                        Err(ErrorKind::TooSlow)
                    } else {
                        Ok(())
                    };
                }
            }
        };
        self.work = work;
        result
    }
}

/// Position in the memory. Those below 0 become one that does not exist.
#[inline]
fn address(position: f64) -> usize {
    let position = position + CLOSE;
    if position >= 0.0 {
        position as usize
    } else {
        usize::MAX
    }
}

/// The part of a range that exists.
fn range(start: f64, count: f64, length: usize) -> std::ops::Range<usize> {
    let start = address(start).min(length);
    let count = (count + CLOSE).max(0.0) as usize;
    start..start.saturating_add(count).min(length)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn machine(source: &str) -> Machine {
        let program = Program::compile(source).unwrap_or_else(|e| panic!("{e}\n{source}"));
        let values = program.defaults();
        Machine::new(Arc::new(program), 48_000.0, &values).unwrap()
    }

    /// Value of `spl0` after running the code once.
    #[track_caller]
    fn check(code: &str, expected: f64) {
        let mut machine = machine(&format!("@sample\n{code}"));
        machine.process([0.5, 0.25]);
        // Not the output, whose level is limited.
        let result = machine.slots[0];
        assert!((result - expected).abs() < 1e-12, "{code}: {result}");
    }

    #[test]
    fn expressions_and_assignments() {
        check("spl0 = 3 + 4 * x", 3.0);
        check("x = y = 2; x += 3; x *= y; spl0 = x - 1", 9.0);
        check("spl0 = spl0 > spl1 ? 7 : 8", 7.0);
        check("spl0 = (spl0 < spl1 ? 7)", 0.0);
        check("spl0 = !spl0 || spl1 && 0", 0.0);
        check("X = 2; spl0 = x ^ 3 + -X", 6.0);
        check("spl0 = srate / 1000 + num_ch", 50.0);
        check("x = 5; spl0 = (x = 3; x + 1)", 4.0);
        check(
            "spl0 = max(min(3, 2), 1) + sqr(3) + floor(2.7) + sign(-4)",
            12.0,
        );
        check("spl0 = atan2(1, 1) * 4 - $pi + abs(-2)", 2.0);
        check("spl0 = 1e-6 ? 1 : 2", 2.0);
        check("x = 13; x %= 8; x |= 2; x <<= 2; spl0 = x ~ 1", 29.0);
    }

    #[test]
    fn operands_keep_the_value_they_had() {
        check("x = 1; spl0 = x + (x = 5)", 6.0);
        check("x = 1; y = x + (x += 1) * 10; spl0 = y", 21.0);
        check(
            "function f() (x += 1; x); x = 1; spl0 = x * 100 + f() * 10 + f()",
            123.0,
        );
        check("x = 2; m = 10; m[x] = (x = 3; 8); spl0 = 10[2]", 8.0);
        check(
            "function f(a, b) (a * 10 + b); x = 1; spl0 = f(x, x = 2)",
            12.0,
        );
        check("x = 0; x = x || (x = 1; 0); spl0 = x", 0.0);
    }

    #[test]
    fn loops_and_memory() {
        check("loop(5, x += 2; y += x); spl0 = y", 30.0);
        check("loop(-1, x = 1); loop(2.9, x += 1); spl0 = x", 2.0);
        check("i = 0; while(i < 10) ( i += 3; ); spl0 = i", 12.0);
        check("i = 5; while(i -= 1; i > 2); spl0 = i", 2.0);
        check(
            "b = 100; loop(4, b[i] = i * i; i += 1); spl0 = b[3] + 101[] + b[2.9]",
            14.0,
        );
        check("m[1] = 2; m[1] += 3; m[1] *= 2; spl0 = m[1]", 10.0);
        check(
            "memset(10, 3, 5); memcpy(20, 12, 10); spl0 = 22[0] + 23[0] + 14[0]",
            6.0,
        );
        // Outside of the memory, nothing happens.
        check(
            "(-5)[0] = 1; 1e30[0] = 1; memset(-3, 9, 10); spl0 = (-5)[0] + 1e30[0] + 2[0]",
            0.0,
        );
        check("x = 0/0; x[0] = 4; spl0 = x[0]", 0.0);
    }

    #[test]
    fn functions_have_arguments_locals_and_instances() {
        check(
            "function add(a, b) (a + b); spl0 = add(add(1, 2), add(3, 4))",
            10.0,
        );
        check(
            "function f(a) local(t) (t = a * 2; t); t = 5; f(3); spl0 = t",
            5.0,
        );
        check(
            "function set(x) (this.v = x); function get() instance(v) (v); \
             a.set(1); b.set(2); spl0 = a.get() * 10 + b.get() + a.v * 100",
            112.0,
        );
        // Without a prefix, the name of the function is the namespace.
        check("function set(x) (this.v = x); set(4); spl0 = set.v", 4.0);
        check(
            "function inc() (this.n += 1); function twice() instance(deep) \
             (this.inc(); this.sub.inc(); deep.inc(); deep.inc()); \
             o.twice(); spl0 = o.n * 100 + o.sub.n * 10 + o.deep.n",
            112.0,
        );
    }

    #[test]
    fn sections_run_when_they_should() {
        let source = "a:1<0,10>A\nb:2<0,10>B\n@init\nb = 2; n = 100;\n@slider\nn += 1; k = a * 10;\n\
                      @sample\nspl0 = n; spl1 = k + b;";
        let mut machine = machine(source);
        assert_eq!(machine.process([0.0; 2]), [MAX_LEVEL, 12.0]);
        let program = Arc::clone(machine.program());
        assert!(program.has_slider_section());
        let chosen = BTreeMap::from([("a".to_owned(), 3.0), ("b".to_owned(), 99.0)]);
        machine.set_values(&program.values(&chosen));
        assert_eq!(machine.process([0.0; 2])[1], 40.0);
    }

    #[test]
    fn values_replace_the_constants_of_jamesdsp_scripts() {
        let source = "desc: x\n//Width:3<0,6,0.1>Width\nnone:<0,6>X\n@init\nwidth = 3;\nnone = 5;\n\
                      half = width / 2;\n@sample\nspl0 = half; spl1 = none;";
        let program = Arc::new(Program::compile(source).unwrap());
        assert!(!program.has_slider_section());
        assert_eq!(program.metadata().params[1].default, 5.0);
        let values = program.values(&BTreeMap::from([("Width".to_owned(), 1.0)]));
        let mut machine = Machine::new(program, 48_000.0, &values).unwrap();
        assert_eq!(machine.process([0.0; 2]), [0.5, 5.0]);
    }

    #[test]
    fn scripts_that_never_end_are_stopped() {
        for code in [
            "while(1);",
            "while(1) (x += 1);",
            "loop(1e30, x += 1);",
            "loop(1e30, loop(1e30, x += 1));",
            "loop(1e5, memset(0, 0, 1e6));",
        ] {
            let mut sample = machine(&format!("@sample\n{code}\nspl0 = 0;"));
            assert_eq!(sample.process([0.5, 0.25]), [0.5, 0.25], "{code}");
            assert_eq!(sample.failure(), Some(ErrorKind::TooSlow), "{code}");
            assert_eq!(sample.process([0.5, 0.25]), [0.5, 0.25], "{code}");
        }
        let program = Program::compile("@init\nwhile(1);\n@sample\n1;").unwrap();
        let values = program.defaults();
        let failure = Machine::new(Arc::new(program), 48_000.0, &values).unwrap_err();
        assert_eq!(failure, ErrorKind::TooSlow);

        // A bit too much in every frame, and the same amount only now and then.
        let heavy = "loop(20000, x += 1);";
        let mut always = machine(&format!("@sample\n{heavy}"));
        let mut rarely = machine(&format!("@sample\n(n += 1) >= 256 ? (n = 0; {heavy})"));
        for _ in 0..48_000 {
            always.process([0.0; 2]);
            rarely.process([0.0; 2]);
        }
        assert_eq!(always.failure(), Some(ErrorKind::TooSlow));
        assert_eq!(rarely.failure(), None);
    }

    #[test]
    fn invalid_results_never_leave_the_machine() {
        let mut machine = machine("@sample\nspl0 += (n += 1) == 2 ? 1 / 0 : 1;");
        assert_eq!(machine.process([0.5, 0.5]), [1.5, 0.5]);
        assert_eq!(machine.process([0.5, 0.5]), [0.5, 0.5]);
        assert_eq!(machine.process([0.5, 0.5]), [1.5, 0.5]);

        let mut poisoned = self::machine("@sample\nx = x + 0 / 0; spl0 = x;");
        for _ in 0..=MAX_INVALID {
            assert_eq!(poisoned.process([0.5, 0.5]), [0.5, 0.5]);
        }
        assert_eq!(poisoned.failure(), Some(ErrorKind::NotANumber));
    }

    #[test]
    fn tiny_variables_are_cleared_but_not_constants() {
        let mut machine = machine("@sample\nx = x == 0 ? 1e-250 : x; y = 1e-250; spl0 = x > 0;");
        machine.process([0.0; 2]);
        machine.flush_denormals();
        let used = &machine.program.code;
        let is_small = |slot: &u16| machine.slots[usize::from(*slot)] == 1e-250;
        assert!(!used.variables.iter().any(is_small));
        assert!(used.constants.iter().any(|(slot, _)| is_small(slot)));
    }

    #[test]
    fn random_numbers_stay_in_their_range() {
        let mut machine = machine("@sample\nspl0 = rand(2);");
        let values: Vec<f64> = (0..1000).map(|_| machine.process([0.0; 2])[0]).collect();
        assert!(values.iter().all(|x| (0.0..2.0).contains(x)));
        let mean = values.iter().sum::<f64>() / 1000.0;
        assert!((mean - 1.0).abs() < 0.1, "{mean}");
    }

    #[test]
    fn mistakes_are_found_by_the_compiler() {
        use ErrorKind::{Arguments, NoSample, Recursion, TooLarge, UnknownFunction};
        for (code, line, kind) in [
            ("@init\nx = 1;", None, NoSample),
            ("@sample\n\nx = fft(1, 2);", Some(3), UnknownFunction),
            ("@sample\nx = sin(1, 2);", Some(2), Arguments),
            ("@sample\nfunction f(a) (a);\nf();", Some(3), Arguments),
            ("@sample\nfunction f() (f());\nf();", Some(2), Recursion),
            (
                "@sample\nfunction a() (b());\nfunction b() (a());\na();",
                Some(3),
                Recursion,
            ),
        ] {
            let error = Program::compile(code).unwrap_err();
            assert_eq!((error.line, error.kind), (line, kind), "{code}");
        }

        // Each function calls two instances of the one before.
        let mut code = "@sample\nfunction f0() (this.x += 1);\n".to_owned();
        for i in 1..40 {
            let before = i - 1;
            code += &format!("function f{i}() (this.a.f{before}(); this.b.f{before}());\n");
        }
        code += "o.f39();";
        assert_eq!(Program::compile(&code).unwrap_err().kind, TooLarge);

        // Deep expressions in deep calls must not overflow the stack of the compiler.
        let mut code = "@sample\nfunction f0() (1);\n".to_owned();
        for i in 1..60 {
            let sum = "+1".repeat(180);
            code += &format!("function f{i}() (f{}(){sum});\n", i - 1);
        }
        code += "f59();";
        assert_eq!(Program::compile(&code).unwrap_err().kind, TooLarge);
    }
}
