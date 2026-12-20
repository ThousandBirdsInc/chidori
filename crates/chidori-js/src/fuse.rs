//! Peephole **superinstruction / op-fusion** pass (Phase 2 of
//! `docs/interpreter-optimization.md`).
//!
//! Runs once per compiled [`FuncProto`](crate::bytecode::FuncProto) in
//! `Compiler::finish`, rewriting high-frequency adjacent opcode sequences into
//! single fused ops. Fusion reduces both the number of dispatches through the
//! interpreter's central `match` (fewer branch mispredictions) and the operand-
//! stack traffic of the intermediate values the sequence would push and pop.
//!
//! ## Correctness invariants
//!
//! 1. **Observably identical.** Each fused op must produce exactly the result,
//!    side effects, thrown errors, and ordering of the sequence it replaces. The
//!    fused-op handlers in `exec.rs` reuse the *same* helpers as the standalone
//!    ops, so the only difference is the elided intermediate stack value — which
//!    is never visible to JS.
//! 2. **Control flow preserved.** Fusion shortens `code`, which shifts the
//!    absolute jump targets that index into it. Every code-offset operand is
//!    remapped through [`for_each_ip`] — the single source of truth for "which
//!    operands are instruction pointers" (it deliberately skips handler-stack
//!    *depths* and the `u32::MAX` "none" sentinels). A window is fused only when
//!    nothing jumps *into the middle* of it (`is_target[mid] == false`); jumps to
//!    the *first* op of a window stay valid because entering the fused op is
//!    equivalent to entering the original sequence at its head.
//! 3. **Fallback always exists.** Fusion is a pure optimization; compiling with
//!    it disabled (`compile_script_opts(src, fuse = false)`) yields bytecode that
//!    must execute identically. The differential test in `tests/fusion.rs`
//!    enforces this over a corpus, and `for_each_ip` keeps record→replay
//!    deterministic because it perturbs neither values nor host-call ordering.

use crate::bytecode::{CmpOp, Op};

/// Apply `f` to every operand of `op` that is a **code offset** (an absolute ip
/// into the function's `code`). This is the *only* place that enumerates which
/// operands are instruction pointers; both target discovery and retargeting go
/// through it, so they can never disagree.
///
/// Deliberately excluded:
/// - `CompletionJump.boundary` — a handler-stack *depth*, not an ip.
/// - the `u32::MAX` "none" sentinels of `PushTryHandler.finally` and
///   `MarkDelegationHandler` — remapping them would corrupt the sentinel.
///
/// Every other `u32`/index operand in the instruction set is a const index,
/// local/cell index, argument count, or similar — never an ip.
///
/// NOTE: if a future opcode gains a code-offset operand, it MUST be added here,
/// or the fusion pass will silently miscompile control flow. The differential
/// test (`tests/fusion.rs`) is the backstop that would catch such an omission.
fn for_each_ip(op: &mut Op, mut f: impl FnMut(&mut u32)) {
    match op {
        Op::Jump(t)
        | Op::JumpIfTrue(t)
        | Op::JumpIfFalse(t)
        | Op::JumpIfFalsyPeek(t)
        | Op::JumpIfTruthyPeek(t)
        | Op::JumpIfNullishPeek(t)
        | Op::JumpIfNullishDropUnder(t)
        | Op::JumpIfNullish(t) => f(t),
        Op::CmpBranchFalse { target, .. }
        | Op::CmpBranchTrue { target, .. }
        | Op::CmpCellConstBranchFalse { target, .. }
        | Op::CmpCellConstBranchTrue { target, .. }
        | Op::CmpLocalConstBranchFalse { target, .. }
        | Op::CmpLocalConstBranchTrue { target, .. } => f(target),
        Op::PushTryHandler { catch, finally } => {
            f(catch);
            if *finally != u32::MAX {
                f(finally);
            }
        }
        // `target` is an ip; `boundary` is a handler-stack depth — do NOT remap.
        Op::CompletionJump { target, .. } => f(target),
        Op::MarkDelegationHandler(t) if *t != u32::MAX => {
            f(t);
        }
        _ => {}
    }
}

