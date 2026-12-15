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
//! This is the argument in prose. It is short because the template set is
//! closed: the claims below can each be checked against the dozen arms of
//! `decode`. For buffers up to a stated length the same argument is
//! machine-checked, one step at a time against a separate model of the
//! processor, by the `proofs` modules here and in [`crate::a64`]. The
//! arm64 checker follows the same argument with units in place of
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
/// what lets the model checker in `proofs` cover it exhaustively.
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

/// Machine-checked proofs of [`check_bytes`] and [`control_flow`], run
/// with `cargo kani -p chidori-native`.
///
/// The proofs are inductive, so they do not unroll executions: they show
/// that ONE step from ANY state satisfying an invariant is safe, keeps the
/// invariant, and lowers a rank. The entry state satisfies the invariant,
/// so by induction on steps every execution is safe and returns.
///
/// What a step must do, against a separate model of the processor (its
/// own decoder, below), for every window size (any `usize`), every budget
/// value (any `u64`) and every outcome of every float comparison:
///
/// - *safety*: the instruction is one the model knows, lies inside the
///   buffer, touches no memory outside the window, and does not wrap the
///   budget;
/// - *invariant*: it returns, or leaves the machine in a state that again
///   satisfies the invariant (in particular at an instruction start);
/// - *termination*: a rank strictly decreases, lexicographically:
///   (budget + 1 if between a spend and its backward jump, bytes left).
///   Neither part can go below zero, so an execution entered with budget
///   `b` makes at most `(b + 1) * len` steps.
///
/// The invariant: the program counter is an instruction start; and the
/// budget is at least 1, or the next instruction is a return, or the last
/// instruction was a spend that reached zero (and the zero flag says so).
///
/// Three harnesses, and what each covers:
///
/// - `step_keeps_invariant_and_lowers_rank`: the whole checker, end to
///   end, on EVERY buffer of up to `BYTES` bytes. It also shows the
///   checker cannot panic on any such buffer, accepted or not.
/// - `decode_agrees_with_model`: `decode` alone, at every offset of every
///   buffer of up to 32 bytes: what it accepts, the model runs as one
///   harmless instruction with the effect the returned [`Kind`] names.
/// - `control_flow_keeps_invariant_and_lowers_rank`: [`control_flow`]
///   alone (it is shared with arm64), on EVERY sequence of up to `UNITS`
///   templates of any kinds at any positions below `SPAN` with any jump
///   targets, against a machine that knows of a template only what the
///   decoder lemma establishes.
///
/// The last two together reach longer programs than the first, at the
/// price of one step that is read, not machine-checked: that the scan
/// loop of [`check_bytes`] hands `control_flow` exactly the templates
/// `decode` returned, in order, and marks their starts. The first harness
/// checks that step too, within its bound.
///
/// Bounds as verified (Kani 0.68, CBMC 6.11; solver time on four shared
/// cores): `BYTES` = 16, the shortest buffer that holds a loop (`sub rsi,1;
/// jz; jmp; ret`), 7 to 13 minutes and 4.4 GB; the decoder lemma, 10
/// seconds; `UNITS` = 12 and `SPAN` = 16, 9 to 10 minutes and 4.8 GB.
/// Each harness also reports, with `kani::cover!`, that a taken backward
/// jump and a taken poll exit are among the cases it covers.
///
/// Not covered: buffers beyond these bounds; that the bytes mean what the
/// model says (see `tests/fuzz.rs`); the loader.
#[cfg(kani)]
mod proofs {
    use super::{check_bytes, control_flow, decode, Kind, Mark};

    const BYTES: usize = 16;

    /// What the model tracks: where it is, the budget, and the zero flag
    /// when it is known to describe the budget.
    #[derive(Clone, Copy)]
    struct Machine {
        pc: usize,
        rsi: u64,
        z: Option<bool>,
    }

