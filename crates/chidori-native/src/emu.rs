//! Value-level emulators of the template sets: what each instruction does
//! to the window, the scratch registers, the flags and the budget.
//!
//! These are the processor semantics the correctness proofs in
//! [`crate::tier`] are stated against, so they are trusted. Each is written
//! from the architecture manual with its own decoder, independently of the
//! checker, and cross-checked against hardware: `tests/fuzz.rs` runs random
//! and mutated x86-64 programs on the processor and here and compares
//! windows and return values; `tests/a64.rs` compares the arm64 emulator
//! with x86-64 run natively on the same programs, and its encodings with
//! LLVM's assembler.
//!
//! Scratch registers and flags start undefined. Reading one before
//! anything wrote it ends the run with [`Outcome::Undefined`]: the result
//! would depend on what the caller left there. Anything the checker
//! exists to prevent (an access outside the window, a jump outside the
//! code, an undecodable instruction) ends it with [`Outcome::Fault`].
//! Where whether that happens depends on data (a register's contents, an
//! operand field), the instruction records the outcome in the machine's
//! `fault` and finishes with a placeholder value, and the driver ends the
//! run after it; so the machine state after an instruction has the same
//! shape whichever way it went, which keeps the model checker's view of
//! the program counter and of what is defined exact (`crate::tier`).
//!
//! Each emulator is a [`Machine`]: one instruction at a time, a
//! conditional jump reported as a [`Step::branch`] for the driver to take
//! or not. [`drive`] is the plain loop the tests use; the proofs drive the
//! same machines by splitting at each conditional jump, so that every path
//! they follow has a known program counter.
//!
//! Arithmetic is [`Hardware`]: Rust's `f64` arithmetic, which is IEEE 754
//! binary64 with round-to-nearest-even, as SSE2 and A64 compute it under
//! the default control registers (MXCSR / FPCR) that Linux gives a
//! process. Comparisons are Rust's `f64` comparisons. Which NaN an
//! operation returns is not modelled; results are compared with
//! [`chidori_kspec::same`].

use chidori_kspec::{Bin, Fpu};

/// The processor's arithmetic: IEEE 754 binary64, round-to-nearest-even.
#[derive(Clone, Copy, Debug, Default)]
pub struct Hardware;

impl Fpu for Hardware {
    fn bin(&mut self, op: Bin, a: f64, b: f64) -> f64 {
        match op {
            Bin::Add => a + b,
            Bin::Sub => a - b,
            Bin::Mul => a * b,
            Bin::Div => a / b,
        }
    }
}

/// How an emulated run ended.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Outcome {
    /// Returned; the result register if it was fully written.
    Ret(Option<u32>),
    /// Reached one of the `stop` offsets (after at least one instruction).
    Stop(usize),
    /// Read a scratch register or the flags before anything defined them.
    Undefined,
    /// Something the checker exists to prevent.
    Fault(&'static str),
    /// `max_steps` instructions ran without any of the above.
    OutOfSteps,
}

/// Where a run starts and when it stops early.
#[derive(Clone, Copy, Debug)]
pub struct Start<'a> {
    /// Byte offset of the first instruction.
    pub at: usize,
    /// The entry selector (`edx` / `w2`).
    pub entry: u32,
    /// Stop on reaching any of these byte offsets, after the first step.
    pub stop: &'a [usize],
    pub max_steps: u64,
}

impl Start<'_> {
    /// A whole run from offset 0.
    pub fn whole(entry: u32) -> Start<'static> {
        Start {
            at: 0,
            entry,
            stop: &[],
            max_steps: 10_000_000,
        }
    }
}

/// What one instruction did to control flow: a struct of two options
/// rather than one enum, so that whether an instruction is a conditional
/// jump never depends on data (a model checker that cannot tell whether
/// a step faulted must not be led to consider it a jump to anywhere).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Step {
    /// `Some`: the run ended.
    pub end: Option<Outcome>,
    /// `Some(target)` for a conditional jump: the program counter is
    /// already past it; when `taken`, continue at `target` instead
    /// (checked to be inside the code). (Not an `Option<(bool, usize)>`:
    /// that keeps `None` in a spare value of the `bool`, and a symbolic
    /// `taken` would make the jump itself look uncertain.)
    pub branch: Option<usize>,
    pub taken: bool,
}

