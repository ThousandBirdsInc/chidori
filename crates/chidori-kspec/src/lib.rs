//! Reference semantics of the `chidori-js` kernel register ops that the
//! template native tier (`chidori-native`) implements.
//!
//! Two layers, both plain safe Rust over `f64` register windows:
//!
//! - **Scalar ops** ([`add`], [`sub`], [`mul`], [`div`], [`neg`],
//!   [`cmp`], [`truthy`], [`flag`]). These are not a copy of the
//!   interpreter: the kernel interpreter in `chidori-js` calls them for
//!   every numeric op the native tier implements, so the specification is
//!   the code that runs and cannot drift from it.
//! - **Register ops** ([`NOp`], [`step`], [`run`]): one op over the
//!   register window, and the native tier's run protocol (run from an
//!   entry pc until the first op the tier does not implement, or until the
//!   poll budget is spent on taken back-edges). `chidori-js` translates
//!   its `KOp`s into [`NOp`]s field by field (`native::lower`), and the
//!   native tier compiles [`NOp`]s, so what is compiled is exactly what
//!   [`step`] describes. The interpreter's own register routing is a twin
//!   of [`step`]; `chidori-js` tests the two against each other.
//!
//! `chidori-native` proves (Kani, see its `tier` module) that the machine
//! code it emits for each [`NOp`] computes [`step`], and that a whole
//! compiled program computes [`run`].
//!
//! Values are compared with [`same`]: bit-identical, or both NaN. Which
//! NaN an arithmetic op returns is not fixed by Rust (nor by ECMAScript),
//! so the interpreter itself does not pin NaN bits either.
#![no_std]
#![forbid(unsafe_code)]

/// Registers in one kernel window (a power of two).
pub const KWIN: usize = 32;
/// `KWIN - 1`, the register index mask.
pub const KWIN_MASK: usize = KWIN - 1;

/// One kernel register window.
pub type Window = [f64; KWIN];

/// The window slot register `r` names: every access is masked, which is
/// an identity on the indices translation produces (`< n_regs <= KWIN`).
#[inline(always)]
pub fn reg(r: u16) -> usize {
    r as usize & KWIN_MASK
}

/// `a + b` (numeric `+`; strings never reach kernels).
#[inline(always)]
pub fn add(a: f64, b: f64) -> f64 {
    a + b
}

/// `a - b`
#[inline(always)]
pub fn sub(a: f64, b: f64) -> f64 {
    a - b
}

/// `a * b`
#[inline(always)]
pub fn mul(a: f64, b: f64) -> f64 {
    a * b
}

/// `a / b`
#[inline(always)]
pub fn div(a: f64, b: f64) -> f64 {
    a / b
}

/// `-x`
#[inline(always)]
pub fn neg(x: f64) -> f64 {
    -x
}

/// ToBoolean restricted to `Number`: false for `0`, `-0`, and NaN.
#[inline(always)]
pub fn truthy(x: f64) -> bool {
    x != 0.0 && !x.is_nan()
}

/// A boolean as a kernel register holds it.
#[inline(always)]
pub fn flag(b: bool) -> f64 {
    if b {
        1.0
    } else {
        0.0
    }
}

/// A numeric comparison. On numbers `==` and `===` agree, as do `!=` and
/// `!==`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cmp {
    Eq,
    Ne,
    Lt,
    Gt,
    Le,
    Ge,
}

/// IEEE comparison: every comparison with NaN is false except `!=`.
#[inline(always)]
pub fn cmp(c: Cmp, a: f64, b: f64) -> bool {
    match c {
        Cmp::Eq => a == b,
        Cmp::Ne => a != b,
        Cmp::Lt => a < b,
        Cmp::Gt => a > b,
        Cmp::Le => a <= b,
        Cmp::Ge => a >= b,
    }
}

/// The four IEEE arithmetic ops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bin {
    Add,
    Sub,
    Mul,
    Div,
}

/// `a <op> b`
#[inline(always)]
pub fn bin(op: Bin, a: f64, b: f64) -> f64 {
    match op {
        Bin::Add => add(a, b),
        Bin::Sub => sub(a, b),
        Bin::Mul => mul(a, b),
        Bin::Div => div(a, b),
    }
}

/// Where [`step_with`] and [`run_with`] get their arithmetic from.
/// [`Ieee`] is the one that defines the kernel ops; the native tier's
/// proofs also instantiate it with an arbitrary function, to show that the
/// machine code routes the right operands to the right operation whatever
/// the operation computes.
pub trait Fpu {
    fn bin(&mut self, op: Bin, a: f64, b: f64) -> f64;
}

/// IEEE 754 binary64 arithmetic: [`bin`].
#[derive(Clone, Copy, Debug, Default)]
pub struct Ieee;

impl Fpu for Ieee {
    #[inline(always)]
    fn bin(&mut self, op: Bin, a: f64, b: f64) -> f64 {
        bin(op, a, b)
    }
}