    enum Step {
        /// Continue at this offset.
        Go(usize),
        Return,
        /// Something the proof must rule out.
        Bad,
    }

    fn rel32(code: &[u8], at: usize) -> Option<i64> {
        if at + 4 > code.len() {
            return None;
        }
        let v = code[at] as u32
            | (code[at + 1] as u32) << 8
            | (code[at + 2] as u32) << 16
            | (code[at + 3] as u32) << 24;
        Some(v as i32 as i64)
    }

    /// Both operands are `xmm0` or `xmm1`, register to register.
    fn xmm01(modrm: u8) -> bool {
        modrm & 0b1111_0110 == 0b1100_0000
    }

    /// One instruction of the processor, as far as safety depends on it.
    fn step(code: &[u8], slots: usize, m: &mut Machine) -> Step {
        let pc = m.pc;
        let byte = |k: usize| {
            if pc + k < code.len() {
                Some(code[pc + k])
            } else {
                None
            }
        };
        let Some(op) = byte(0) else {
            return Step::Bad;
        };
        let jump = |len: usize| match rel32(code, pc + len - 4) {
            Some(rel) if pc as i64 + len as i64 + rel >= 0 => {
                Step::Go((pc as i64 + len as i64 + rel) as usize)
            }
            _ => Step::Bad,
        };
        // Length of the instruction, once it is known to be harmless.
        let len = match op {
            // ret: nothing has moved the stack pointer
            0xC3 => return Step::Return,
            // mov eax, imm32
            0xB8 => 5,
            // jmp rel32
            0xE9 => return jump(5),
            // cmp edx, imm32
            0x81 if byte(1) == Some(0xFA) => {
                m.z = None;
                6
            }
            // jcc rel32, any condition
            0x0F => match byte(1) {
                Some(cc @ 0x80..=0x8F) => {
                    let taken = match (cc, m.z) {
                        (0x84, Some(z)) => z,
                        (0x85, Some(z)) => !z,
                        _ => kani::any(),
                    };
                    if taken {
                        return jump(6);
                    }
                    6
                }
                _ => return Step::Bad,
            },
            0x48 => match byte(1) {
                // mov rax, imm64
                Some(0xB8) => 10,
                // sub rsi, 1
                Some(0x83) if byte(2) == Some(0xEE) && byte(3) == Some(0x01) => {
                    if m.rsi == 0 {
                        return Step::Bad; // the budget would wrap
                    }
                    m.rsi -= 1;
                    m.z = Some(m.rsi == 0);
                    4
                }
                _ => return Step::Bad,
            },
            0x66 => match (byte(1), byte(2), byte(3), byte(4)) {
                // movq xmm0|xmm1, rax
                (Some(0x48), Some(0x0F), Some(0x6E), Some(0xC0 | 0xC8)) => 5,
                // ucomisd between xmm0 and xmm1
                (Some(0x0F), Some(0x2E), Some(modrm), _) if xmm01(modrm) => {
                    m.z = None;
                    4
                }
                _ => return Step::Bad,
            },
            0xF2 if byte(1) == Some(0x0F) => match (byte(2), byte(3)) {
                // movsd xmm0|xmm1, [rdi+disp32] / movsd [rdi+disp32], xmm0|xmm1
                (Some(0x10 | 0x11), Some(0x87 | 0x8F)) => {
                    let Some(disp) = rel32(code, pc + 4) else {
                        return Step::Bad;
                    };
                    // eight bytes at rdi + disp must be one window element
                    if disp < 0 || disp % 8 != 0 || (disp / 8) as u64 >= slots as u64 {
                        return Step::Bad;
                    }
                    8
                }
                // addsd / mulsd / subsd / divsd between xmm0 and xmm1
                (Some(0x58 | 0x59 | 0x5C | 0x5E), Some(modrm)) if xmm01(modrm) => 4,
                _ => return Step::Bad,
            },
            _ => return Step::Bad,
        };
        if pc + len > code.len() {
            return Step::Bad; // the instruction runs off the buffer
        }
        Step::Go(pc + len)
    }