impl Step {
    /// Continue at the machine's (updated) program counter.
    pub const NEXT: Step = Step {
        end: None,
        branch: None,
        taken: false,
    };

    pub fn end(o: Outcome) -> Step {
        Step {
            end: Some(o),
            ..Step::NEXT
        }
    }

    pub fn branch(taken: bool, target: usize) -> Step {
        Step {
            end: None,
            branch: Some(target),
            taken,
        }
    }
}

/// An emulated processor: its registers, and one instruction of it.
pub trait Machine {
    /// Byte offset of the next instruction.
    fn pc(&self) -> usize;
    fn set_pc(&mut self, pc: usize);
    /// Run the instruction at `pc()`.
    fn step<F: Fpu>(&mut self, f: &mut F, code: &[u8], w: &mut [f64], budget: &mut u64) -> Step;
    /// The first fault or undefined read an instruction recorded; the run
    /// ends with it after that instruction.
    fn fault(&self) -> Option<Outcome>;
}

/// Record `o` unless an earlier fault is recorded.
fn fail(fault: &mut Option<Outcome>, o: Outcome) {
    if fault.is_none() {
        *fault = Some(o);
    }
}

/// Record `o` if `ok` does not hold.
fn check(fault: &mut Option<Outcome>, ok: bool, o: &'static str) {
    if !ok {
        fail(fault, Outcome::Fault(o));
    }
}

/// The value of a register, or a placeholder and `o` recorded when it is
/// undefined.
fn def_or<T: Default>(fault: &mut Option<Outcome>, x: Option<T>, o: Outcome) -> T {
    match x {
        Some(v) => v,
        None => {
            fail(fault, o);
            T::default()
        }
    }
}

/// [`def_or`] with [`Outcome::Undefined`].
fn def<T: Default>(fault: &mut Option<Outcome>, x: Option<T>) -> T {
    def_or(fault, x, Outcome::Undefined)
}

/// Run `m` until it returns, faults, reaches a `stop` offset after the
/// first instruction, or has run `max_steps` instructions.
pub fn drive<M: Machine, F: Fpu>(
    m: &mut M,
    f: &mut F,
    code: &[u8],
    w: &mut [f64],
    budget: &mut u64,
    stop: &[usize],
    max_steps: u64,
) -> Outcome {
    for n in 0..max_steps {
        if n > 0 && stop.contains(&m.pc()) {
            return Outcome::Stop(m.pc());
        }
        let s = m.step(f, code, w, budget);
        if let Some(o) = m.fault() {
            return o;
        }
        if let Some(o) = s.end {
            return o;
        }
        if let (Some(target), true) = (s.branch, s.taken) {
            m.set_pc(target);
        }
    }
    Outcome::OutOfSteps
}

