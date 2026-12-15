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
//! **Termination.** Call an execution of a backward jump a *back step*.
//! Offsets strictly increase between back steps, so at most one pass over
//! the buffer happens between two of them. A backward jump is accepted
//! only as the last of `sub rsi,1; jz F; jmp back`, with no jump into the
//! `jz` or the `jmp`. So every back step is preceded, with nothing in
//! between, by a decrement of `rsi` that did not reach zero. `rsi` is
//! written by nothing else. Starting from `rsi` = `budget` >= 1, the
//! decrement reaches zero at the `budget`-th time at the latest, and then
//! the `jz` is taken. Its target `F` is a return (`ret`, or `mov eax` then
//! `ret`), so execution ends there. Total: fewer than `budget` back steps,
//! and at most `budget` passes over the buffer.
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
    /// Backward jump that does not spend poll budget first.
    UnpolledBackEdge(usize),
    /// The last instruction can fall off the end of the buffer.
    FallsOffEnd,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Plain,
    Spend,
    /// conditional jump (target offset, is `jz`)
    Jcc(usize, bool),
    Jmp(usize),
    Ret,
}

fn u32_at(code: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(code.get(at..at + 4)?.try_into().ok()?))
}

/// Decode one template at `at`: its length and kind.
fn decode(code: &[u8], at: usize, slots: usize) -> Result<(usize, Kind), CheckError> {
    let unknown = CheckError::UnknownInstruction(at);
    let rest = &code[at..];
    let jump = |len: usize| -> Result<usize, CheckError> {
        let rel = u32_at(code, at + len - 4).ok_or(unknown)? as i32 as i64;
        usize::try_from(at as i64 + len as i64 + rel).map_err(|_| CheckError::JumpTarget(at))
    };
    match rest {
        // movsd xmm0|xmm1, [rdi+disp32]  /  movsd [rdi+disp32], xmm0
        [0xF2, 0x0F, 0x10, 0x87 | 0x8F, ..] | [0xF2, 0x0F, 0x11, 0x87, ..] => {
            let d = u32_at(code, at + 4).ok_or(unknown)? as usize;
            if !d.is_multiple_of(8) || d / 8 >= slots {
                return Err(CheckError::WindowAccess(at));
            }
            Ok((8, Kind::Plain))
        }
        // addsd / mulsd / subsd / divsd xmm0, xmm1
        [0xF2, 0x0F, 0x58 | 0x59 | 0x5C | 0x5E, 0xC1, ..] => Ok((4, Kind::Plain)),
        // mov rax, imm64
        [0x48, 0xB8, ..] if rest.len() >= 10 => Ok((10, Kind::Plain)),
        // movq xmm0|xmm1, rax
        [0x66, 0x48, 0x0F, 0x6E, 0xC0 | 0xC8, ..] => Ok((5, Kind::Plain)),
        // ucomisd xmm0, xmm1  /  ucomisd xmm1, xmm0
        [0x66, 0x0F, 0x2E, 0xC1 | 0xC8, ..] => Ok((4, Kind::Plain)),
        // sub rsi, 1
        [0x48, 0x83, 0xEE, 0x01, ..] => Ok((4, Kind::Spend)),
        // cmp edx, imm32
        [0x81, 0xFA, ..] if rest.len() >= 6 => Ok((6, Kind::Plain)),
        // mov eax, imm32
        [0xB8, ..] if rest.len() >= 5 => Ok((5, Kind::Plain)),
        // jcc rel32 (b, ae, e, ne, be, a, p, np)
        [0x0F, cc @ (0x82..=0x87 | 0x8A | 0x8B), ..] if rest.len() >= 6 => {
            Ok((6, Kind::Jcc(jump(6)?, *cc == 0x84)))
        }
        // jmp rel32
        [0xE9, ..] if rest.len() >= 5 => Ok((5, Kind::Jmp(jump(5)?))),
        [0xC3, ..] => Ok((1, Kind::Ret)),
        _ => Err(unknown),
    }
}

/// Whether the instruction at offset `t` is `ret`, or `mov eax, imm32`
/// directly followed by `ret`.
fn returns_at(code: &[u8], insns: &[(usize, Kind)], t: usize) -> bool {
    let Ok(i) = insns.binary_search_by_key(&t, |&(at, _)| at) else {
        return false;
    };
    insns[i].1 == Kind::Ret || (code[t] == 0xB8 && matches!(insns.get(i + 1), Some((_, Kind::Ret))))
}

/// Accept `code` for a window of `slots` f64 registers, or say why not.
pub fn check(code: &[u8], slots: usize) -> Result<(), CheckError> {
    if code.is_empty() {
        return Err(CheckError::Empty);
    }
    let mut starts = vec![false; code.len()];
    let mut insns: Vec<(usize, Kind)> = Vec::new();
    let mut at = 0;
    while at < code.len() {
        let (len, kind) = decode(code, at, slots)?;
        starts[at] = true;
        insns.push((at, kind));
        at += len;
    }
    for (i, &(at, kind)) in insns.iter().enumerate() {
        let target = match kind {
            Kind::Jcc(t, _) | Kind::Jmp(t) => t,
            _ => continue,
        };
        if !starts.get(target).copied().unwrap_or(false) {
            return Err(CheckError::JumpTarget(at));
        }
        if target <= at {
            // A backward jump must be `sub rsi,1; jz <forward>; jmp <back>`:
            // each one spends budget, and at zero control leaves forward.
            let polled = matches!(kind, Kind::Jmp(_))
                && i >= 2
                && insns[i - 2].1 == Kind::Spend
                // ... and at zero budget control must return at once (`ret`,
                // or `mov eax, imm32; ret`): if it could reach another
                // back-edge the count would wrap and never be zero again.
                && matches!(insns[i - 1], (jz_at, Kind::Jcc(t, true))
                    if t > jz_at && returns_at(code, &insns, t))
                // nothing may jump between the spend and the back jump
                && !insns.iter().any(|&(_, k)| {
                    matches!(k, Kind::Jcc(t, _) | Kind::Jmp(t) if t == insns[i - 1].0 || t == at)
                });
            if !polled {
                return Err(CheckError::UnpolledBackEdge(at));
            }
        }
    }
    match insns.last() {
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
            Err(CheckError::UnpolledBackEdge(_))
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
}