/// The comparison kind a `cmp ; Jump…` pair fuses to, if `op` is one of the
/// fuseable comparison opcodes.
fn cmp_of(op: &Op) -> Option<CmpOp> {
    Some(match op {
        Op::Eq => CmpOp::Eq,
        Op::Ne => CmpOp::Ne,
        Op::StrictEq => CmpOp::StrictEq,
        Op::StrictNe => CmpOp::StrictNe,
        Op::Lt => CmpOp::Lt,
        Op::Gt => CmpOp::Gt,
        Op::Le => CmpOp::Le,
        Op::Ge => CmpOp::Ge,
        _ => return None,
    })
}

/// If the adjacent pair `(a, b)` is a recognized fusion, return the single op it
/// fuses to. Each fused op must be observably equivalent to running `a` then `b`
/// (the `exec.rs` handlers reuse the standalone ops' helpers). The jump targets
/// carried here are still OLD indices; the caller remaps them afterwards.
fn try_fuse(a: &Op, b: &Op) -> Option<Op> {
    use crate::exec::ArithKind;
    match (a, b) {
        // Highest-frequency pair in the Phase-0 survey (~8.9%).
        (Op::LoadCell(cell), Op::LoadConst(konst)) => Some(Op::LoadCellConst {
            cell: *cell,
            konst: *konst,
        }),
        // Per-iteration `let` copy at loop-body entry (~5.0% of executed pairs).
        (Op::LoadCell(src), Op::InitCell(dest)) => Some(Op::LoadCellInit {
            src: *src,
            dest: *dest,
        }),
        // Local mirrors (produced by the localization pass; see localize.rs).
        (Op::LoadLocal(local), Op::LoadConst(konst)) => Some(Op::LoadLocalConst {
            local: *local,
            konst: *konst,
        }),
        (Op::LoadLocal(src), Op::StoreLocal(dest)) => Some(Op::CopyLocal {
            src: *src,
            dest: *dest,
        }),
        (Op::LoadLocalConst { local, konst }, Op::CmpBranchFalse { cmp, target }) => {
            Some(Op::CmpLocalConstBranchFalse {
                local: *local,
                konst: *konst,
                cmp: *cmp,
                target: *target,
            })
        }
        (Op::LoadLocalConst { local, konst }, Op::CmpBranchTrue { cmp, target }) => {
            Some(Op::CmpLocalConstBranchTrue {
                local: *local,
                konst: *konst,
                cmp: *cmp,
                target: *target,
            })
        }
        (Op::LoadLocalConst { local, konst }, Op::Add) => Some(Op::AddLocalConst {
            local: *local,
            konst: *konst,
        }),
        (Op::LoadLocalConst { local, konst }, op) => {
            let kind = match op {
                Op::Sub => ArithKind::Sub,
                Op::Mul => ArithKind::Mul,
                Op::Div => ArithKind::Div,
                Op::Mod => ArithKind::Mod,
                Op::Pow => ArithKind::Pow,
                Op::BitAnd => ArithKind::BitAnd,
                Op::BitOr => ArithKind::BitOr,
                Op::BitXor => ArithKind::BitXor,
                Op::Shl => ArithKind::Shl,
                Op::Shr => ArithKind::Shr,
                Op::UShr => ArithKind::UShr,
                _ => return None,
            };
            Some(Op::ArithLocalConst {
                local: *local,
                konst: *konst,
                kind,
            })
        }
        // Second-round fusions over already-fused ops (the pass runs to a fixed
        // point): a whole `i < N` loop test, or a `cell <op> const` operand
        // computation, in one dispatch.
        (Op::LoadCellConst { cell, konst }, Op::CmpBranchFalse { cmp, target }) => {
            Some(Op::CmpCellConstBranchFalse {
                cell: *cell,
                konst: *konst,
                cmp: *cmp,
                target: *target,
            })
        }
        (Op::LoadCellConst { cell, konst }, Op::CmpBranchTrue { cmp, target }) => {
            Some(Op::CmpCellConstBranchTrue {
                cell: *cell,
                konst: *konst,
                cmp: *cmp,
                target: *target,
            })
        }
        (Op::LoadCellConst { cell, konst }, Op::Add) => Some(Op::AddCellConst {
            cell: *cell,
            konst: *konst,
        }),
        (Op::LoadCellConst { cell, konst }, op) => {
            let kind = match op {
                Op::Sub => ArithKind::Sub,
                Op::Mul => ArithKind::Mul,
                Op::Div => ArithKind::Div,
                Op::Mod => ArithKind::Mod,
                Op::Pow => ArithKind::Pow,
                Op::BitAnd => ArithKind::BitAnd,
                Op::BitOr => ArithKind::BitOr,
                Op::BitXor => ArithKind::BitXor,
                Op::Shl => ArithKind::Shl,
                Op::Shr => ArithKind::Shr,
                Op::UShr => ArithKind::UShr,
                _ => return None,
            };
            Some(Op::ArithCellConst {
                cell: *cell,
                konst: *konst,
                kind,
            })
        }
        // `if (!x)`: the negation only flips which way the branch goes
        // (`Not` is ToBoolean and a flip: nothing runs, nothing throws).
        (Op::Not, Op::JumpIfFalse(t)) => Some(Op::JumpIfTrue(*t)),
        (Op::Not, Op::JumpIfTrue(t)) => Some(Op::JumpIfFalse(*t)),
        // Compare-and-branch: the loop-test idiom and its bottom-tested mirror.
        (_, Op::JumpIfFalse(t)) => cmp_of(a).map(|cmp| Op::CmpBranchFalse { cmp, target: *t }),
        (_, Op::JumpIfTrue(t)) => cmp_of(a).map(|cmp| Op::CmpBranchTrue { cmp, target: *t }),
        _ => None,
    }
}