/// The kernel ops the native tier implements, plus [`NOp::Other`] for
/// every op it hands back to the interpreter. Field meanings are those of
/// the `chidori-js` `KOp` of the same shape; registers are masked with
/// [`reg`]. A fused op (`Mov2`, `BinAdd`, `BinKAdd`) runs both halves and
/// continues two ops on, skipping the unfused landing pad that follows it.
///
/// `repr(u8)` gives it a separate tag: with a niche-encoded one, a model
/// checker reads the tag out of bytes it shares with symbolic operands
/// and loses track of which op it is looking at. It also lays each
/// variant out in field order, which is chosen so that the constant `k`
/// sits at byte offset 8 in every variant that has one (`BinKAdd` puts it
/// first). With `k` elsewhere, CBMC 6.11 failed to read some of the
/// variant's other fields back as the constants they are, so the code
/// emitted for a concrete op looked symbolic to it, and per-op proofs
/// that take a minute or two ran out of memory instead.
#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(u8)]
pub enum NOp {
    /// `w[dst] = w[src]`
    Mov { dst: u16, src: u16 },
    /// `w[dst] = k`
    Const { dst: u16, k: f64 },
    /// `w[dst] = w[a] <op> w[b]`
    Bin { op: Bin, dst: u16, a: u16, b: u16 },
    /// `w[dst] = w[a] <op> k`
    BinK { op: Bin, dst: u16, a: u16, k: f64 },
    /// `w[dst] = -w[src]`
    Neg { dst: u16, src: u16 },
    /// `Mov` then `Mov`
    Mov2 { d1: u16, s1: u16, d2: u16, s2: u16 },
    /// `Bin` then `w[d2] = w[a2] + w[b2]`
    BinAdd {
        op: Bin,
        dst: u16,
        a: u16,
        b: u16,
        d2: u16,
        a2: u16,
        b2: u16,
    },
    /// `BinK` then `w[d2] = w[a2] + w[b2]`
    BinKAdd {
        k: f64,
        op: Bin,
        dst: u16,
        a: u16,
        d2: u16,
        a2: u16,
        b2: u16,
    },
    /// `w[dst] = w[a] + k`, then jump to `target`
    AddKBr {
        dst: u16,
        a: u16,
        target: u16,
        k: f64,
    },
    /// jump to `target` when `w[src]` is falsy
    BrFalsy { src: u16, target: u16 },
    /// jump to `target` when `w[src]` is truthy
    BrTruthy { src: u16, target: u16 },
    /// `w[dst] = cmp(w[a], w[b]) ? 1 : 0`
    CmpSet { cmp: Cmp, dst: u16, a: u16, b: u16 },
    /// jump to `target`
    Br { target: u16 },
    /// jump to `target` when `cmp(w[a], w[b]) == if_true`
    BrCmp {
        cmp: Cmp,
        a: u16,
        b: u16,
        if_true: bool,
        target: u16,
    },
    /// jump to `target` when `cmp(w[a], k) == if_true`
    BrCmpK {
        cmp: Cmp,
        a: u16,
        if_true: bool,
        target: u16,
        k: f64,
    },
    /// Any op the native tier does not implement.
    Other,
}

/// Where control goes after one op.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    /// Continue at this pc without a branch.
    Next(usize),
    /// A taken branch to this pc (a back-edge when it is `<=` the op's pc).
    Jump(usize),
    /// The op is [`NOp::Other`]: the interpreter must run it.
    Stop,
}

/// Run the op at `pc` over `w`.
#[inline(always)]
pub fn step(op: NOp, pc: usize, w: &mut Window) -> Flow {
    step_with(&mut Ieee, op, pc, w)
}

