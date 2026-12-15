//! The checker: the trusted, safe gate in front of the loader.
//!
//! It knows nothing about kernels or JavaScript. It accepts a byte buffer
//! only if, decoded linearly from offset 0, it is a sequence of the
//! templates below and the control-flow rules hold. Anything else —
//! including a correct program written with different encodings — is
//! rejected.

//!
//! # Why accepted code is safe
//!
//! This is a written argument, not a machine-checked proof. It is short
//! because the template set is closed: the claims below can each be
//! checked against the dozen arms of `decode`. The arm64 checker in
//! [`crate::a64`] follows the same argument with units in place of
//! instructions.
//!
//! Setting: the loader calls offset 0 with `rdi` = a pointer to at least
//! `slots` writable `f64`s, `rsi` >= 1, and a return address on the stack.
//!
//! **Invariant.** At every step of execution: (I1) the program counter is
//! the start offset of an instruction that `decode` accepted; (I2) `rdi`
//! and `rsp` hold their entry values.
//!
//! *Initially.* Offset 0 is a decoded start, since `check` decodes from 0
//! and rejects an empty buffer.
//!
//! *Step.* Take the accepted instruction at the program counter.
//!
//! - No template writes `rdi` or `rsp`: the destinations are `xmm0`,
//!   `xmm1`, `rax`/`eax`, `rsi`, flags, and a window slot. So (I2) holds
//!   after every instruction except `ret`, which ends execution.
//! - A load or store addresses `[rdi + d]` with `d` a multiple of 8 and
//!   `d / 8 < slots`. With (I2) this is one whole element of the window.
//!   No other template touches memory. Hence every access is in bounds.
//! - A template that does not jump continues at the next offset. That
//!   offset is a decoded start: decoding is linear and covers the buffer
//!   exactly, and it is inside the buffer because the last instruction is
//!   `ret` or `jmp`, neither of which continues to the next offset.
//! - A jump continues at its target or (if conditional) the next offset.
//!   `check` requires the target to be a decoded start. So (I1) holds.
//! - `ret` pops the return address. With (I2) `rsp` is the entry value, so
//!   it returns to the loader. No template pushes or pops otherwise.
//!
//! **Termination.** `rsi` is written only by `sub rsi,1`, which is
//! accepted only when directly followed by `jz F` with `F` a return
//! (`ret`, or `mov eax` then `ret`). So, by induction, `rsi` >= 1 before
//! every decrement: it starts at `budget` >= 1, and a decrement that
//! reaches zero is followed by the `jz`, which is then taken and ends
//! execution at `F`. The count therefore never wraps past zero.
//!
//! Call an execution of a backward jump a *back step*. Offsets strictly
//! increase between back steps, so at most one pass over the buffer
//! happens between two of them. A backward jump is accepted only as the
//! last of `sub rsi,1; jz F; jmp back`, with no jump into the `jz` or the
//! `jmp`. So every back step is preceded, with nothing in between, by a
//! decrement of `rsi` that did not reach zero. Total: fewer than `budget`
//! back steps, and at most `budget` passes over the buffer.
//!
//! **Registers.** The templates write only `rax`, `rsi`, `xmm0`, `xmm1`
//! and flags, all of which the calling convention lets a callee destroy.
//!
//! What the argument does not cover: that the bytes mean what the comments
//! in `decode` say (checked against the processor by `tests/fuzz.rs`, and
//! for arm64 against LLVM's assembler in `tests/a64.rs`), and the loader's
//! own `unsafe` blocks.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckError {
    Empty,
    /// No template matches at this offset.
    UnknownInstruction(usize),
    /// Memory operand is not an aligned slot inside the window.
    WindowAccess(usize),
    /// Jump target is not the start of an instruction in the buffer.
    JumpTarget(usize),
    /// Backward jump that does not spend poll budget first, or a jump
    /// that lands between a spend and its backward jump.
    UnpolledBackEdge(usize),
    /// A budget decrement that is not directly followed by a jump-if-zero
    /// to a return.
    UnguardedSpend(usize),
    /// The last instruction can fall off the end of the buffer.
    FallsOffEnd,
}

/// What a decoded template does to control flow. Shared with the arm64
/// checker, where a jump target is a word index and `jz` is `b.eq`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Plain,
    Spend,
    /// conditional jump (target offset, is `jz`)
    Jcc(usize, bool),
    Jmp(usize),
    Ret,
}