/// Match a fusable window starting at `code[i]`, longest patterns first.
/// Returns the fused op and the window length. A window is only offered when
/// none of its INTERIOR instructions is a jump target (`is_target`); the head
/// may be one (entering the fused op == entering the sequence at its head).
fn try_fuse_window(code: &[Op], i: usize, is_target: &[bool]) -> Option<(Op, usize)> {
    let interior_free = |len: usize| (i + 1..i + len).all(|j| !is_target[j]);
    // The 6-op statement-position increment idiom, postfix and prefix:
    //   LoadCell(c); ToNumeric; Dup; Inc; StoreCell(c); Pop     (i++;)
    //   LoadCell(c); ToNumeric; Inc; Dup; StoreCell(c); Pop     (++i;)
    // (and the Dec mirrors). The window must read and write the SAME cell.
    if i + 6 <= code.len() && interior_free(6) {
        if let (Op::LoadCell(c), Op::ToNumeric) = (&code[i], &code[i + 1]) {
            let dec = match (&code[i + 2], &code[i + 3]) {
                (Op::Dup, Op::Inc) | (Op::Inc, Op::Dup) => Some(false),
                (Op::Dup, Op::Dec) | (Op::Dec, Op::Dup) => Some(true),
                _ => None,
            };
            if let Some(dec) = dec {
                if matches!((&code[i + 4], &code[i + 5]), (Op::StoreCell(c2), Op::Pop) if c2 == c) {
                    return Some((Op::IncCellStmt { cell: *c, dec }, 6));
                }
            }
        }
    }
    // The same 6-op increment idiom on a LOCALIZED binding.
    if i + 6 <= code.len() && interior_free(6) {
        if let (Op::LoadLocal(c), Op::ToNumeric) = (&code[i], &code[i + 1]) {
            let dec = match (&code[i + 2], &code[i + 3]) {
                (Op::Dup, Op::Inc) | (Op::Inc, Op::Dup) => Some(false),
                (Op::Dup, Op::Dec) | (Op::Dec, Op::Dup) => Some(true),
                _ => None,
            };
            if let Some(dec) = dec {
                if matches!((&code[i + 4], &code[i + 5]), (Op::StoreLocal(c2), Op::Pop) if c2 == c)
                {
                    return Some((Op::IncLocalStmt { local: *c, dec }, 6));
                }
            }
        }
    }
    if i + 2 <= code.len() && interior_free(2) {
        if let Some(op) = try_fuse(&code[i], &code[i + 1]) {
            return Some((op, 2));
        }
    }
    None
}

