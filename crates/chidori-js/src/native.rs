//! Template native tier for numeric kernels (`native` feature; design
//! phase 3a spike).
//!
//! This module is SAFE code: it maps a kernel's [`KOp`] program onto the
//! reference ops of `chidori-kspec` ([`lower`], field for field) and hands
//! them to `chidori-native`, which translates them to templates, runs its
//! checker and maps the result. A translation bug can produce a wrong
//! number, never a memory error: whatever bytes come out, the checker only
//! lets through code that stays inside the kernel's `f64` register window
//! and returns within its poll budget. That the numbers are right is
//! proved in `chidori-native` (`tier::proofs`) against
//! [`chidori_kspec::step`], whose arithmetic and comparisons are the very
//! functions the kernel interpreter calls.
//!
//! Protocol (the same one the Cranelift tier uses): native code runs from
//! kernel pc 0 and returns the index of the first op it does not implement
//! (every such op, including `Exit`, is a stub that returns its own pc);
//! the kernel interpreter continues from there. After [`POLL_BUDGET`] taken
//! back-edges it returns `POLL | target` so safe code can check the
//! interrupt flag and re-enter at `target`.

use crate::bytecode::KOp;
use crate::exec::ArithKind;
use chidori_kspec::{Bin, NOp};
use chidori_native::Unit;
use std::cell::OnceCell;

/// Set in the return value when the code stopped at a back-edge poll.
pub const POLL: u32 = chidori_native::tier::POLL;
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

/// The IEEE ops among the arithmetic kinds; the rest (`%`, `**`, bitwise)
/// stay with the interpreter.
fn bin(kind: ArithKind) -> Option<Bin> {
    match kind {
        ArithKind::Sub => Some(Bin::Sub),
        ArithKind::Mul => Some(Bin::Mul),
        ArithKind::Div => Some(Bin::Div),
        _ => None,
    }
}

/// The reference op a kernel op is, field for field; [`NOp::Other`] for
/// every op the native tier leaves to the interpreter. What the native
/// tier compiles, and what its proofs are about, is the result.
pub fn lower(op: &KOp) -> NOp {
    match *op {
        KOp::Mov { dst, src } => NOp::Mov { dst, src },
        KOp::Mov2 { d1, s1, d2, s2 } => NOp::Mov2 { d1, s1, d2, s2 },
        KOp::Const { dst, k } => NOp::Const { dst, k },
        KOp::Add { dst, a, b } => NOp::Bin {
            op: Bin::Add,
            dst,
            a,
            b,
        },
        KOp::AddK { dst, a, k } => NOp::BinK {
            op: Bin::Add,
            dst,
            a,
            k,
        },
        KOp::AddKBr { dst, a, k, target } => NOp::AddKBr { dst, a, k, target },
        KOp::Arith { kind, dst, a, b } => match bin(kind) {
            Some(op) => NOp::Bin { op, dst, a, b },
            None => NOp::Other,
        },
        KOp::ArithK { kind, dst, a, k } => match bin(kind) {
            Some(op) => NOp::BinK { op, dst, a, k },
            None => NOp::Other,
        },
        KOp::ArithAdd {
            kind,
            dst,
            a,
            b,
            d2,
            a2,
            b2,
        } => match bin(kind) {
            Some(op) => NOp::BinAdd {
                op,
                dst,
                a,
                b,
                d2,
                a2,
                b2,
            },
            None => NOp::Other,
        },
        KOp::ArithKAdd {
            kind,
            dst,
            a,
            k,
            d2,
            a2,
            b2,
        } => match bin(kind) {
            Some(op) => NOp::BinKAdd {
                op,
                dst,
                a,
                k,
                d2,
                a2,
                b2,
            },
            None => NOp::Other,
        },
        KOp::Neg { dst, src } => NOp::Neg { dst, src },
        KOp::BrFalsy { src, target } => NOp::BrFalsy { src, target },
        KOp::BrTruthy { src, target } => NOp::BrTruthy { src, target },
        KOp::CmpSet { cmp, dst, a, b } => NOp::CmpSet {
            cmp: cmp.num(),
            dst,
            a,
            b,
        },
        KOp::Br { target } => NOp::Br { target },
        KOp::BrCmp {
            cmp,
            a,
            b,
            if_true,
            target,
        } => NOp::BrCmp {
            cmp: cmp.num(),
            a,
            b,
            if_true,
            target,
        },
        KOp::BrCmpK {
            cmp,
            a,
            k,
            if_true,
            target,
        } => NOp::BrCmpK {
            cmp: cmp.num(),
            a,
            k,
            if_true,
            target,
        },
        // Element access, calls, `Exit`, ...
        _ => NOp::Other,
    }
}

