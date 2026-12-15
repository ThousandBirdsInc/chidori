//! Template native tier for numeric kernels (`native` feature; design
//! phase 3a spike).
//!
//! This module is SAFE code: it translates a kernel's [`KOp`] program into
//! bytes with the template emitter in `chidori-native` and hands them to
//! that crate's loader, which runs its checker before mapping anything. A
//! translation bug here can produce a wrong number, never a memory error:
//! whatever bytes come out, the checker only lets through code that stays
//! inside the kernel's `f64` register window and returns within its poll
//! budget.
//!
//! Protocol (the same one the Cranelift tier uses): native code runs from
//! kernel pc 0 and returns the index of the first op it does not implement
//! (every such op, including `Exit`, is a stub that returns its own pc);
//! the kernel interpreter continues from there. After [`POLL_BUDGET`] taken
//! back-edges it returns `POLL | target` so safe code can check the
//! interrupt flag and re-enter at `target`.

use crate::bytecode::{CmpOp, KOp, KWIN, KWIN_MASK};
use crate::exec::ArithKind;
use chidori_native::{Arith, Asm, Cc, Label, Unit};
use std::cell::OnceCell;

/// Set in the return value when the code stopped at a back-edge poll.
pub const POLL: u32 = 0x8000_0000;
/// Taken back-edges between interrupt polls (the interpreter's cadence).
pub const POLL_BUDGET: u64 = 256;

/// Per-kernel compiled unit: empty until first use, then `None` (declined)
/// or the mapped code. A pure performance side effect — never serialized,
/// and a cloned kernel compiles again on its own first activation.
#[derive(Default)]
pub struct TemplateCache(OnceCell<Option<Unit>>);

impl TemplateCache {
    pub fn get(&self, code: &[KOp]) -> Option<&Unit> {
        self.0.get_or_init(|| compile(code)).as_ref()
    }
}

impl Clone for TemplateCache {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl std::fmt::Debug for TemplateCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TemplateCache")
    }
}

fn slot(r: u16) -> u32 {
    (r as usize & KWIN_MASK) as u32
}

fn arith_of(kind: ArithKind) -> Option<Arith> {
    match kind {
        ArithKind::Sub => Some(Arith::Sub),
        ArithKind::Mul => Some(Arith::Mul),
        ArithKind::Div => Some(Arith::Div),
        _ => None,
    }
}

struct Emit {
    a: Asm,
    /// one label per kernel pc, plus one past the end
    labels: Vec<Label>,
    /// out-of-line `spend; jz poll; jmp target` for conditional back-edges
    stubs: Vec<(Label, u16)>,
    /// poll exits, one per distinct back-edge target
    polls: Vec<(u16, Label)>,
}

impl Emit {
    fn poll(&mut self, t: u16) -> Label {
        if let Some(&(_, l)) = self.polls.iter().find(|(pt, _)| *pt == t) {
            return l;
        }
        let l = self.a.label();
        self.polls.push((t, l));
        l
    }

    /// Unconditional jump from `pc` to kernel pc `t`.
    fn jump(&mut self, pc: usize, t: u16) {
        if t as usize <= pc {
            let poll = self.poll(t);
            self.a.spend();
            self.a.jcc(Cc::E, poll);
        }
        self.a.jmp(self.labels[t as usize]);
    }

    /// Where a conditional branch from `pc` to `t` should jump.
    fn dest(&mut self, pc: usize, t: u16) -> Label {
        if t as usize <= pc {
            let l = self.a.label();
            self.stubs.push((l, t));
            l
        } else {
            self.labels[t as usize]
        }
    }

    /// `xmm0 = a`, `xmm1 = b` are loaded; branch to `t` when
    /// `cmp(a, b) == if_true`, with IEEE unordered semantics (every
    /// comparison with NaN is false except `!=`).
    fn cond(&mut self, pc: usize, cmp: CmpOp, if_true: bool, t: u16) {
        let d = self.dest(pc, t);
        self.cond_to(cmp, if_true, d);
    }