/// Fuse to a fixed point: some superinstructions are built from ops that are
/// themselves fusion products (`LoadCellConst ; CmpBranchFalse` →
/// `CmpCellConstBranchFalse`), so the single pass repeats until no window
/// shrinks the code. Every fusion strictly shortens `code`, so this
/// terminates in at most a few rounds. `pos` is the per-op source position
/// table ([`crate::bytecode::FuncProto::pos`]), remapped alongside the ops so
/// it stays index-parallel.
pub fn fuse_code_fixpoint(mut code: Vec<Op>, mut pos: Vec<u32>) -> (Vec<Op>, Vec<u32>) {
    // Threading first: a short-circuit jump that becomes a plain conditional
    // jump stops targeting the branch it used to land on, which frees that
    // branch (and its own) to fuse with the compare before it. One more
    // round after fusion catches what fusion exposed (a `Not ; JumpIfFalse`
    // landing site that became a single branch). Two rounds, not a
    // fixpoint: threading rewrites in place and so does not bound itself
    // the way a shrinking pass does.
    for _ in 0..2 {
        thread_jumps(&mut code);
        loop {
            let before = code.len();
            (code, pos) = fuse_code(code, pos);
            if code.len() == before {
                break;
            }
        }
    }
    (code, pos)
}

/// Jump threading: a jump whose destination is itself a jump whose outcome is
/// already known goes straight to where that one would send it. Ops are
/// rewritten in place, so no index moves.
///
/// * `Jump` to a `Jump` takes the second one's target; `Jump` to a `Return`
///   or `ReturnUndefined` becomes that return (the operand stack and the
///   handler stack are the same at both ends of a jump).
/// * A conditional jump to a `Jump` takes its target.
/// * `a && b` in a test: `JumpIfFalsyPeek(L)` arrives at `L` with a falsy
///   value still on the stack. If `L` is another `JumpIfFalsyPeek`, that one
///   is taken too. If `L` is `JumpIfFalse(T)`, it pops the value and goes to
///   `T`, which is exactly `JumpIfFalse(T)` in the first place (both pop on
///   the fall-through path). If `L` is `JumpIfTrue` or `JumpIfTruthyPeek`,
///   it pops the value and falls through, which is `JumpIfFalse(L + 1)`;
///   so does a `Pop` (`a && b();` as a statement, whose value nobody reads).
///   `a || b` is the mirror image.
///
/// Truthiness is read from a value on the operand stack and has no effect,
/// so testing it once instead of twice cannot be observed. The ops skipped
/// are skipped on both tiers, which are built from this one stream.
pub fn thread_jumps(code: &mut [Op]) {
    for i in 0..code.len() {
        // Bounded: a cycle of jumps (`for (;;);`) must not spin here.
        for _ in 0..8 {
            let at = |t: u32| code.get(t as usize);
            let through = |t: u32| match at(t) {
                Some(Op::Jump(u)) if *u != t => Some(*u),
                _ => None,
            };
            let new = match &code[i] {
                Op::Jump(t) => match at(*t) {
                    Some(Op::Return) => Some(Op::Return),
                    Some(Op::ReturnUndefined) => Some(Op::ReturnUndefined),
                    _ => through(*t).map(Op::Jump),
                },
                Op::JumpIfFalse(t) => through(*t).map(Op::JumpIfFalse),
                Op::JumpIfTrue(t) => through(*t).map(Op::JumpIfTrue),
                Op::JumpIfFalsyPeek(t) => match at(*t) {
                    Some(Op::JumpIfFalsyPeek(u)) if *u != *t => Some(Op::JumpIfFalsyPeek(*u)),
                    Some(Op::JumpIfFalse(u)) => Some(Op::JumpIfFalse(*u)),
                    Some(Op::JumpIfTrue(_) | Op::JumpIfTruthyPeek(_) | Op::Pop) => {
                        Some(Op::JumpIfFalse(*t + 1))
                    }
                    _ => through(*t).map(Op::JumpIfFalsyPeek),
                },
                Op::JumpIfTruthyPeek(t) => match at(*t) {
                    Some(Op::JumpIfTruthyPeek(u)) if *u != *t => Some(Op::JumpIfTruthyPeek(*u)),
                    Some(Op::JumpIfTrue(u)) => Some(Op::JumpIfTrue(*u)),
                    Some(Op::JumpIfFalse(_) | Op::JumpIfFalsyPeek(_) | Op::Pop) => {
                        Some(Op::JumpIfTrue(*t + 1))
                    }
                    _ => through(*t).map(Op::JumpIfTruthyPeek),
                },
                _ => None,
            };
            match new {
                Some(op) => code[i] = op,
                None => break,
            }
        }
    }
}