/// What the checker has decided about one offset of the buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mark {
    /// Not the start of a template: no jump may land here.
    Inside,
    /// Start of a template.
    Start,
    /// Start of a return (`ret`, or `mov eax, imm32` directly followed by
    /// `ret`; on arm64 the three-word return unit).
    Return,
    /// The `jz` or the `jmp` of a polled back-edge: no jump may land here.
    Guarded,
}

/// The longest template, `mov rax, imm64`.
const MAX_LEN: usize = 10;

/// Decode one template at `at`: its length and kind.
fn decode(code: &[u8], at: usize, slots: usize) -> Result<(usize, Kind), CheckError> {
    let unknown = CheckError::UnknownInstruction(at);
    // The bytes at `at`, zero-filled past the end of the buffer. A match
    // below counts only if all `len` bytes of the template are real.
    let avail = code.len() - at;
    let b = |k: usize| if k < avail { code[at + k] } else { 0 };
    let w: [u8; MAX_LEN] = [b(0), b(1), b(2), b(3), b(4), b(5), b(6), b(7), b(8), b(9)];
    // What the template is, before its operands are looked at.
    enum Shape {
        Window,
        Plain,
        Spend,
        Jcc(bool),
        Jmp,
        Ret,
    }
    let (len, shape) = match w {
        // movsd xmm0|xmm1, [rdi+disp32]  /  movsd [rdi+disp32], xmm0
        [0xF2, 0x0F, 0x10, 0x87 | 0x8F, ..] | [0xF2, 0x0F, 0x11, 0x87, ..] => (8, Shape::Window),
        // addsd / mulsd / subsd / divsd xmm0, xmm1
        [0xF2, 0x0F, 0x58 | 0x59 | 0x5C | 0x5E, 0xC1, ..] => (4, Shape::Plain),
        // mov rax, imm64
        [0x48, 0xB8, ..] => (10, Shape::Plain),
        // movq xmm0|xmm1, rax
        [0x66, 0x48, 0x0F, 0x6E, 0xC0 | 0xC8, ..] => (5, Shape::Plain),
        // ucomisd xmm0, xmm1  /  ucomisd xmm1, xmm0
        [0x66, 0x0F, 0x2E, 0xC1 | 0xC8, ..] => (4, Shape::Plain),
        // sub rsi, 1
        [0x48, 0x83, 0xEE, 0x01, ..] => (4, Shape::Spend),
        // cmp edx, imm32
        [0x81, 0xFA, ..] => (6, Shape::Plain),
        // mov eax, imm32
        [0xB8, ..] => (5, Shape::Plain),
        // jcc rel32 (b, ae, e, ne, be, a, p, np)
        [0x0F, cc @ (0x82..=0x87 | 0x8A | 0x8B), ..] => (6, Shape::Jcc(cc == 0x84)),
        // jmp rel32
        [0xE9, ..] => (5, Shape::Jmp),
        // ret
        [0xC3, ..] => (1, Shape::Ret),
        _ => return Err(unknown),
    };
    if avail < len {
        return Err(unknown);
    }
    // The last four bytes of a longer template: its displacement.
    let last = if len >= 4 {
        i32::from_le_bytes([w[len - 4], w[len - 3], w[len - 2], w[len - 1]])
    } else {
        0
    };
    let jump = || {
        usize::try_from(at as i64 + len as i64 + last as i64)
            .map_err(|_| CheckError::JumpTarget(at))
    };
    let kind = match shape {
        Shape::Window => {
            // The processor sign-extends the displacement: a negative
            // one is below the window whatever `slots` is.
            let d = usize::try_from(last).map_err(|_| CheckError::WindowAccess(at))?;
            if !d.is_multiple_of(8) || d / 8 >= slots {
                return Err(CheckError::WindowAccess(at));
            }
            Kind::Plain
        }
        Shape::Plain => Kind::Plain,
        Shape::Spend => Kind::Spend,
        Shape::Jcc(jz) => Kind::Jcc(jump()?, jz),
        Shape::Jmp => Kind::Jmp(jump()?),
        Shape::Ret => Kind::Ret,
    };
    Ok((len, kind))
}

/// Accept `code` for a window of `slots` f64 registers, or say why not.
pub fn check(code: &[u8], slots: usize) -> Result<(), CheckError> {
    let mut marks = vec![Mark::Inside; code.len()];
    let mut insns = vec![(0, Kind::Plain); code.len()];
    check_bytes(code, slots, &mut marks, &mut insns)
}