fn u32_at(code: &[u8], at: usize) -> Option<u32> {
    let b = code.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// The window slot an x86 displacement `d` addresses, and whether it is
/// a valid one (a multiple of 8 inside a window of `len` slots); slot 0
/// when it is not.
fn window(d: u32, len: usize) -> (usize, bool) {
    let i = (d / 8) as usize;
    let ok = d.is_multiple_of(8) && i < len;
    (if ok { i } else { 0 }, ok)
}

fn parity(v: u64) -> bool {
    (v as u8).count_ones().is_multiple_of(2)
}

/// Condition flags, packed into the bits of a byte. (Not a tuple of
/// `bool`s: in an `Option` of one, `None` is a spare value of a `bool`,
/// so with symbolic flags a model checker cannot tell whether they are
/// defined.)
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Flags(u8);

impl Flags {
    pub fn new<const K: usize>(f: [bool; K]) -> Flags {
        let mut b = 0;
        for (i, &x) in f.iter().enumerate() {
            b |= (x as u8) << i;
        }
        Flags(b)
    }

    pub fn get<const K: usize>(self) -> [bool; K] {
        let mut f = [false; K];
        for (i, x) in f.iter_mut().enumerate() {
            *x = self.0 >> i & 1 == 1;
        }
        f
    }
}

/// The x86-64 registers the templates use; `None` until written.
#[derive(Clone, Copy, Debug)]
pub struct X86 {
    pub pc: usize,
    /// `edx`, the entry selector.
    pub entry: u32,
    pub x0: Option<f64>,
    pub x1: Option<f64>,
    pub rax: Option<u64>,
    /// [zf, pf, cf]
    pub flags: Option<Flags>,
    pub fault: Option<Outcome>,
}

impl X86 {
    /// At `pc` with entry selector `entry`, scratch state undefined.
    pub fn new(pc: usize, entry: u32) -> Self {
        X86 {
            pc,
            entry,
            x0: None,
            x1: None,
            rax: None,
            flags: None,
            fault: None,
        }
    }
}

impl Machine for X86 {
    fn pc(&self) -> usize {
        self.pc
    }

    fn fault(&self) -> Option<Outcome> {
        self.fault
    }

    fn set_pc(&mut self, pc: usize) {
        self.pc = pc;
    }

    fn step<F: Fpu>(&mut self, f: &mut F, code: &[u8], w: &mut [f64], budget: &mut u64) -> Step {
        let pc = self.pc;
        let Some(rest) = code.get(pc..) else {
            return Step::end(Outcome::Fault("pc outside code"));
        };
        let end = Step::end;
        let fault = &mut self.fault;
        // Each arm advances `pc` before anything else, and records rather
        // than returns a fault that depends on data (see the module
        // documentation).
        match rest {
            [0xF2, 0x0F, 0x10, 0x87, ..] | [0xF2, 0x0F, 0x10, 0x8F, ..] => {
                self.pc += 8;
                let Some(d) = u32_at(code, pc + 4) else {
                    return end(Outcome::Fault("truncated"));
                };
                let (i, ok) = window(d, w.len());
                check(fault, ok, "window access");
                if rest[3] == 0x87 {
                    self.x0 = Some(w[i]);
                } else {
                    self.x1 = Some(w[i]);
                }
            }
            [0xF2, 0x0F, 0x11, 0x87, ..] => {
                self.pc += 8;
                let Some(d) = u32_at(code, pc + 4) else {
                    return end(Outcome::Fault("truncated"));
                };
                let (i, ok) = window(d, w.len());
                check(fault, ok, "window access");
                w[i] = def(fault, self.x0);
            }
            [0xF2, 0x0F, op @ (0x58 | 0x59 | 0x5C | 0x5E), 0xC1, ..] => {
                self.pc += 4;
                let (a, b) = (def(fault, self.x0), def(fault, self.x1));
                let op = match op {
                    0x58 => Bin::Add,
                    0x59 => Bin::Mul,
                    0x5C => Bin::Sub,
                    _ => Bin::Div,
                };
                self.x0 = Some(f.bin(op, a, b));
            }
            [0x48, 0xB8, ..] => {
                self.pc += 10;
                let (Some(lo), Some(hi)) = (u32_at(code, pc + 2), u32_at(code, pc + 6)) else {
                    return end(Outcome::Fault("truncated"));
                };
                self.rax = Some(lo as u64 | (hi as u64) << 32);
            }
            [0x66, 0x48, 0x0F, 0x6E, r @ (0xC0 | 0xC8), ..] => {
                self.pc += 5;
                let v = def(fault, self.rax);
                if *r == 0xC0 {
                    self.x0 = Some(f64::from_bits(v));
                } else {
                    self.x1 = Some(f64::from_bits(v));
                }
            }
            [0x66, 0x0F, 0x2E, r @ (0xC1 | 0xC8), ..] => {
                self.pc += 4;
                let (a, b) = (def(fault, self.x0), def(fault, self.x1));
                let (l, r) = if *r == 0xC1 { (a, b) } else { (b, a) };
                self.flags = Some(Flags::new(if l.is_nan() || r.is_nan() {
                    [true, true, true]
                } else {
                    [l == r, false, l < r]
                }));
            }
            [0x48, 0x83, 0xEE, 0x01, ..] => {
                self.pc += 4;
                let new = budget.wrapping_sub(1);
                self.flags = Some(Flags::new([new == 0, parity(new), *budget < 1]));
                *budget = new;
            }
            [0x81, 0xFA, ..] => {
                self.pc += 6;
                let Some(imm) = u32_at(code, pc + 2) else {
                    return end(Outcome::Fault("truncated"));
                };
                let r = self.entry.wrapping_sub(imm);
                self.flags = Some(Flags::new([r == 0, parity(r as u64), self.entry < imm]));
            }
            [0xB8, ..] => {
                self.pc += 5;
                let Some(imm) = u32_at(code, pc + 1) else {
                    return end(Outcome::Fault("truncated"));
                };
                self.rax = Some(imm as u64);
            }
            [0x0F, cc @ (0x82..=0x87 | 0x8A | 0x8B), ..] => {
                self.pc += 6;
                let Some(rel) = u32_at(code, pc + 2) else {
                    return end(Outcome::Fault("truncated"));
                };
                let [zf, pf, cf] = def(fault, self.flags).get();
                let taken = match cc {
                    0x82 => cf,
                    0x83 => !cf,
                    0x84 => zf,
                    0x85 => !zf,
                    0x86 => cf || zf,
                    0x87 => !cf && !zf,
                    0x8A => pf,
                    _ => !pf,
                };
                let t = self.pc as i64 + rel as i32 as i64;
                if t < 0 || t as usize >= code.len() {
                    if taken {
                        return end(Outcome::Fault("jump outside code"));
                    }
                    return Step::NEXT;
                }
                return Step::branch(taken, t as usize);
            }
            [0xE9, ..] => {
                let Some(rel) = u32_at(code, pc + 1) else {
                    return end(Outcome::Fault("truncated"));
                };
                let t = pc as i64 + 5 + rel as i32 as i64;
                if t < 0 || t as usize >= code.len() {
                    return end(Outcome::Fault("jump outside code"));
                }
                self.pc = t as usize;
            }
            [0xC3, ..] => return end(Outcome::Ret(self.rax.map(|v| v as u32))),
            _ => return end(Outcome::Fault("undecodable instruction reached")),
        }
        Step::NEXT
    }
}

/// Run x86-64 `code` over `w` with `budget` in `rsi`.
pub fn x86(code: &[u8], w: &mut [f64], budget: &mut u64, start: Start<'_>) -> Outcome {
    let mut m = X86::new(start.at, start.entry);
    drive(
        &mut m,
        &mut Hardware,
        code,
        w,
        budget,
        start.stop,
        start.max_steps,
    )
}

/// `i & mask == pat`, deciding on the top byte `top` (`i`'s) first.
fn is(i: u32, top: u8, mask: u32, pat: u32) -> bool {
    top & (mask >> 24) as u8 == (pat >> 24) as u8 && i & mask == pat
}

fn sext(v: u32, bits: u32) -> i64 {
    ((v as i64) << (64 - bits)) >> (64 - bits)
}

/// The arm64 registers the templates use; `None` until written. `w0` is
/// modelled as "still the window pointer or not"; any access through it
/// once destroyed is a fault.
#[derive(Clone, Copy, Debug)]
pub struct A64 {
    /// Byte offset of the next word.
    pub pc: usize,
    /// `w2`, the entry selector.
    pub entry: u32,
    pub d: [Option<f64>; 2],
    pub x9: Option<u64>,
    /// `None`: `x0` is still the window pointer.
    pub w0: Option<u32>,
    pub w0_full: bool,
    /// [n, z, c, v]
    pub nzcv: Option<Flags>,
    pub fault: Option<Outcome>,
}

impl A64 {
    /// At `pc` with entry selector `entry`, scratch state undefined.
    pub fn new(pc: usize, entry: u32) -> Self {
        A64 {
            pc,
            entry,
            d: [None, None],
            x9: None,
            w0: None,
            w0_full: false,
            nzcv: None,
            fault: None,
        }
    }
}

impl Machine for A64 {
    fn pc(&self) -> usize {
        self.pc
    }

    fn fault(&self) -> Option<Outcome> {
        self.fault
    }

    fn set_pc(&mut self, pc: usize) {
        self.pc = pc;
    }

    fn step<F: Fpu>(&mut self, f: &mut F, code: &[u8], w: &mut [f64], budget: &mut u64) -> Step {
        let end = Step::end;
        if !code.len().is_multiple_of(4) || !self.pc.is_multiple_of(4) {
            return end(Outcome::Fault("not whole words"));
        }
        let Some(i) = u32_at(code, self.pc) else {
            return end(Outcome::Fault("pc outside code"));
        };
        let words = (code.len() / 4) as i64;
        let at = (self.pc / 4) as i64;
        let (rd, rn, rm) = (i & 31, (i >> 5) & 31, (i >> 16) & 31);
        // Advanced before anything else, so that every way through this
        // step leaves the same `pc` behind but a taken jump's (which
        // keeps the model checker's view of `pc` a constant; see
        // `crate::tier`'s proofs).
        self.pc += 4;
        // The top byte holds no operand field in any template, so it is a
        // known constant to the model checker even when operands are not;
        // testing it first (in `is`) keeps the decoding of a symbolic word
        // from considering every instruction.
        let top = code[self.pc - 1];
        let fault = &mut self.fault;
        // A register number outside d0/d1 is recorded and then read as
        // d0/d1 (`& 1`), so that it cannot index out of bounds.
        let (fd, fn_, fm) = ((rd & 1) as usize, (rn & 1) as usize, (rm & 1) as usize);
        if is(i, top, 0xFFC0_0000, 0xFD40_0000) || is(i, top, 0xFFC0_0000, 0xFD00_0000) {
            // ldr / str Dt, [Xn, #imm12*8]
            let slot = ((i >> 10) & 0xFFF) as usize;
            check(
                fault,
                rn == 0 && rd <= 1,
                "memory access through another register",
            );
            check(fault, self.w0.is_none(), "window pointer destroyed");
            let ok = slot < w.len();
            check(fault, ok, "window access");
            let slot = if ok { slot } else { 0 };
            if i & 0x0040_0000 != 0 {
                self.d[fd] = Some(w[slot]);
            } else {
                let v = def(fault, self.d[fd]);
                w[slot] = v;
                // Unchanged; written so that the register is defined
                // after this word however it decodes.
                self.d[fd] = Some(v);
            }
        } else if is(i, top, 0xFFE0_0C00, 0x1E60_0800) {
            // fmul / fdiv / fadd / fsub Dd, Dn, Dm
            let ok = rd <= 1 && rn <= 1 && rm <= 1;
            check(fault, ok, "float register outside d0/d1");
            let (a, b) = (def(fault, self.d[fn_]), def(fault, self.d[fm]));
            let op = match (i >> 12) & 0xF {
                0 => Bin::Mul,
                1 => Bin::Div,
                2 => Bin::Add,
                3 => Bin::Sub,
                _ => return end(Outcome::Fault("undecodable instruction reached")),
            };
            self.d[fd] = Some(f.bin(op, a, b));
        } else if is(i, top, 0xFFE0_FC1F, 0x1E60_2000) {
            // fcmp Dn, Dm
            check(fault, rn <= 1 && rm <= 1, "float register outside d0/d1");
            let (a, b) = (def(fault, self.d[fn_]), def(fault, self.d[fm]));
            self.nzcv = Some(Flags::new(if a.is_nan() || b.is_nan() {
                [false, false, true, true]
            } else if a == b {
                [false, true, true, false]
            } else if a < b {
                [true, false, false, false]
            } else {
                [false, false, true, false]
            }));
        } else if is(i, top, 0xFF80_0000, 0xD280_0000) || is(i, top, 0xFF80_0000, 0xF280_0000) {
            // movz / movk Xd, #imm16, lsl #(16*hw)
            check(fault, rd == 9, "wide move to another register");
            let sh = 16 * ((i >> 21) & 3);
            let imm = ((i >> 5) & 0xFFFF) as u64;
            if top & 0x20 == 0 {
                self.x9 = Some(imm << sh);
            } else {
                let old = def_or(fault, self.x9, Outcome::Fault("stale x9"));
                self.x9 = Some(old & !(0xFFFF << sh) | imm << sh);
            }
        } else if is(i, top, 0xFFFF_FC00, 0x9E67_0000) {
            // fmov Dd, Xn
            check(fault, rn == 9 && rd <= 1, "fmov between other registers");
            let v = def_or(fault, self.x9, Outcome::Fault("stale x9"));
            self.d[fd] = Some(f64::from_bits(v));
            // A constant is consumed once; a second fmov without a fresh
            // movz would be reading a value the unit rule forbids.
            self.x9 = None;
        } else if is(i, top, !0, 0xF100_0421) {
            // subs x1, x1, #1
            let x1 = *budget;
            let r = x1.wrapping_sub(1);
            let v = (x1 as i64).checked_sub(1).is_none();
            self.nzcv = Some(Flags::new([(r as i64) < 0, r == 0, x1 >= 1, v]));
            *budget = r;
        } else if is(i, top, 0xFFC0_03FF, 0x7100_005F) {
            // cmp w2, #imm12
            let imm = (i >> 10) & 0xFFF;
            let r = self.entry.wrapping_sub(imm);
            let v = (self.entry as i32).checked_sub(imm as i32).is_none();
            self.nzcv = Some(Flags::new([(r as i32) < 0, r == 0, self.entry >= imm, v]));
        } else if is(i, top, 0xFFE0_0000, 0x5280_0000) {
            // movz Wd, #imm16
            check(fault, rd == 0, "move to another register");
            self.w0 = Some((i >> 5) & 0xFFFF);
            self.w0_full = false;
        } else if is(i, top, 0xFFE0_0000, 0x72A0_0000) {
            // movk Wd, #imm16, lsl #16
            check(fault, rd == 0, "move to another register");
            let lo = def_or(
                fault,
                self.w0,
                Outcome::Fault("w0 built from the window pointer"),
            );
            self.w0 = Some(lo & 0xFFFF | ((i >> 5) & 0xFFFF) << 16);
            self.w0_full = true;
        } else if is(i, top, !0, 0xD65F_03C0) {
            return end(match self.w0 {
                Some(v) if self.w0_full => Outcome::Ret(Some(v)),
                Some(_) => Outcome::Ret(None),
                None => Outcome::Fault("returned the window pointer"),
            });
        } else if is(i, top, 0xFF00_0010, 0x5400_0000) {
            let [n, z, c, v] = def(fault, self.nzcv).get();
            let base = match (i >> 1) & 7 {
                0 => z,
                1 => c,
                2 => n,
                3 => v,
                4 => c && !z,
                5 => n == v,
                6 => n == v && !z,
                _ => true,
            };
            let taken = if i & 1 == 1 && i & 0xF != 0xF {
                !base
            } else {
                base
            };
            let t = at + sext((i >> 5) & 0x7FFFF, 19);
            if t < 0 || t >= words {
                if taken {
                    return end(Outcome::Fault("jump outside code"));
                }
                return Step::NEXT;
            }
            return Step::branch(taken, t as usize * 4);
        } else if is(i, top, 0xFC00_0000, 0x1400_0000) {
            let t = at + sext(i & 0x03FF_FFFF, 26);
            if t < 0 || t >= words {
                return end(Outcome::Fault("jump outside code"));
            }
            self.pc = t as usize * 4;
            return Step::NEXT;
        } else {
            fail(fault, Outcome::Fault("undecodable instruction reached"));
        }
        Step::NEXT
    }
}

/// Run A64 `code` over `w` with `budget` in `x1`.
pub fn a64(code: &[u8], w: &mut [f64], budget: &mut u64, start: Start<'_>) -> Outcome {
    let mut m = A64::new(start.at, start.entry);
    drive(
        &mut m,
        &mut Hardware,
        code,
        w,
        budget,
        start.stop,
        start.max_steps,
    )
}