/// [`step`] with the arithmetic of `f`.
#[inline(always)]
pub fn step_with<F: Fpu>(f: &mut F, op: NOp, pc: usize, w: &mut Window) -> Flow {
    let branch = |taken: bool, target: u16| {
        if taken {
            Flow::Jump(target as usize)
        } else {
            Flow::Next(pc + 1)
        }
    };
    match op {
        NOp::Mov { dst, src } => w[reg(dst)] = w[reg(src)],
        NOp::Const { dst, k } => w[reg(dst)] = k,
        NOp::Bin { op, dst, a, b } => w[reg(dst)] = f.bin(op, w[reg(a)], w[reg(b)]),
        NOp::BinK { op, dst, a, k } => w[reg(dst)] = f.bin(op, w[reg(a)], k),
        NOp::Neg { dst, src } => w[reg(dst)] = neg(w[reg(src)]),
        NOp::Mov2 { d1, s1, d2, s2 } => {
            w[reg(d1)] = w[reg(s1)];
            w[reg(d2)] = w[reg(s2)];
            return Flow::Next(pc + 2);
        }
        NOp::BinAdd {
            op,
            dst,
            a,
            b,
            d2,
            a2,
            b2,
        } => {
            w[reg(dst)] = f.bin(op, w[reg(a)], w[reg(b)]);
            w[reg(d2)] = f.bin(Bin::Add, w[reg(a2)], w[reg(b2)]);
            return Flow::Next(pc + 2);
        }
        NOp::BinKAdd {
            op,
            dst,
            a,
            k,
            d2,
            a2,
            b2,
        } => {
            w[reg(dst)] = f.bin(op, w[reg(a)], k);
            w[reg(d2)] = f.bin(Bin::Add, w[reg(a2)], w[reg(b2)]);
            return Flow::Next(pc + 2);
        }
        NOp::AddKBr { dst, a, k, target } => {
            w[reg(dst)] = f.bin(Bin::Add, w[reg(a)], k);
            return Flow::Jump(target as usize);
        }
        NOp::BrFalsy { src, target } => return branch(!truthy(w[reg(src)]), target),
        NOp::BrTruthy { src, target } => return branch(truthy(w[reg(src)]), target),
        NOp::CmpSet { cmp: c, dst, a, b } => w[reg(dst)] = flag(cmp(c, w[reg(a)], w[reg(b)])),
        NOp::Br { target } => return Flow::Jump(target as usize),
        NOp::BrCmp {
            cmp: c,
            a,
            b,
            if_true,
            target,
        } => return branch(cmp(c, w[reg(a)], w[reg(b)]) == if_true, target),
        NOp::BrCmpK {
            cmp: c,
            a,
            k,
            if_true,
            target,
        } => return branch(cmp(c, w[reg(a)], k) == if_true, target),
        NOp::Other => return Flow::Stop,
    }
    Flow::Next(pc + 1)
}

/// How a run of the native tier ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    /// Stopped at this pc: the first op the tier does not implement, or
    /// `code.len()` when control ran past the last op. The interpreter
    /// continues here.
    Done(usize),
    /// The budget ran out on a taken back-edge to this pc: the caller
    /// polls for an interrupt and re-enters here.
    Poll(usize),
    /// `max_steps` ops ran without either.
    OutOfSteps,
}

/// The native tier's protocol: run `code` from `entry` over `w`. Every
/// taken back-edge (a jump to a pc `<=` its own) spends one unit of
/// `budget` (at least 1 on entry), and the run stops with [`Exit::Poll`]
/// when the budget reaches zero. This is the kernel interpreter's own
/// loop with its every-256-back-edges interrupt poll made explicit.
pub fn run(code: &[NOp], w: &mut Window, entry: usize, budget: &mut u64, max_steps: usize) -> Exit {
    run_with(&mut Ieee, code, w, entry, budget, max_steps)
}

/// [`run`] with the arithmetic of `f`.
pub fn run_with<F: Fpu>(
    f: &mut F,
    code: &[NOp],
    w: &mut Window,
    entry: usize,
    budget: &mut u64,
    max_steps: usize,
) -> Exit {
    let n = code.len();
    let mut pc = entry;
    for _ in 0..max_steps {
        if pc >= n {
            return Exit::Done(n);
        }
        match step_with(f, code[pc], pc, w) {
            Flow::Stop => return Exit::Done(pc),
            Flow::Next(p) => pc = p,
            Flow::Jump(t) => {
                if t <= pc {
                    *budget -= 1;
                    if *budget == 0 {
                        return Exit::Poll(t);
                    }
                }
                pc = t;
            }
        }
    }
    Exit::OutOfSteps
}

/// The same `Number`: bit-identical, or both NaN.
pub fn same(a: f64, b: f64) -> bool {
    a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comparisons_follow_ieee() {
        let nan = f64::NAN;
        for c in [Cmp::Eq, Cmp::Lt, Cmp::Gt, Cmp::Le, Cmp::Ge] {
            assert!(!cmp(c, nan, 1.0) && !cmp(c, 1.0, nan));
        }
        assert!(cmp(Cmp::Ne, nan, nan));
        assert!(cmp(Cmp::Eq, 0.0, -0.0));
        assert!(!truthy(-0.0) && !truthy(nan) && truthy(-1.0));
    }

    #[test]
    fn fused_ops_skip_their_landing_pad() {
        let mut w = [0.0; KWIN];
        w[1] = 2.0;
        let op = NOp::Mov2 {
            d1: 0,
            s1: 1,
            d2: 2,
            s2: 1,
        };
        assert_eq!(step(op, 3, &mut w), Flow::Next(5));
        assert_eq!((w[0], w[2]), (2.0, 2.0));
    }

    #[test]
    fn run_polls_on_the_last_unit_of_budget() {
        // 0: w0 += 1, back to 0
        let code = [NOp::AddKBr {
            dst: 0,
            a: 0,
            k: 1.0,
            target: 0,
        }];
        let mut w = [0.0; KWIN];
        let mut budget = 3;
        assert_eq!(run(&code, &mut w, 0, &mut budget, 100), Exit::Poll(0));
        assert_eq!((w[0], budget), (3.0, 0));
    }
}