    fn is_start(marks: &[Mark], at: usize) -> bool {
        at < marks.len() && marks[at] != Mark::Inside
    }

    /// `ret`, or `mov eax, imm32; ret`, read straight from the bytes.
    fn returns_at(code: &[u8], at: usize) -> bool {
        code[at] == 0xC3 || (code[at] == 0xB8 && at + 5 < code.len() && code[at + 5] == 0xC3)
    }

    fn spend_at(code: &[u8], at: usize) -> bool {
        code[at] == 0x48 && code[at + 1] == 0x83 && code[at + 2] == 0xEE && code[at + 3] == 0x01
    }

    fn invariant(code: &[u8], marks: &[Mark], m: &Machine) -> bool {
        is_start(marks, m.pc)
            && (m.rsi >= 1
                || returns_at(code, m.pc)
                || (m.z == Some(true)
                    && m.pc >= 4
                    && is_start(marks, m.pc - 4)
                    && spend_at(code, m.pc - 4)))
    }

    /// A `jmp` at `at` that does not go forward.
    fn back_jmp(code: &[u8], at: usize) -> bool {
        at < code.len()
            && code[at] == 0xE9
            && matches!(rel32(code, at + 1), Some(rel) if rel + 5 <= 0)
    }

    /// First part of the rank: the budget, plus one between a spend and
    /// its backward jump (on the `jz` or on the `jmp`).
    fn rank(code: &[u8], m: &Machine) -> u128 {
        let pending = back_jmp(code, m.pc) || (code[m.pc] == 0x0F && back_jmp(code, m.pc + 6));
        m.rsi as u128 + pending as u128
    }

    /// Any accepted buffer, with the checker's marks.
    fn accepted() -> ([u8; BYTES], usize, usize, [Mark; BYTES]) {
        let code: [u8; BYTES] = kani::any();
        let len: usize = kani::any();
        kani::assume(len >= 1 && len <= BYTES);
        let slots: usize = kani::any();
        let mut marks = [Mark::Inside; BYTES];
        let mut insns = [(0, Kind::Plain); BYTES];
        let ok = check_bytes(&code[..len], slots, &mut marks[..len], &mut insns[..len]).is_ok();
        kani::assume(ok);
        (code, len, slots, marks)
    }

    #[kani::proof]
    #[kani::unwind(18)]
    fn step_keeps_invariant_and_lowers_rank() {
        let (code, len, slots, marks) = accepted();
        let (code, marks) = (&code[..len], &marks[..len]);
        // Entry is at offset 0 with a budget of at least 1, which
        // satisfies the invariant because offset 0 is a start.
        assert!(is_start(marks, 0));
        let mut m = Machine {
            pc: kani::any(),
            rsi: kani::any(),
            z: kani::any(),
        };
        kani::assume(invariant(code, marks, &m));
        let before = m;
        match step(code, slots, &mut m) {
            Step::Bad => panic!("unsafe step"),
            Step::Return => {}
            Step::Go(pc) => {
                m.pc = pc;
                assert!(invariant(code, marks, &m));
                let (r0, r1) = (rank(code, &before), rank(code, &m));
                assert!(r1 < r0 || (r1 == r0 && m.pc > before.pc));
                // The proof is not vacuous: accepted buffers do loop, and
                // do reach the poll exit at zero budget.
                kani::cover!(m.pc < before.pc, "a backward jump is taken");
                kani::cover!(m.rsi == 0 && m.pc > before.pc + 6, "the poll exit is taken");
            }
        }
    }