/// Translate `code` and load it. `None` when nothing in it is worth
/// running natively, a target is malformed, or the loader declines.
pub fn compile(code: &[KOp]) -> Option<Unit> {
    let ops: Vec<NOp> = code.iter().map(lower).collect();
    chidori_native::tier::compile(&ops)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bytecode::{CmpOp, KWIN};
    use crate::exec::{exec_fn_kernel_code, FnKernelOut};

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
        fn reg(&mut self) -> u16 {
            self.below(6) as u16
        }
        fn f64(&mut self) -> f64 {
            match self.below(8) {
                0 => f64::NAN,
                1 => f64::INFINITY,
                2 => -0.0,
                3 => 0.0,
                4 => f64::from_bits(self.next()),
                _ => (self.below(41) as f64 - 20.0) / 4.0,
            }
        }
        fn kind(&mut self) -> ArithKind {
            [ArithKind::Sub, ArithKind::Mul, ArithKind::Div][self.below(3) as usize]
        }
        fn cmp(&mut self) -> CmpOp {
            [
                CmpOp::Eq,
                CmpOp::Ne,
                CmpOp::StrictEq,
                CmpOp::StrictNe,
                CmpOp::Lt,
                CmpOp::Gt,
                CmpOp::Le,
                CmpOp::Ge,
            ][self.below(8) as usize]
        }
    }

    /// A random op the native tier implements, at `pc` of `n`, branching
    /// forward only (so every program ends).
    fn random_op(rng: &mut Rng, pc: usize, n: usize) -> KOp {
        let t = (pc + 1 + rng.below((n - pc - 1) as u64) as usize) as u16;
        let fused_ok = pc + 2 < n;
        let (dst, a, b, k) = (rng.reg(), rng.reg(), rng.reg(), rng.f64());
        let (d2, a2, b2) = (rng.reg(), rng.reg(), rng.reg());
        match rng.below(if fused_ok { 18 } else { 14 }) {
            0 => KOp::Mov { dst, src: a },
            1 => KOp::Const { dst, k },
            2 => KOp::Add { dst, a, b },
            3 => KOp::AddK { dst, a, k },
            4 => KOp::Arith {
                kind: rng.kind(),
                dst,
                a,
                b,
            },
            5 => KOp::ArithK {
                kind: rng.kind(),
                dst,
                a,
                k,
            },
            6 => KOp::Neg { dst, src: a },
            7 => KOp::BrFalsy { src: a, target: t },
            8 => KOp::BrTruthy { src: a, target: t },
            9 => KOp::CmpSet {
                cmp: rng.cmp(),
                dst,
                a,
                b,
            },
            10 => KOp::Br { target: t },
            11 => KOp::BrCmp {
                cmp: rng.cmp(),
                a,
                b,
                if_true: rng.below(2) == 0,
                target: t,
            },
            12 => KOp::BrCmpK {
                cmp: rng.cmp(),
                a,
                k,
                if_true: rng.below(2) == 0,
                target: t,
            },
            13 => KOp::AddKBr {
                dst,
                a,
                k,
                target: t,
            },
            14 => KOp::Mov2 {
                d1: dst,
                s1: a,
                d2,
                s2: b2,
            },
            15 => KOp::ArithAdd {
                kind: rng.kind(),
                dst,
                a,
                b,
                d2,
                a2,
                b2,
            },
            16 => KOp::ArithKAdd {
                kind: rng.kind(),
                dst,
                a,
                k,
                d2,
                a2,
                b2,
            },
            _ => KOp::Neg { dst: d2, src: b2 },
        }
    }

    /// The reference ops are a twin of the interpreter's register routing
    /// (the arithmetic and comparisons themselves are shared). Pin the
    /// twin: on random programs of every op the tier implements, the
    /// kernel interpreter and [`chidori_kspec::run`] over [`lower`]ed ops
    /// leave the same window. Together with the proofs in
    /// `chidori-native`, the native tier's result is the interpreter's.
    #[test]
    fn lowered_ops_run_as_the_interpreter_runs_them() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        for _ in 0..20_000 {
            let n = 2 + rng.below(12) as usize;
            let mut code: Vec<KOp> = (0..n - 1).map(|pc| random_op(&mut rng, pc, n)).collect();
            code.push(KOp::Ret {
                src: rng.reg(),
                boolean: false,
            });
            let mut w0 = [0.0; KWIN];
            for x in w0.iter_mut().take(6) {
                *x = rng.f64();
            }
            let mut wi = w0;
            let mut poll = 0;
            let ret = exec_fn_kernel_code(&code, &mut wi, &None, &mut poll);
            assert!(matches!(ret, FnKernelOut::Ret(_)), "{code:?}");
            let lowered: Vec<NOp> = code.iter().map(lower).collect();
            let mut ws = w0;
            let mut budget = u64::MAX;
            let exit = chidori_kspec::run(&lowered, &mut ws, 0, &mut budget, 1000);
            assert_eq!(exit, chidori_kspec::Exit::Done(n - 1), "{code:?}");
            for (x, y) in wi.iter().zip(&ws) {
                assert!(
                    chidori_kspec::same(*x, *y),
                    "{code:?}\n start {w0:?}\n interpreter {wi:?}\n reference {ws:?}"
                );
            }
        }
    }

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