    /// As [`Emit::cond`], to an explicit label.
    fn cond_to(&mut self, cmp: CmpOp, if_true: bool, d: Label) {
        let a = &mut self.a;
        match cmp {
            CmpOp::Lt | CmpOp::Le => a.cmp10(),
            _ => a.cmp01(),
        }
        match (cmp, if_true) {
            (CmpOp::Lt | CmpOp::Gt, true) => a.jcc(Cc::A, d),
            (CmpOp::Lt | CmpOp::Gt, false) => a.jcc(Cc::Be, d),
            (CmpOp::Le | CmpOp::Ge, true) => a.jcc(Cc::Ae, d),
            (CmpOp::Le | CmpOp::Ge, false) => a.jcc(Cc::B, d),
            (CmpOp::Eq | CmpOp::StrictEq, true) | (CmpOp::Ne | CmpOp::StrictNe, false) => {
                let skip = a.label();
                a.jcc(Cc::P, skip);
                a.jcc(Cc::E, d);
                a.bind(skip);
            }
            (CmpOp::Eq | CmpOp::StrictEq, false) | (CmpOp::Ne | CmpOp::StrictNe, true) => {
                a.jcc(Cc::Ne, d);
                a.jcc(Cc::P, d);
            }
        }
    }
}

/// Translate `code` and load it. `None` when nothing in it is worth
/// running natively, a target is malformed, or the loader declines.
pub fn compile(code: &[KOp]) -> Option<Unit> {
    let n = code.len();
    if n == 0 || n > u16::MAX as usize {
        return None;
    }
    let in_range = |t: u16| (t as usize) < n;
    let mut a = Asm::new();
    let labels: Vec<Label> = (0..=n).map(|_| a.label()).collect();
    let mut e = Emit {
        a,
        labels,
        stubs: Vec::new(),
        polls: Vec::new(),
    };
    // Entry dispatch: re-entry after a poll lands on a back-edge target.
    let mut entries: Vec<u16> = Vec::new();
    for (pc, op) in code.iter().enumerate() {
        let t = match *op {
            KOp::Br { target }
            | KOp::AddKBr { target, .. }
            | KOp::BrCmp { target, .. }
            | KOp::BrCmpK { target, .. }
            | KOp::BrFalsy { target, .. }
            | KOp::BrTruthy { target, .. } => target,
            _ => continue,
        };
        if !in_range(t) {
            return None;
        }
        if t as usize <= pc && t != 0 && !entries.contains(&t) {
            entries.push(t);
        }
    }
    for &t in &entries {
        e.a.cmp_entry(t as u32);
        e.a.jcc(Cc::E, e.labels[t as usize]);
    }
    let mut native_ops = 0usize;
    for (pc, op) in code.iter().enumerate() {
        e.a.bind(e.labels[pc]);
        native_ops += 1;
        match *op {
            KOp::Mov { dst, src } => {
                e.a.load0(slot(src));
                e.a.store0(slot(dst));
            }
            KOp::Mov2 { d1, s1, d2, s2 } => {
                e.a.load0(slot(s1));
                e.a.store0(slot(d1));
                e.a.load0(slot(s2));
                e.a.store0(slot(d2));
                // skip the landing-pad copy of the second op
                e.a.jmp(e.labels[(pc + 2).min(n)]);
            }
            KOp::Const { dst, k } => {
                e.a.const0(k);
                e.a.store0(slot(dst));
            }
            KOp::Add { dst, a, b } => {
                e.a.load0(slot(a));
                e.a.load1(slot(b));
                e.a.arith(Arith::Add);
                e.a.store0(slot(dst));
            }
            KOp::AddK { dst, a, k } => {
                e.a.load0(slot(a));
                e.a.const1(k);
                e.a.arith(Arith::Add);
                e.a.store0(slot(dst));
            }
            KOp::AddKBr { dst, a, k, target } => {
                e.a.load0(slot(a));
                e.a.const1(k);
                e.a.arith(Arith::Add);
                e.a.store0(slot(dst));
                e.jump(pc, target);
            }
            KOp::Arith { kind, dst, a, b } if arith_of(kind).is_some() => {
                e.a.load0(slot(a));
                e.a.load1(slot(b));
                e.a.arith(arith_of(kind)?);
                e.a.store0(slot(dst));
            }
            KOp::ArithK { kind, dst, a, k } if arith_of(kind).is_some() => {
                e.a.load0(slot(a));
                e.a.const1(k);
                e.a.arith(arith_of(kind)?);
                e.a.store0(slot(dst));
            }
            KOp::ArithAdd {
                kind,
                dst,
                a,
                b,
                d2,
                a2,
                b2,
            } if arith_of(kind).is_some() => {
                e.a.load0(slot(a));
                e.a.load1(slot(b));
                e.a.arith(arith_of(kind)?);
                e.a.store0(slot(dst));
                e.a.load0(slot(a2));
                e.a.load1(slot(b2));
                e.a.arith(Arith::Add);
                e.a.store0(slot(d2));
                e.a.jmp(e.labels[(pc + 2).min(n)]);
            }
            KOp::ArithKAdd {
                kind,
                dst,
                a,
                k,
                d2,
                a2,
                b2,
            } if arith_of(kind).is_some() => {
                e.a.load0(slot(a));
                e.a.const1(k);
                e.a.arith(arith_of(kind)?);
                e.a.store0(slot(dst));
                e.a.load0(slot(a2));
                e.a.load1(slot(b2));
                e.a.arith(Arith::Add);
                e.a.store0(slot(d2));
                e.a.jmp(e.labels[(pc + 2).min(n)]);
            }
            // `-x` as `x * -1`: exact for every input, signed zeros and
            // infinities included.
            KOp::Neg { dst, src } => {
                e.a.load0(slot(src));
                e.a.const1(-1.0);
                e.a.arith(Arith::Mul);
                e.a.store0(slot(dst));
            }
            // Truthiness is `x != 0 && !NaN`: after comparing with zero,
            // "equal or unordered" is exactly ZF.
            KOp::BrFalsy { src, target } => {
                e.a.load0(slot(src));
                e.a.const1(0.0);
                e.a.cmp01();
                let d = e.dest(pc, target);
                e.a.jcc(Cc::E, d);
            }
            KOp::BrTruthy { src, target } => {
                e.a.load0(slot(src));
                e.a.const1(0.0);
                e.a.cmp01();
                let d = e.dest(pc, target);
                e.a.jcc(Cc::Ne, d);
            }
            // A comparison materialized as 1.0 / 0.0.
            KOp::CmpSet { cmp, dst, a, b } => {
                let (yes, end) = (e.a.label(), e.a.label());
                e.a.load0(slot(a));
                e.a.load1(slot(b));
                e.cond_to(cmp, true, yes);
                e.a.const0(0.0);
                e.a.store0(slot(dst));
                e.a.jmp(end);
                e.a.bind(yes);
                e.a.const0(1.0);
                e.a.store0(slot(dst));
                e.a.bind(end);
            }
            KOp::Br { target } => e.jump(pc, target),
            KOp::BrCmp {
                cmp,
                a,
                b,
                if_true,
                target,
            } => {
                e.a.load0(slot(a));
                e.a.load1(slot(b));
                e.cond(pc, cmp, if_true, target);
            }
            KOp::BrCmpK {
                cmp,
                a,
                k,
                if_true,
                target,
            } => {
                e.a.load0(slot(a));
                e.a.const1(k);
                e.cond(pc, cmp, if_true, target);
            }
            // Everything else — element access, calls, `Exit` — hands
            // control back to the kernel interpreter at this op.
            _ => {
                native_ops -= 1;
                e.a.ret_imm(pc as u32);
            }
        }
    }
    if native_ops == 0 {
        return None;
    }
    // Falling past the last op reports pc == len, exactly where the
    // interpreter loop would be.
    e.a.bind(e.labels[n]);
    e.a.ret_imm(n as u32);
    for (l, t) in std::mem::take(&mut e.stubs) {
        let poll = e.poll(t);
        e.a.bind(l);
        e.a.spend();
        e.a.jcc(Cc::E, poll);
        e.a.jmp(e.labels[t as usize]);
    }
    for (t, l) in std::mem::take(&mut e.polls) {
        e.a.bind(l);
        e.a.ret_imm(POLL | t as u32);
    }
    Unit::new(&e.a.finish()?, KWIN)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tier falls back silently when the checker declines, so a checker
    /// rule that rejected the emitter's own loop shape would only show up as
    /// lost speed. Pin that a loop with every kind of back-edge loads.
    #[test]
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    fn loops_pass_the_checker() {
        let code = [
            KOp::Const { dst: 0, k: 0.0 },
            KOp::BrCmpK {
                cmp: CmpOp::Ge,
                a: 0,
                k: 10.0,
                if_true: true,
                target: 6,
            },
            KOp::BrTruthy { src: 1, target: 1 },
            KOp::BrCmpK {
                cmp: CmpOp::Lt,
                a: 1,
                k: 3.0,
                if_true: true,
                target: 2,
            },
            KOp::AddKBr {
                dst: 0,
                a: 0,
                k: 1.0,
                target: 1,
            },
            KOp::Br { target: 1 },
            KOp::Exit {
                resume_ip: 0,
                shape: 0,
            },
        ];
        assert!(compile(&code).is_some());
    }
}