    /// The decoder lemma: whatever `decode` accepts at any offset of any
    /// buffer up to `DECODE_BYTES` long, the model runs as one harmless
    /// instruction of the same length whose effect is what the returned
    /// [`Kind`] says. This is all `control_flow` is told about the bytes.
    #[kani::proof]
    fn decode_agrees_with_model() {
        const DECODE_BYTES: usize = 32;
        let code: [u8; DECODE_BYTES] = kani::any();
        let len: usize = kani::any();
        kani::assume(len >= 1 && len <= DECODE_BYTES);
        let code = &code[..len];
        let at: usize = kani::any();
        kani::assume(at < len);
        let slots: usize = kani::any();
        let Ok((n, kind)) = decode(code, at, slots) else {
            return;
        };
        assert!(n >= 1 && at + n <= len);
        // Only `mov eax, imm32` begins with this byte; `check_bytes`
        // relies on that to recognise `mov eax; ret` as a return.
        assert!(code[at] != 0xB8 || kind == Kind::Plain);
        let before = Machine {
            pc: at,
            rsi: kani::any(),
            z: kani::any(),
        };
        let mut m = before;
        let step = step(code, slots, &mut m);
        let same = m.rsi == before.rsi && m.z == before.z;
        match kind {
            Kind::Plain => {
                assert!(matches!(step, Step::Go(pc) if pc == at + n));
                assert!(m.rsi == before.rsi && (m.z == before.z || m.z.is_none()));
            }
            Kind::Spend if before.rsi == 0 => {
                assert!(matches!(step, Step::Bad));
            }
            Kind::Spend => {
                assert!(matches!(step, Step::Go(pc) if pc == at + n));
                assert!(m.rsi == before.rsi - 1 && m.z == Some(m.rsi == 0));
            }
            Kind::Jcc(t, jz) => {
                let Step::Go(pc) = step else {
                    panic!("unsafe jump");
                };
                assert!(same && (pc == t || pc == at + n));
                if let (true, Some(z)) = (jz, before.z) {
                    assert!(pc == if z { t } else { at + n });
                }
            }
            Kind::Jmp(t) => {
                assert!(same && matches!(step, Step::Go(pc) if pc == t));
            }
            Kind::Ret => {
                assert!(matches!(step, Step::Return));
            }
        }
    }

    // ---- The control-flow lemma, shared by both processors ----
    //
    // `control_flow` sees only the decoded units, so it is proved against
    // a machine that knows only what the decoder lemmas (above, and in
    // `a64::proofs`) establish about a unit of each `Kind`. This leaves
    // out the bytes, which is what lets the bounds be larger: EVERY
    // sequence of up to `UNITS` units of any kinds, at any increasing
    // positions below `SPAN`, with any jump targets at all.

    const UNITS: usize = 12;
    const SPAN: usize = 16;

    #[derive(Clone, Copy)]
    struct Flow {
        /// Index of the unit about to run.
        n: usize,
        budget: u64,
        z: Option<bool>,
    }

    struct Program {
        units: [(usize, Kind); UNITS],
        count: usize,
        /// The marks after `control_flow` accepted.
        marks: [Mark; SPAN],
        span: usize,
        /// For a position where a unit starts, its index in `units`.
        index: [usize; SPAN],
    }

    fn any_kind() -> Kind {
        match kani::any::<u8>() {
            0 => Kind::Plain,
            1 => Kind::Spend,
            2 => Kind::Jcc(kani::any(), kani::any()),
            3 => Kind::Jmp(kani::any()),
            _ => Kind::Ret,
        }
    }