/// Rewrite `code` in place, fusing recognized adjacent sequences. Safe to call
/// on already-final bytecode (all jump targets absolute). Idempotent in effect:
/// re-running over fused code is a no-op for the patterns it recognizes.
/// A fused op keeps the source position of its window's head (`pos` stays
/// index-parallel to the returned code).
pub fn fuse_code(mut code: Vec<Op>, pos: Vec<u32>) -> (Vec<Op>, Vec<u32>) {
    debug_assert_eq!(pos.len(), code.len());
    let n = code.len();
    if n < 2 {
        return (code, pos);
    }

    // 1. Mark every instruction that is the target of some jump/handler. A window
    //    may not be fused if anything jumps into its interior.
    let mut is_target = vec![false; n];
    // `for_each_ip` hands out `&mut`; this visit only reads.
    for op in &mut code {
        for_each_ip(op, |t| {
            let i = *t as usize;
            if i < n {
                is_target[i] = true;
            }
        });
    }

    // 2. Single forward pass: emit fused or copied ops, recording where each old
    //    index lands in the new code (`old_to_new`). The map has `n + 1` entries:
    //    a forward jump may legitimately target `code.len()` (one past the end —
    //    the compiler's `here()` at the tail, which exits the frame), and that
    //    sentinel must remap to the NEW length, not be left dangling.
    let mut out: Vec<Op> = Vec::with_capacity(n);
    let mut out_pos: Vec<u32> = Vec::with_capacity(n);
    let mut old_to_new = vec![0u32; n + 1];
    let mut i = 0usize;
    while i < n {
        // A window may fuse only when nothing jumps into its interior: jumps to
        // its head stay valid (entering the fused op == entering the sequence
        // at its head), but a jump landing on any later op of the window needs
        // that op to remain independently addressable.
        if let Some((fused, len)) = try_fuse_window(&code, i, &is_target) {
            // The fused op replaces the whole window; the interior old indices
            // are never jump targets, so their mapping is unobservable.
            for slot in &mut old_to_new[i..i + len] {
                *slot = out.len() as u32;
            }
            out.push(fused);
            out_pos.push(pos[i]);
            i += len;
            continue;
        }
        old_to_new[i] = out.len() as u32;
        // Moved out: a window only ever reads ops at or after its head, and
        // this one is past.
        out.push(std::mem::replace(&mut code[i], Op::Nop));
        out_pos.push(pos[i]);
        i += 1;
    }
    // The one-past-the-end target maps to the new end-of-code.
    old_to_new[n] = out.len() as u32;

    // 3. Remap every code-offset operand through the recorded mapping.
    for op in &mut out {
        for_each_ip(op, |t| {
            let old = *t as usize;
            if old <= n {
                *t = old_to_new[old];
            }
        });
    }

    (out, out_pos)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `cmp ; JumpIfFalse` fuses, the code shortens by one, and every jump
    /// target past the fusion point is remapped to its new index.
    #[test]
    fn fuses_and_remaps_targets() {
        // 0:LoadConst 1:LoadConst 2:Lt 3:JumpIfFalse(6) 4:Nop 5:Jump(0) 6:Return
        let code = vec![
            Op::LoadConst(0),
            Op::LoadConst(1),
            Op::Lt,
            Op::JumpIfFalse(6),
            Op::Nop,
            Op::Jump(0),
            Op::Return,
        ];
        // Positions 10..=16 tag each op so the remap is observable.
        let pos: Vec<u32> = (10..10 + code.len() as u32).collect();
        let (out, out_pos) = fuse_code(code, pos);
        // One slot shorter: the pair became a single op.
        assert_eq!(out.len(), 6);
        // The fused op keeps its window head's position; later ops shift left
        // with their own positions intact.
        assert_eq!(out_pos, vec![10, 11, 12, 14, 15, 16]);
        assert!(
            matches!(
                out[2],
                Op::CmpBranchFalse {
                    cmp: CmpOp::Lt,
                    target: 5
                }
            ),
            "Lt;JumpIfFalse(6) should fuse and remap 6 -> 5 (Return shifted left): {:?}",
            out[2]
        );
        // The back-edge target 0 is unaffected; Return moved from 6 to 5.
        assert!(matches!(out[4], Op::Jump(0)));
        assert!(matches!(out[5], Op::Return));
    }

    /// A jump landing ON the `JumpIfFalse` (the interior of a candidate window)
    /// blocks fusion: that instruction must remain independently addressable.
    #[test]
    fn does_not_fuse_into_a_jump_target() {
        // 0:Lt 1:JumpIfFalse(3) 2:Jump(1) 3:Return — index 1 is a jump target.
        let code = vec![Op::Lt, Op::JumpIfFalse(3), Op::Jump(1), Op::Return];
        let pos = vec![0; code.len()];
        let (out, _) = fuse_code(code, pos);
        assert_eq!(out.len(), 4, "nothing should fuse");
        assert!(!out.iter().any(|op| matches!(op, Op::CmpBranchFalse { .. })));
        assert!(matches!(out[1], Op::JumpIfFalse(3)));
        assert!(matches!(out[2], Op::Jump(1)));
    }

    /// `a && b` as a test: the short-circuit jump goes where the test's own
    /// branch would send it, and both compares then fuse with their branch.
    #[test]
    fn threads_short_circuit_into_the_test_branch() {
        // if (a < b && c < d) X;
        // 0:Lt 1:FalsyPeek(3) 2:Lt 3:JumpIfFalse(5) 4:Nop 5:Return
        let code = vec![
            Op::Lt,
            Op::JumpIfFalsyPeek(3),
            Op::Lt,
            Op::JumpIfFalse(5),
            Op::Nop,
            Op::Return,
        ];
        let pos = vec![0; code.len()];
        let (out, _) = fuse_code_fixpoint(code, pos);
        assert_eq!(out.len(), 4, "{out:?}");
        assert!(matches!(
            out[0],
            Op::CmpBranchFalse {
                cmp: CmpOp::Lt,
                target: 3
            }
        ));
        assert!(matches!(
            out[1],
            Op::CmpBranchFalse {
                cmp: CmpOp::Lt,
                target: 3
            }
        ));
    }

    /// Each threading rule, on its own. Ops are rewritten in place.
    #[test]
    fn threading_rules() {
        let thread = |mut code: Vec<Op>| {
            thread_jumps(&mut code);
            code
        };
        // A chain of `&&` lands on the last link's branch.
        let out = thread(vec![
            Op::JumpIfFalsyPeek(2),
            Op::Nop,
            Op::JumpIfFalsyPeek(4),
            Op::Nop,
            Op::JumpIfFalse(6),
            Op::Nop,
            Op::Return,
        ]);
        assert!(matches!(out[0], Op::JumpIfFalse(6)), "{out:?}");
        assert!(matches!(out[2], Op::JumpIfFalse(6)), "{out:?}");
        // `(a && b) || c` and `do {} while (a && b)`: the falsy value is
        // dropped by the op it lands on, which then falls through.
        let out = thread(vec![
            Op::JumpIfFalsyPeek(2),
            Op::Nop,
            Op::JumpIfTruthyPeek(4),
            Op::Nop,
            Op::JumpIfTrue(0),
            Op::Return,
        ]);
        assert!(matches!(out[0], Op::JumpIfFalse(3)), "{out:?}");
        assert!(matches!(out[2], Op::JumpIfTrue(0)), "{out:?}");
        // `a || b();` as a statement: the value is popped either way.
        let out = thread(vec![Op::JumpIfTruthyPeek(2), Op::Nop, Op::Pop, Op::Return]);
        assert!(matches!(out[0], Op::JumpIfTrue(3)), "{out:?}");
        // The value is still wanted at the landing site: nothing changes.
        let out = thread(vec![
            Op::JumpIfFalsyPeek(2),
            Op::Nop,
            Op::Return,
            Op::JumpIfTruthyPeek(5),
            Op::Nop,
            Op::JumpIfNullishPeek(0),
        ]);
        assert!(matches!(out[0], Op::JumpIfFalsyPeek(2)), "{out:?}");
        assert!(matches!(out[3], Op::JumpIfTruthyPeek(5)), "{out:?}");
        // Jumps to jumps, and a jump to a return.
        let out = thread(vec![
            Op::Jump(2),
            Op::JumpIfTrue(2),
            Op::Jump(4),
            Op::Jump(5),
            Op::Jump(6),
            Op::ReturnUndefined,
            Op::Return,
        ]);
        assert!(matches!(out[0], Op::Return), "{out:?}");
        assert!(matches!(out[1], Op::JumpIfTrue(6)), "{out:?}");
        assert!(matches!(out[3], Op::ReturnUndefined), "{out:?}");
        // Cycles of jumps terminate and stay cycles.
        let out = thread(vec![
            Op::Jump(0),
            Op::Jump(2),
            Op::Jump(1),
            Op::JumpIfFalse(1),
        ]);
        assert!(matches!(out[0], Op::Jump(0)), "{out:?}");
        assert!(matches!(out[1], Op::Jump(1 | 2)), "{out:?}");
        assert!(matches!(out[3], Op::JumpIfFalse(1 | 2)), "{out:?}");
        // Handler and completion targets are left alone.
        let out = thread(vec![
            Op::PushTryHandler {
                catch: 2,
                finally: u32::MAX,
            },
            Op::CompletionJump {
                target: 2,
                boundary: 0,
            },
            Op::Jump(3),
            Op::Return,
        ]);
        assert!(
            matches!(out[0], Op::PushTryHandler { catch: 2, .. }),
            "{out:?}"
        );
        assert!(
            matches!(out[1], Op::CompletionJump { target: 2, .. }),
            "{out:?}"
        );
    }

    /// `if (!x)` branches the other way instead of negating first, unless
    /// something jumps to the branch itself.
    #[test]
    fn not_folds_into_the_branch() {
        let code = vec![Op::Not, Op::JumpIfFalse(3), Op::Nop, Op::Return];
        let (out, _) = fuse_code(code, vec![0; 4]);
        assert_eq!(out.len(), 3);
        assert!(matches!(out[0], Op::JumpIfTrue(2)), "{out:?}");
        let code = vec![Op::Not, Op::Not, Op::JumpIfTrue(4), Op::Nop, Op::Return];
        let (out, _) = fuse_code_fixpoint(code, vec![0; 5]);
        assert_eq!(out.len(), 3);
        assert!(matches!(out[0], Op::JumpIfTrue(2)), "{out:?}");
        // 1 is a jump target: the pair stays.
        let code = vec![Op::Not, Op::JumpIfFalse(3), Op::JumpIfTrue(1), Op::Return];
        let (out, _) = fuse_code(code, vec![0; 4]);
        assert_eq!(out.len(), 4);
        assert!(matches!(out[0], Op::Not), "{out:?}");
    }

    /// `boundary` of `CompletionJump` is a handler DEPTH, not an ip, and must
    /// survive the remap unchanged even as `target` is remapped.
    #[test]
    fn completion_jump_boundary_is_not_remapped() {
        // Fuse the leading pair so indices shift, then check a CompletionJump.
        let code = vec![
            Op::Lt,
            Op::JumpIfFalse(4),
            Op::Nop,
            Op::Nop,
            Op::CompletionJump {
                target: 0,
                boundary: 2,
            },
        ];
        let pos = vec![0; code.len()];
        let (out, _) = fuse_code(code, pos);
        // Pair fused: len 4; CompletionJump now at index 3.
        match out[3] {
            Op::CompletionJump { target, boundary } => {
                assert_eq!(target, 0, "target remaps to the (unchanged) head index");
                assert_eq!(boundary, 2, "boundary is a depth and must be untouched");
            }
            ref other => panic!("expected CompletionJump, got {other:?}"),
        }
    }
}