/// The checker proper. `marks` (all [`Mark::Inside`] on entry) and `insns`
/// are scratch space as long as `code`; it allocates nothing, which is
/// what lets a model checker cover it exhaustively.
pub(crate) fn check_bytes(
    code: &[u8],
    slots: usize,
    marks: &mut [Mark],
    insns: &mut [(usize, Kind)],
) -> Result<(), CheckError> {
    if code.is_empty() {
        return Err(CheckError::Empty);
    }
    let mut count = 0;
    let mut at = 0;
    while at < code.len() {
        let (len, kind) = decode(code, at, slots)?;
        marks[at] = Mark::Start;
        if kind == Kind::Ret {
            marks[at] = Mark::Return;
            // `mov eax, imm32` directly before the `ret` returns too.
            if count > 0 && code[insns[count - 1].0] == 0xB8 {
                marks[insns[count - 1].0] = Mark::Return;
            }
        }
        insns[count] = (at, kind);
        count += 1;
        at += len;
    }
    control_flow(&insns[..count], marks, 1)
}

/// The control-flow rules, for both processors. `units` are the decoded
/// templates in order as (index into `marks`, kind); `marks` says where
/// templates and returns start. `scale` turns an index into the byte
/// offset reported in errors.
pub(crate) fn control_flow(
    units: &[(usize, Kind)],
    marks: &mut [Mark],
    scale: usize,
) -> Result<(), CheckError> {
    for n in 0..units.len() {
        let (at, kind) = units[n];
        if kind == Kind::Spend {
            // The budget may only be decremented as `spend; jz <return>`.
            // The count is at least 1 before every spend, so it never
            // wraps: when it reaches zero the `jz` is taken and execution
            // ends at the return.
            let exits = matches!(units.get(n + 1), Some(&(_, Kind::Jcc(t, true)))
                if t < marks.len() && marks[t] == Mark::Return);
            if !exits {
                return Err(CheckError::UnguardedSpend(at * scale));
            }
        }
        let target = match kind {
            Kind::Jcc(t, _) | Kind::Jmp(t) => t,
            _ => continue,
        };
        if target >= marks.len() || marks[target] == Mark::Inside {
            return Err(CheckError::JumpTarget(at * scale));
        }
        if target <= at {
            // A backward jump must be the last of `spend; jz <return>;
            // jmp <back>`, so each one spends budget first.
            if !(matches!(kind, Kind::Jmp(_)) && n >= 2 && units[n - 2].1 == Kind::Spend) {
                return Err(CheckError::UnpolledBackEdge(at * scale));
            }
            marks[units[n - 1].0] = Mark::Guarded;
            marks[at] = Mark::Guarded;
        }
    }
    // Nothing may jump between a spend and its backward jump.
    for &(at, kind) in units {
        if let Kind::Jcc(t, _) | Kind::Jmp(t) = kind {
            if marks[t] == Mark::Guarded {
                return Err(CheckError::UnpolledBackEdge(at * scale));
            }
        }
    }
    match units.last() {
        Some((_, Kind::Ret | Kind::Jmp(_))) => Ok(()),
        _ => Err(CheckError::FallsOffEnd),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asm::{Arith, Asm, Cc};

    fn counting_loop() -> Asm {
        // w[0] += w[1] until w[0] >= w[2]
        let mut a = Asm::new();
        let (top, out, poll) = (a.label(), a.label(), a.label());
        a.bind(top);
        a.load0(0);
        a.load1(2);
        a.cmp01();
        a.jcc(Cc::Ae, out);
        a.load1(1);
        a.arith(Arith::Add);
        a.store0(0);
        a.spend();
        a.jcc(Cc::E, poll);
        a.jmp(top);
        a.bind(out);
        a.ret_imm(7);
        a.bind(poll);
        a.ret_imm(0x8000_0000);
        a
    }

    #[test]
    fn accepts_emitter_output() {
        let code = counting_loop().finish().unwrap();
        assert_eq!(check(&code, 3), Ok(()));
    }

    #[test]
    fn rejects_out_of_window_and_unaligned() {
        let code = counting_loop().finish().unwrap();
        assert!(matches!(check(&code, 2), Err(CheckError::WindowAccess(_))));
        let mut bad = code.clone();
        bad[4] = 4; // disp 4: inside the window but not a slot
        assert!(matches!(check(&bad, 3), Err(CheckError::WindowAccess(0))));
    }

    #[test]
    fn rejects_unknown_bytes() {
        // push rbp ; ret
        assert_eq!(
            check(&[0x55, 0xC3], 4),
            Err(CheckError::UnknownInstruction(0))
        );
        // syscall
        assert_eq!(
            check(&[0x0F, 0x05], 4),
            Err(CheckError::UnknownInstruction(0))
        );
        // movsd through rsi instead of rdi
        let bad = [0xF2, 0x0F, 0x10, 0x86, 0, 0, 0, 0, 0xC3];
        assert_eq!(check(&bad, 4), Err(CheckError::UnknownInstruction(0)));
        assert_eq!(check(&[], 4), Err(CheckError::Empty));
    }

    #[test]
    fn rejects_jump_into_an_instruction() {
        // jmp +2 lands inside the imm of `mov eax, imm32`
        let code = [0xE9, 2, 0, 0, 0, 0xB8, 0xC3, 0xC3, 0xC3, 0xC3, 0xC3];
        assert_eq!(check(&code, 4), Err(CheckError::JumpTarget(0)));
        // jmp past the end
        let code = [0xE9, 9, 0, 0, 0, 0xC3];
        assert_eq!(check(&code, 4), Err(CheckError::JumpTarget(0)));
    }

    #[test]
    fn rejects_unpolled_back_edges() {
        // bare `jmp self`
        assert_eq!(
            check(&[0xE9, 0xFB, 0xFF, 0xFF, 0xFF], 4),
            Err(CheckError::UnpolledBackEdge(0))
        );
        // backward conditional jump
        let mut a = Asm::new();
        let top = a.label();
        a.bind(top);
        a.cmp01();
        a.jcc(Cc::A, top);
        a.ret_imm(0);
        assert!(matches!(
            check(&a.finish().unwrap(), 4),
            Err(CheckError::UnpolledBackEdge(_))
        ));
        // a jump that skips the spend and lands on the back jump
        let mut a = Asm::new();
        let (top, back, poll) = (a.label(), a.label(), a.label());
        a.bind(top);
        a.cmp01();
        a.jcc(Cc::A, back);
        a.spend();
        a.jcc(Cc::E, poll);
        a.bind(back);
        a.jmp(top);
        a.bind(poll);
        a.ret_imm(0);
        assert!(matches!(
            check(&a.finish().unwrap(), 4),
            Err(CheckError::UnpolledBackEdge(_))
        ));
    }

    /// At zero budget the exit must return. If it led on to another polled
    /// back-edge the count would wrap past zero and the loop would run on.
    #[test]
    fn rejects_a_poll_exit_that_keeps_running() {
        let mut a = Asm::new();
        let (top, on, poll) = (a.label(), a.label(), a.label());
        a.bind(top);
        a.spend();
        a.jcc(Cc::E, on);
        a.jmp(top);
        a.bind(on);
        a.spend();
        a.jcc(Cc::E, poll);
        a.jmp(on);
        a.bind(poll);
        a.ret_imm(0);
        assert!(matches!(
            check(&a.finish().unwrap(), 4),
            Err(CheckError::UnguardedSpend(_))
        ));
    }

    #[test]
    fn rejects_falling_off_the_end() {
        let mut a = Asm::new();
        a.load0(0);
        a.store0(1);
        assert_eq!(check(&a.finish().unwrap(), 4), Err(CheckError::FallsOffEnd));
    }

    /// Flip every byte of a valid program to every value: the checker must
    /// never panic, and (run under the loader's tests) whatever it accepts
    /// must still obey the rules by construction.
    #[test]
    fn mutation_never_panics() {
        let code = counting_loop().finish().unwrap();
        let mut accepted = 0u32;
        for i in 0..code.len() {
            for v in 0..=255u8 {
                let mut m = code.clone();
                m[i] = v;
                if check(&m, 3).is_ok() {
                    accepted += 1;
                }
            }
        }
        assert!(accepted >= code.len() as u32); // the identity mutations
    }

    /// A decrement that is not the poll of a back-edge could take the
    /// budget through zero, after which a later poll would not fire for
    /// 2^64 turns.
    #[test]
    fn rejects_a_spend_without_its_exit() {
        let mut a = Asm::new();
        let (top, poll) = (a.label(), a.label());
        a.spend();
        a.bind(top);
        a.spend();
        a.jcc(Cc::E, poll);
        a.jmp(top);
        a.bind(poll);
        a.ret_imm(0);
        assert!(check(&a.finish().unwrap(), 4).is_err());
    }

    /// The processor sign-extends the 32-bit displacement, so one with the
    /// top bit set addresses memory below the window however large the
    /// window is.
    #[test]
    fn rejects_a_negative_displacement() {
        // movsd xmm0, [rdi - 8] ; ret
        let code = [0xF2, 0x0F, 0x10, 0x87, 0xF8, 0xFF, 0xFF, 0xFF, 0xC3];
        assert!(check(&code, usize::MAX).is_err());
    }
}