    /// Any units and marks that the first pass of either checker could
    /// hand to `control_flow`, and that it accepts.
    fn accepted_flow() -> Program {
        let count: usize = kani::any();
        let span: usize = kani::any();
        kani::assume(count >= 1 && count <= UNITS && span <= SPAN);
        let mut p = Program {
            units: [(0, Kind::Plain); UNITS],
            count,
            marks: [Mark::Inside; SPAN],
            span,
            index: [0; SPAN],
        };
        // Units start at 0 and at increasing positions; each start is
        // marked, everything else stays `Inside`.
        let mut low = 0;
        for n in 0..count {
            let at: usize = kani::any();
            kani::assume(at < span && at >= low && (n > 0 || at == 0));
            low = at + 1;
            p.units[n] = (at, any_kind());
            p.index[at] = n;
            p.marks[at] = if kani::any() {
                Mark::Return
            } else {
                Mark::Start
            };
        }
        // Only a unit that returns is marked as a return.
        for n in 0..count {
            kani::assume(p.marks[p.units[n].0] != Mark::Return || returns(&p, n));
        }
        let ok = control_flow(&p.units[..count], &mut p.marks[..span], 1).is_ok();
        kani::assume(ok);
        p
    }

    /// Unit `n` ends execution without spending: it is a return, or (the
    /// x86 `mov eax, imm32`) a plain unit directly before one.
    fn returns(p: &Program, n: usize) -> bool {
        let ret = |k: usize| k < p.count && p.units[k].1 == Kind::Ret;
        ret(n) || (p.units[n].1 == Kind::Plain && ret(n + 1))
    }

    /// One unit, as the decoder lemmas describe it. `Go` carries the
    /// index of the next unit.
    fn flow_step(p: &Program, m: &mut Flow) -> Step {
        let next = if m.n + 1 < p.count {
            Step::Go(m.n + 1)
        } else {
            Step::Bad // ran off the buffer
        };
        let land = |t: usize| {
            if t < p.span && p.marks[t] != Mark::Inside {
                Step::Go(p.index[t])
            } else {
                Step::Bad // into the middle of a unit, or out of the buffer
            }
        };
        match p.units[m.n].1 {
            Kind::Plain => {
                if kani::any() {
                    m.z = None;
                }
                next
            }
            Kind::Spend => {
                if m.budget == 0 {
                    return Step::Bad; // the budget would wrap
                }
                m.budget -= 1;
                m.z = Some(m.budget == 0);
                next
            }
            Kind::Jcc(t, jz) => {
                let taken = match (jz, m.z) {
                    (true, Some(z)) => z,
                    _ => kani::any(),
                };
                if taken {
                    land(t)
                } else {
                    next
                }
            }
            Kind::Jmp(t) => land(t),
            Kind::Ret => Step::Return,
        }
    }

    fn flow_invariant(p: &Program, m: &Flow) -> bool {
        m.n < p.count
            && (m.budget >= 1
                || returns(p, m.n)
                || (m.z == Some(true) && m.n >= 1 && p.units[m.n - 1].1 == Kind::Spend))
    }

    fn flow_rank(p: &Program, m: &Flow) -> u128 {
        let back = |k: usize| k < p.count && matches!(p.units[k], (at, Kind::Jmp(t)) if t <= at);
        m.budget as u128 + (back(m.n) || back(m.n + 1)) as u128
    }

    /// For accepted units, one unit from any state satisfying the
    /// invariant is safe, keeps the invariant, and lowers the rank. The
    /// invariant holds on entry: unit 0 exists, and the budget is >= 1.
    #[kani::proof]
    #[kani::unwind(14)]
    fn control_flow_keeps_invariant_and_lowers_rank() {
        let p = accepted_flow();
        let before = Flow {
            n: kani::any(),
            budget: kani::any(),
            z: kani::any(),
        };
        kani::assume(flow_invariant(&p, &before));
        let mut m = before;
        match flow_step(&p, &mut m) {
            Step::Bad => panic!("unsafe step"),
            Step::Return => {}
            Step::Go(n) => {
                m.n = n;
                assert!(flow_invariant(&p, &m));
                let (r0, r1) = (flow_rank(&p, &before), flow_rank(&p, &m));
                assert!(r1 < r0 || (r1 == r0 && m.n > before.n));
                kani::cover!(m.n < before.n, "a backward jump is taken");
                kani::cover!(
                    m.budget == 0 && m.n > before.n + 1,
                    "the poll exit is taken"
                );
            }
        }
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
