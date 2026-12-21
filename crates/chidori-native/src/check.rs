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
//! `decode`. The same argument is machine-checked for buffers of ANY
//! length, one step at a time against a separate model of the processor,
//! by the `proofs` modules here and in [`crate::a64`]; `proofs` states the
//! theorem and names the harness behind each step of the induction. The
//! arm64 checker follows the same argument with units in place of
//! instructions.
//!
//! The checker runs in two stages. The first ([`rules`] with
//! [`control_flow`]) decodes linearly and applies the rules below. The
//! second ([`certify`]) rechecks every offset the first stage marked, each
//! on its own ([`certified_unit`]). The proofs rest on the second stage
//! alone: its facts are local, which is what lets a proof about one step
//! hold in a buffer of any length.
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
//! own `unsafe` blocks. Nor does it say anything about the numbers the code
//! computes; that the tier's own code computes the interpreter's results
//! is proved separately, in [`crate::tier`].
//!
//! Harnesses as verified (Kani 0.68, CBMC 6.11, one at a time on four
//! shared cores, with `--no-assertion-reach-checks`), with verification
//! time. For code of any length:
//!
//! - decoder lemmas, `check::proofs::decode_agrees_with_model` 3.5
//!   minutes and `a64::proofs::decode_agrees_with_model` 40 seconds;
//! - the unit-level step, `any_length_flow_x86_{plain,spend,jcc,jmp}`
//!   3.5, 11, 20 and 11.5 minutes, and
//!   `any_length_flow_a64_{plain,spend,jcc,jmp}` 2.5, 7, 11 and 7
//!   minutes (the step harnesses use the kissat solver).
//!
//! Bounded: `rules_pass_certify` 10 minutes (16 bytes) and 8 minutes (16
//! words, kissat); the end-to-end cross-checks
//! `step_keeps_invariant_and_lowers_rank` 4 minutes (16 bytes),
//! `unit_keeps_invariant_and_lowers_rank` 12 minutes (16 words), and
//! `accepted_code_is_safe` 3 minutes (7 words, budget 2). The largest
//! needs about 11 GB.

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
    /// The rules above held but the local recheck of an instruction
    /// failed ([`certify`]). Not expected to happen: it would mean the
    /// rules and their recheck disagree, and the recheck is what the
    /// proofs rely on.
    Uncertified(usize),
}

/// What a decoded template does to control flow. Shared with the arm64
/// checker, where a jump target is a word index and `jz` is `b.eq`.
#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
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
#[cfg_attr(kani, derive(kani::Arbitrary))]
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

/// Read access to a buffer by index: what the checker needs of its input
/// and of its marks. The checker reads slices through it; the proofs stand
/// in a buffer of any length of which only a few windows exist.
pub(crate) trait Buf<T: Copy> {
    fn size(&self) -> usize;
    /// The item at `i`, which is below `size()`.
    fn item(&self, i: usize) -> T;
}

impl<T: Copy> Buf<T> for [T] {
    fn size(&self) -> usize {
        self.len()
    }
    fn item(&self, i: usize) -> T {
        self[i]
    }
}

/// The longest template, `mov rax, imm64`.
const MAX_LEN: usize = 10;

/// Decode one template at `at`: its length and kind.
pub(crate) fn decode<C: Buf<u8> + ?Sized>(
    code: &C,
    at: usize,
    slots: usize,
) -> Result<(usize, Kind), CheckError> {
    let unknown = CheckError::UnknownInstruction(at);
    // The bytes at `at`, zero-filled past the end of the buffer. A match
    // below counts only if all `len` bytes of the template are real.
    let avail = code.size() - at;
    let b = |k: usize| if k < avail { code.item(at + k) } else { 0 };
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
///
/// Two stages: the rules ([`rules`]) decide and leave their marks; then
/// [`certify`] rechecks every marked offset on its own. The proof for
/// buffers of any length rests on the second stage only.
pub(crate) fn check_bytes(
    code: &[u8],
    slots: usize,
    marks: &mut [Mark],
    insns: &mut [(usize, Kind)],
) -> Result<(), CheckError> {
    rules(code, slots, marks, insns)?;
    certify(marks, 1, |q| certified(code, &*marks, q, slots))
}

/// The marks that [`certified`] judges by: the start of a template, and
/// one that a jump may land on.
fn is_start<M: Buf<Mark> + ?Sized>(marks: &M, t: usize) -> bool {
    t < marks.size() && marks.item(t) != Mark::Inside
}

fn is_landing<M: Buf<Mark> + ?Sized>(marks: &M, t: usize) -> bool {
    t < marks.size() && matches!(marks.item(t), Mark::Start | Mark::Return)
}

/// The second stage, for both processors: offset 0 is marked, and every
/// marked offset `q` passes `ok(q)`, a test that looks only at `q` and at
/// the few offsets its unit names. `scale` is as in [`control_flow`].
pub(crate) fn certify(
    marks: &[Mark],
    scale: usize,
    ok: impl Fn(usize) -> bool,
) -> Result<(), CheckError> {
    if !is_start(marks, 0) {
        return Err(CheckError::Uncertified(0));
    }
    for (q, &mark) in marks.iter().enumerate() {
        if mark != Mark::Inside && !ok(q) {
            return Err(CheckError::Uncertified(q * scale));
        }
    }
    Ok(())
}

/// The local facts about the unit at a marked offset `q`, shared by both
/// processors. `decode` decodes a unit (in the same units as `q`);
/// `prefix` says whether a plain unit may be the first half of a return
/// (x86-64 `mov eax, imm32` before `ret`); `longest` is the length of the
/// longest unit.
///
/// - the unit decodes, and is no longer than `longest`;
/// - a unit that can fall through is followed by a marked offset;
/// - only a spend, or a conditional jump that is itself
///   [`Mark::Guarded`], may fall through to a [`Mark::Guarded`] offset;
/// - a jump lands on [`Mark::Start`] or [`Mark::Return`];
/// - a conditional jump goes forward;
/// - a spend is followed by a `jz` to a [`Mark::Return`];
/// - a backward jump is [`Mark::Guarded`];
/// - [`Mark::Return`] is on a return, or on a `prefix` unit followed by
///   one.
///
/// Together these say, about any execution: a backward jump can only be
/// reached by falling through from a guarded `jz`, which can only be
/// reached by falling through from a spend, whose `jz` leaves for a return
/// when the budget reaches zero. The proofs need nothing else, so marks
/// may even overlap: each marked offset is a sound unit on its own.
pub(crate) fn certified_unit<C: ?Sized, M: Buf<Mark> + ?Sized>(
    code: &C,
    marks: &M,
    q: usize,
    decode: impl Fn(&C, usize) -> Option<(usize, Kind)>,
    prefix: impl Fn(&C, usize) -> bool,
    longest: usize,
) -> bool {
    let n = marks.size();
    if q >= n {
        return false;
    }
    let Some((len, kind)) = decode(code, q) else {
        return false;
    };
    if len == 0 || len > longest || len > n - q {
        return false;
    }
    let next = q + len;
    let mark = marks.item(q);
    if mark == Mark::Return
        && kind != Kind::Ret
        && !(kind == Kind::Plain
            && prefix(code, q)
            && is_start(marks, next)
            && matches!(decode(code, next), Some((_, Kind::Ret))))
    {
        return false;
    }
    // Falling through to `next`, which must be marked; only a spend or a
    // guarded conditional jump may fall through to a guarded offset.
    let falls = || {
        is_start(marks, next)
            && (marks.item(next) != Mark::Guarded
                || kind == Kind::Spend
                || (matches!(kind, Kind::Jcc(..)) && mark == Mark::Guarded))
    };
    match kind {
        Kind::Plain => falls(),
        Kind::Spend => {
            falls()
                && matches!(decode(code, next), Some((_, Kind::Jcc(t, true)))
                    if t < n && marks.item(t) == Mark::Return)
        }
        Kind::Jcc(t, _) => t > q && is_landing(marks, t) && falls(),
        Kind::Jmp(t) => is_landing(marks, t) && (t > q || mark == Mark::Guarded),
        Kind::Ret => true,
    }
}

/// [`certified_unit`] for x86-64.
pub(crate) fn certified<C: Buf<u8> + ?Sized, M: Buf<Mark> + ?Sized>(
    code: &C,
    marks: &M,
    q: usize,
    slots: usize,
) -> bool {
    certified_unit(
        code,
        marks,
        q,
        |c, at| decode(c, at, slots).ok(),
        |c, at| c.item(at) == 0xB8,
        MAX_LEN,
    )
}

/// The first stage: decode linearly from offset 0, mark the starts and
/// returns, and apply [`control_flow`].
fn rules(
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

/// A model of the processor for the x86-64 templates, written apart from
/// [`decode`]: what the proofs check the checker against, and what the
/// randomized test in `tests` runs. `choose` stands for what the model does
/// not track (the outcome of a float comparison).
#[cfg(any(test, kani))]
pub(crate) mod model {
    use super::{Buf, Mark};

    /// What the model tracks: where it is, the budget, and the zero flag
    /// when it is known to describe the budget.
    #[derive(Clone, Copy, Debug)]
    pub(crate) struct Machine {
        pub(crate) pc: usize,
        pub(crate) rsi: u64,
        pub(crate) z: Option<bool>,
    }

    pub(crate) enum Step {
        /// Continue at this offset.
        Go(usize),
        Return,
        /// Something the proof must rule out.
        Bad,
    }

    fn rel32<C: Buf<u8> + ?Sized>(code: &C, at: usize) -> Option<i64> {
        if at > code.size() || code.size() - at < 4 {
            return None;
        }
        let v = code.item(at) as u32
            | (code.item(at + 1) as u32) << 8
            | (code.item(at + 2) as u32) << 16
            | (code.item(at + 3) as u32) << 24;
        Some(v as i32 as i64)
    }

    /// Both operands are `xmm0` or `xmm1`, register to register.
    fn xmm01(modrm: u8) -> bool {
        modrm & 0b1111_0110 == 0b1100_0000
    }

    /// One instruction of the processor, as far as safety depends on it.
    pub(crate) fn step<C: Buf<u8> + ?Sized>(
        code: &C,
        slots: usize,
        m: &mut Machine,
        choose: &mut impl FnMut() -> bool,
    ) -> Step {
        let pc = m.pc;
        let byte = |k: usize| {
            if pc < code.size() && k < code.size() - pc {
                Some(code.item(pc + k))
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
                        _ => choose(),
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
        if byte(len - 1).is_none() {
            return Step::Bad; // the instruction runs off the buffer
        }
        Step::Go(pc + len)
    }

    pub(crate) fn is_start<M: Buf<Mark> + ?Sized>(marks: &M, at: usize) -> bool {
        at < marks.size() && marks.item(at) != Mark::Inside
    }

    /// `ret`, or `mov eax, imm32; ret`, read straight from the bytes.
    fn returns_at<C: Buf<u8> + ?Sized>(code: &C, at: usize) -> bool {
        code.item(at) == 0xC3
            || (code.item(at) == 0xB8 && code.size() - at > 5 && code.item(at + 5) == 0xC3)
    }

    fn spend_at<C: Buf<u8> + ?Sized>(code: &C, at: usize) -> bool {
        code.size() - at >= 4
            && code.item(at) == 0x48
            && code.item(at + 1) == 0x83
            && code.item(at + 2) == 0xEE
            && code.item(at + 3) == 0x01
    }

    /// The program counter is an instruction start; and the budget is at
    /// least 1, or the next instruction is a return, or the last
    /// instruction was a spend that reached zero (and the zero flag says
    /// so).
    pub(crate) fn invariant<C: Buf<u8> + ?Sized, M: Buf<Mark> + ?Sized>(
        code: &C,
        marks: &M,
        m: &Machine,
    ) -> bool {
        is_start(marks, m.pc)
            && (m.rsi >= 1
                || returns_at(code, m.pc)
                || (m.z == Some(true)
                    && m.pc >= 4
                    && is_start(marks, m.pc - 4)
                    && spend_at(code, m.pc - 4)))
    }

    /// A `jmp` at `at` that does not go forward.
    fn back_jmp<C: Buf<u8> + ?Sized>(code: &C, at: usize) -> bool {
        at < code.size()
            && code.item(at) == 0xE9
            && matches!(rel32(code, at + 1), Some(rel) if rel + 5 <= 0)
    }

    /// First part of the rank: the budget, plus one between a spend and
    /// its backward jump (on the `jz` or on the `jmp`). The second part is
    /// the bytes left, `len - pc`.
    pub(crate) fn rank<C: Buf<u8> + ?Sized>(code: &C, m: &Machine) -> u128 {
        let pending = back_jmp(code, m.pc) || (code.item(m.pc) == 0x0F && back_jmp(code, m.pc + 6));
        m.rsi as u128 + pending as u128
    }
}

/// Buffers of any length for the proofs. Neither holds the whole buffer:
/// each holds only what a harness looks at, and everything else is
/// arbitrary, so what a harness proves holds whatever the rest is.
#[cfg(kani)]
pub(crate) mod sparse {
    use super::{Buf, Kind, Mark};
    use std::cell::Cell;

    /// A buffer of any length `len` of which one window of `W` items, at
    /// any position, exists. Reading outside the window fails the proof,
    /// so nothing proved depends on an item outside it.
    pub(crate) struct Sparse<T, const W: usize> {
        len: usize,
        base: usize,
        items: [T; W],
    }

    impl<T: Copy + kani::Arbitrary, const W: usize> Sparse<T, W> {
        pub(crate) fn new(len: usize, base: usize) -> Self {
            Sparse {
                len,
                base,
                items: kani::any(),
            }
        }
    }

    impl<T: Copy + kani::Arbitrary, const W: usize> Buf<T> for Sparse<T, W> {
        fn size(&self) -> usize {
            self.len
        }

        fn item(&self, i: usize) -> T {
            assert!(i < self.len, "read past the end of the buffer");
            assert!(
                i >= self.base && i - self.base < W,
                "read outside the window"
            );
            self.items[i - self.base]
        }
    }

    /// What the control-flow lemma knows of one offset: what decoding a
    /// unit there gives, whether a unit there may be the first half of a
    /// return, and its mark.
    #[derive(Clone, Copy, kani::Arbitrary)]
    pub(crate) struct Info {
        pub(crate) unit: Option<(usize, Kind)>,
        pub(crate) prefix: bool,
        pub(crate) mark: Mark,
    }

    /// An arbitrary function from the offsets of a buffer of any length
    /// `len` to [`Info`], of which two windows of `W` offsets, at any
    /// positions, exist (agreeing where they overlap). Looking outside the
    /// windows fails the proof while `strict` is on, so the step and the
    /// claims about it depend on nothing else. While it is off (evaluating
    /// the hypotheses), it gives a fresh arbitrary value: that only
    /// weakens the hypotheses, since the real buffer's value is one of the
    /// values allowed.
    pub(crate) struct Oracle<const W: usize> {
        len: usize,
        base: [usize; 2],
        open: [bool; 2],
        items: [[Info; W]; 2],
        strict: Cell<bool>,
    }

    impl<const W: usize> Oracle<W> {
        pub(crate) fn new(len: usize) -> Self {
            Oracle {
                len,
                base: [0; 2],
                open: [false; 2],
                items: kani::any(),
                strict: Cell::new(true),
            }
        }

        /// Window `w` starts at `base`; where it overlaps the other
        /// window, they agree.
        pub(crate) fn open(&mut self, w: usize, base: usize) {
            self.base[w] = base;
            self.open[w] = true;
            for k in 0..W {
                if let Some(v) = self.find(1 - w, base + k) {
                    let mine = self.items[w][k];
                    kani::assume(
                        mine.unit == v.unit && mine.prefix == v.prefix && mine.mark == v.mark,
                    );
                }
            }
        }

        fn find(&self, w: usize, i: usize) -> Option<Info> {
            if self.open[w] && i >= self.base[w] && i - self.base[w] < W {
                Some(self.items[w][i - self.base[w]])
            } else {
                None
            }
        }

        pub(crate) fn strict(&self, on: bool) {
            self.strict.set(on);
        }

        pub(crate) fn get(&self, i: usize) -> Info {
            assert!(i < self.len, "looked past the end of the buffer");
            match (self.find(0, i), self.find(1, i)) {
                (Some(v), _) | (None, Some(v)) => v,
                (None, None) => {
                    assert!(!self.strict.get(), "looked outside the windows");
                    kani::any()
                }
            }
        }
    }

    impl<const W: usize> Buf<Mark> for Oracle<W> {
        fn size(&self) -> usize {
            self.len
        }

        fn item(&self, i: usize) -> Mark {
            self.get(i).mark
        }
    }
}

/// Machine-checked proofs of [`check_bytes`], run with
/// `cargo kani -p chidori-native` (the long ones with
/// `--no-assertion-reach-checks`; see the timings at the top of this file).
///
/// # The theorem
///
/// For every buffer `code` of any length from 1 to `MAX_LEN_PROVED` = 2^62
/// bytes (past any address space), every window size `slots` (any
/// `usize`) and every budget `b >= 1` (any `u64`): if `check(code, slots)`
/// accepts, then every execution of [`model`] from offset 0 with
/// `rsi = b`, whatever each float comparison decides,
///
/// - never takes a [`model::Step::Bad`] step: it runs only templates the
///   model knows, each wholly inside the buffer, touches no memory but
///   `window[0..slots]`, never jumps outside the buffer or to an offset
///   that is not an instruction start, and never decrements the budget
///   at zero; and
/// - returns after at most `(b + 2) * code.len()` instructions.
///
/// The same holds for arm64 (`a64::check`, in words, one unit of up to
/// five words per step), where safety also covers the window pointer and
/// the constant register.
///
/// # The induction, and the harness that discharges each step
///
/// Let `marks` be the checker's marks for an accepted buffer.
///
/// 1. *What acceptance gives* (read, not machine-checked; it is the loop
///    of [`certify`], eight lines): offset 0 is marked, and
///    [`certified_unit`] holds at EVERY marked offset. That predicate looks
///    only at its offset, the offset after its unit, and its jump target,
///    so it is a fact about one place, whatever the buffer's length.
/// 2. *Units behave as decoded*: at any offset of a buffer of ANY length,
///    whatever `decode` accepts, the model runs as one harmless
///    instruction of that length whose effect on (pc, budget, zero flag)
///    is what the returned [`Kind`] says (`decode_agrees_with_model`; for
///    arm64 `a64::proofs::decode_agrees_with_model`, which also shows the
///    window pointer and constant register as the next unit needs them).
///    So an execution of the model, seen at unit starts, is an execution
///    of the unit-level machine `unit_step` over the function
///    `q -> (decode(q), code[q] == 0xB8, marks[q])`.
/// 3. *Base*: the entry state (`pc = 0`, budget `b >= 1`) satisfies the
///    unit-level invariant (`any_invariant`): offset 0 is marked and the
///    budget is at least 1. This is immediate from the definition.
/// 4. *Step*: for a buffer of ANY length (up to 2^62), ANY `pc`, ANY
///    function from offsets to (decoded unit, return prefix, mark) — an
///    [`sparse::Oracle`], so in particular the real one — and ANY budget
///    and zero flag: if the invariant holds and `certified_unit` holds at
///    the marked offsets the step depends on (`pc`, the offset after its
///    unit, and its jump target),
///    then one unit step is not `Bad`, and it either returns or reaches a
///    state that satisfies the invariant again with a lower rank: the pair
///    (`any_rank`, `len - pc`) decreases lexicographically, where
///    `any_rank` is the budget plus one at a [`Mark::Guarded`] offset (the
///    `jz` and the backward jump of a polled back-edge). Discharged by
///    `any_length_flow_x86_{plain,spend,jcc,jmp}` and
///    `any_length_flow_a64_{plain,spend,jcc,jmp}`, one harness per kind of
///    unit at `pc` so that each is small enough to solve; the four kinds
///    cover every unit.
/// 5. *Conclusion*: by induction on the number of units run, every state
///    reached satisfies the invariant and no step is `Bad`. The first part
///    of the rank is at most `b + 1`; while it stays the same `pc`
///    strictly increases, which can happen at most `len` times in a row.
///    So at most `(b + 2) * len` units run before a return.
///
/// The oracle holds two windows of real (arbitrary) values, at `pc` and
/// at the jump target. The step and the claims about it may look only
/// inside them, or the proof fails; the hypotheses of step 4 may look
/// further, and there get a fresh arbitrary value, which only weakens
/// them. So the harnesses are about a step anywhere in a buffer of any
/// length, not about short buffers.
///
/// # Other harnesses
///
/// - `rules_pass_certify`: the checker's second stage never rejects what
///   its first stage accepted, on EVERY buffer of up to `BYTES` bytes; for
///   long buffers the randomized test `long_random_code_is_safe_on_the_model`
///   checks the same. This is about what the checker accepts, not about
///   safety, which needs only the second stage.
/// - `step_keeps_invariant_and_lowers_rank`: an independent bounded
///   cross-check, end to end on EVERY buffer of up to `BYTES` bytes that
///   the first stage accepts (with `rules_pass_certify`, every buffer the
///   checker accepts), against the byte-level model with its own invariant
///   and rank. It also shows the first stage cannot panic on any such
///   buffer, accepted or not; `rules_pass_certify` shows the same of the
///   second stage.
///
/// What the theorem still assumes: that [`model`] says what the bytes do
/// on the processor (cross-checked against real execution by
/// `tests/fuzz.rs`, not proved); that `certify`'s loop means what step 1
/// says (read); and the loader's own `unsafe`.
#[cfg(kani)]
mod proofs {
    use super::model::{invariant, is_start, rank, step, Machine, Step};
    use super::sparse::{Oracle, Sparse};
    use super::{certified, certified_unit, decode, rules, Buf, Kind, Mark, MAX_LEN};

    const BYTES: usize = 16;

    /// The longest buffer the theorem covers: 2^62 bytes, past any
    /// address space (a Rust slice is at most `isize::MAX` bytes). The
    /// bound keeps `offset + displacement` inside `i64`.
    pub(crate) const MAX_LEN_PROVED: usize = 1 << 62;

    /// Any buffer the first stage accepts, with its marks. Up to `BYTES`
    /// bytes this is any buffer [`check_bytes`] accepts, since there the
    /// second stage accepts whatever the first does (`rules_pass_certify`);
    /// running both stages here does not fit in memory.
    fn accepted() -> ([u8; BYTES], usize, usize, [Mark; BYTES]) {
        let code: [u8; BYTES] = kani::any();
        let len: usize = kani::any();
        kani::assume(len >= 1 && len <= BYTES);
        let slots: usize = kani::any();
        let mut marks = [Mark::Inside; BYTES];
        let mut insns = [(0, Kind::Plain); BYTES];
        let ok = rules(&code[..len], slots, &mut marks[..len], &mut insns[..len]).is_ok();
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
        match step(code, slots, &mut m, &mut || kani::any()) {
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

    /// The checker's second stage accepts whatever its first stage does.
    #[kani::proof]
    #[kani::unwind(18)]
    fn rules_pass_certify() {
        let code: [u8; BYTES] = kani::any();
        let len: usize = kani::any();
        kani::assume(len >= 1 && len <= BYTES);
        let slots: usize = kani::any();
        let mut marks = [Mark::Inside; BYTES];
        let mut insns = [(0, Kind::Plain); BYTES];
        let (code, marks) = (&code[..len], &mut marks[..len]);
        if rules(code, slots, marks, &mut insns[..len]).is_ok() {
            assert!(is_start(&*marks, 0));
            for q in 0..len {
                assert!(marks[q] == Mark::Inside || certified(code, &*marks, q, slots));
            }
        }
    }

    /// The decoder lemma: whatever `decode` accepts at any offset of a
    /// buffer of any length, the model runs as one harmless instruction of
    /// the same length whose effect is what the returned [`Kind`] says.
    /// This is all the control-flow lemmas are told about the bytes. The
    /// buffer is a [`Sparse`] with one window at the offset, which is all
    /// that `decode` and the model read.
    #[kani::proof]
    fn decode_agrees_with_model() {
        let len: usize = kani::any();
        kani::assume(len >= 1 && len <= MAX_LEN_PROVED);
        let at: usize = kani::any();
        kani::assume(at < len);
        let code = &Sparse::<u8, MAX_LEN>::new(len, at);
        let slots: usize = kani::any();
        let Ok((n, kind)) = decode(code, at, slots) else {
            return;
        };
        assert!(n >= 1 && n <= MAX_LEN && n <= len - at);
        // Only `mov eax, imm32` begins with this byte; `check_bytes`
        // relies on that to recognise `mov eax; ret` as a return.
        assert!(code.item(at) != 0xB8 || kind == Kind::Plain);
        let before = Machine {
            pc: at,
            rsi: kani::any(),
            z: kani::any(),
        };
        let mut m = before;
        let step = step(code, slots, &mut m, &mut || kani::any());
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

    /// The unit-level machine state: the offset of the unit about to run,
    /// the budget, and the zero flag when it is known to describe the
    /// budget.
    #[derive(Clone, Copy)]
    struct Flow {
        n: usize,
        budget: u64,
        z: Option<bool>,
    }

    // ---- The control-flow lemma for buffers of any length ----
    //
    // The step of the induction, at the level of units: for a buffer of
    // ANY length up to `MAX_LEN_PROVED`, whose units, marks and return
    // prefixes are an arbitrary [`Oracle`] (any lengths up to the longest
    // unit, any kinds, any jump targets), one unit from any state that
    // satisfies the invariant, where `certified_unit` holds at the marked
    // offsets the step can depend on, is safe, keeps the invariant and
    // lowers the rank. With the decoder lemmas (any offset of a buffer of
    // any length) this is the step of the induction for real code: the
    // processor model runs each unit as the oracle's `Kind` says.

    // The windows of the oracle, at `pc` and at the jump target, have room
    // for two units of the longest length and one more offset: a unit, the
    // unit after it and the start of the one after that, which is all the
    // step, the invariant and the rank look at.

    /// Which units a case of the step covers, by the kind of the unit at
    /// `pc`. The cases together cover every kind.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Case {
        /// Neither jumps nor spends, or returns.
        Plain,
        Spend,
        Jcc,
        Jmp,
    }

    fn in_case(kind: Kind, case: Case) -> bool {
        match kind {
            Kind::Plain | Kind::Ret => case == Case::Plain,
            Kind::Spend => case == Case::Spend,
            Kind::Jcc(..) => case == Case::Jcc,
            Kind::Jmp(_) => case == Case::Jmp,
        }
    }

    fn unit_of<const W: usize>(o: &Oracle<W>, q: usize) -> Option<(usize, Kind)> {
        if q < o.size() {
            o.get(q).unit
        } else {
            None
        }
    }

    fn marked<const W: usize>(o: &Oracle<W>, q: usize) -> bool {
        q < o.size() && o.get(q).mark != Mark::Inside
    }

    /// One unit at offset `m.n`, as the decoder lemmas describe it.
    fn unit_step<const W: usize>(o: &Oracle<W>, m: &mut Flow) -> Step {
        let n = o.size();
        let Some((len, kind)) = unit_of(o, m.n) else {
            return Step::Bad; // not a unit
        };
        let at = m.n;
        let go = |t: usize| {
            if marked(o, t) {
                Step::Go(t)
            } else {
                Step::Bad // into the middle of a unit, or out of the buffer
            }
        };
        let fall = || {
            if len <= n - at {
                go(at + len)
            } else {
                Step::Bad
            }
        };
        match kind {
            Kind::Plain => {
                if kani::any() {
                    m.z = None;
                }
                fall()
            }
            Kind::Spend => {
                if m.budget == 0 {
                    return Step::Bad; // the budget would wrap
                }
                m.budget -= 1;
                m.z = Some(m.budget == 0);
                fall()
            }
            Kind::Jcc(t, jz) => {
                let taken = match (jz, m.z) {
                    (true, Some(z)) => z,
                    _ => kani::any(),
                };
                if taken {
                    go(t)
                } else {
                    fall()
                }
            }
            Kind::Jmp(t) => go(t),
            Kind::Ret => Step::Return,
        }
    }

    /// The invariant, in units: at a marked offset; and the budget is at
    /// least 1, or a return starts here, or the zero flag says the budget
    /// reached zero and this is a `jz` to a return.
    fn any_invariant<const W: usize>(o: &Oracle<W>, m: &Flow) -> bool {
        let pc = m.n;
        let returns = match unit_of(o, pc) {
            Some((_, Kind::Ret)) => true,
            Some((len, Kind::Plain)) => {
                o.get(pc).prefix
                    && len <= o.size() - pc
                    && matches!(unit_of(o, pc + len), Some((_, Kind::Ret)))
            }
            _ => false,
        };
        marked(o, pc)
            && (m.budget >= 1
                || returns
                || (m.z == Some(true)
                    && matches!(unit_of(o, pc), Some((_, Kind::Jcc(t, true))) if t < o.size() && o.get(t).mark == Mark::Return)))
    }

    /// First part of the rank: the budget, plus one at a guarded offset
    /// (between a spend and its backward jump). The second part is the
    /// offsets left, `len - pc`.
    fn any_rank<const W: usize>(o: &Oracle<W>, m: &Flow) -> u128 {
        m.budget as u128 + (o.get(m.n).mark == Mark::Guarded) as u128
    }

    /// The offset after the unit at `q`, if it is inside the buffer.
    fn after<const W: usize>(o: &Oracle<W>, q: usize) -> Option<usize> {
        match unit_of(o, q) {
            Some((len, _)) if len < o.size() - q => Some(q + len),
            _ => None,
        }
    }

    fn any_length_flow<const W: usize>(longest: usize, case: Case) {
        let n: usize = kani::any();
        kani::assume(n >= 1 && n <= MAX_LEN_PROVED);
        kani::assume(W > 2 * longest);
        let mut o = Oracle::<W>::new(n);
        let mut m = Flow {
            n: kani::any(),
            budget: kani::any(),
            z: kani::any(),
        };
        let pc = m.n;
        kani::assume(pc < n);
        o.open(0, pc);
        // A unit that does not decode, or is too long, is never at a
        // marked offset (`certified_unit`, assumed below, says so); this
        // only settles it before the second window is placed.
        let Some((len, kind)) = o.get(pc).unit else {
            return;
        };
        kani::assume(len >= 1 && len <= longest);
        kani::assume(in_case(kind, case));
        let next = after(&o, pc);
        // The second window: at the jump target, or for a spend at the
        // target of the `jz` after it.
        let far = match (kind, next.map(|q| o.get(q).unit)) {
            (Kind::Jcc(t, _) | Kind::Jmp(t), _)
            | (Kind::Spend, Some(Some((_, Kind::Jcc(t, _))))) => Some(t),
            _ => None,
        };
        if let Some(t) = far {
            if t < n {
                o.open(1, t);
            }
        }

        // The hypotheses: `certified_unit` at the marked offsets the step
        // can depend on, as `certify` establishes at every marked offset.
        o.strict(false);
        let ok = |q: usize| {
            !marked(&o, q)
                || certified_unit(
                    &o,
                    &o,
                    q,
                    |o, q| o.get(q).unit,
                    |o, q| o.get(q).prefix,
                    longest,
                )
        };
        kani::assume(ok(pc));
        if let Some(q) = next {
            kani::assume(ok(q));
        }
        if let Some(t) = far {
            kani::assume(ok(t));
        }
        o.strict(true);
        kani::assume(any_invariant(&o, &m));

        let before = m;
        match unit_step(&o, &mut m) {
            Step::Bad => panic!("unsafe step"),
            Step::Return => {}
            Step::Go(to) => {
                m.n = to;
                assert!(any_invariant(&o, &m));
                let (r0, r1) = (any_rank(&o, &before), any_rank(&o, &m));
                assert!(r1 < r0 || (r1 == r0 && m.n > before.n));
                if case == Case::Jmp {
                    kani::cover!(m.n < before.n, "a backward jump is taken");
                }
                if case == Case::Jcc {
                    kani::cover!(
                        m.budget == 0 && m.n > before.n + 1,
                        "the poll exit is taken"
                    );
                }
            }
        }
    }

    // The control-flow step for x86-64 units (the longest template is 10
    // bytes) and for arm64 units in words (the longest is five), one
    // harness per kind of unit at `pc`.

    #[kani::proof]
    #[kani::unwind(22)]
    #[kani::solver(kissat)]
    fn any_length_flow_x86_plain() {
        any_length_flow::<{ 2 * MAX_LEN + 1 }>(MAX_LEN, Case::Plain);
    }

    #[kani::proof]
    #[kani::unwind(22)]
    #[kani::solver(kissat)]
    fn any_length_flow_x86_spend() {
        any_length_flow::<{ 2 * MAX_LEN + 1 }>(MAX_LEN, Case::Spend);
    }

    #[kani::proof]
    #[kani::unwind(22)]
    #[kani::solver(kissat)]
    fn any_length_flow_x86_jcc() {
        any_length_flow::<{ 2 * MAX_LEN + 1 }>(MAX_LEN, Case::Jcc);
    }

    #[kani::proof]
    #[kani::unwind(22)]
    #[kani::solver(kissat)]
    fn any_length_flow_x86_jmp() {
        any_length_flow::<{ 2 * MAX_LEN + 1 }>(MAX_LEN, Case::Jmp);
    }

    #[kani::proof]
    #[kani::unwind(22)]
    #[kani::solver(kissat)]
    fn any_length_flow_a64_plain() {
        any_length_flow::<11>(5, Case::Plain);
    }

    #[kani::proof]
    #[kani::unwind(22)]
    #[kani::solver(kissat)]
    fn any_length_flow_a64_spend() {
        any_length_flow::<11>(5, Case::Spend);
    }

    #[kani::proof]
    #[kani::unwind(22)]
    #[kani::solver(kissat)]
    fn any_length_flow_a64_jcc() {
        any_length_flow::<11>(5, Case::Jcc);
    }

    #[kani::proof]
    #[kani::unwind(22)]
    #[kani::solver(kissat)]
    fn any_length_flow_a64_jmp() {
        any_length_flow::<11>(5, Case::Jmp);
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

    /// xorshift, so the test is the same on every run.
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
    }

    /// A long random valid program: up to 300 blocks of templates, joined
    /// by forward conditional jumps and polled back-edges.
    fn long_program(rng: &mut Rng, slots: u32) -> Vec<u8> {
        let mut a = Asm::new();
        let nblocks = 1 + rng.below(300) as usize;
        let blocks: Vec<_> = (0..nblocks).map(|_| a.label()).collect();
        let (exit, poll) = (a.label(), a.label());
        let ccs = [Cc::B, Cc::Ae, Cc::E, Cc::Ne, Cc::Be, Cc::A, Cc::P, Cc::Np];
        let ops = [Arith::Add, Arith::Sub, Arith::Mul, Arith::Div];
        for b in 0..nblocks {
            a.bind(blocks[b]);
            for _ in 0..rng.below(8) {
                match rng.below(8) {
                    0 => a.load0(rng.below(slots as u64) as u32),
                    1 => a.load1(rng.below(slots as u64) as u32),
                    2 => a.store0(rng.below(slots as u64) as u32),
                    3 => a.arith(ops[rng.below(4) as usize]),
                    4 => a.const0(rng.below(100) as f64),
                    5 => a.const1(rng.below(100) as f64),
                    6 => a.cmp_entry(rng.below(4) as u32),
                    _ => a.cmp01(),
                }
            }
            if rng.below(2) == 0 {
                let to = if b + 1 < nblocks && rng.below(3) != 0 {
                    blocks[b + 1 + rng.below((nblocks - b - 1) as u64) as usize]
                } else {
                    exit
                };
                a.jcc(ccs[rng.below(8) as usize], to);
            }
            if rng.below(3) == 0 {
                a.spend();
                a.jcc(Cc::E, poll);
                a.jmp(blocks[rng.below(b as u64 + 1) as usize]);
            }
        }
        a.bind(exit);
        a.ret_imm(1);
        a.bind(poll);
        a.ret_imm(0);
        a.finish().unwrap()
    }

    /// Run the proofs' model from offset 0, choosing float outcomes at
    /// random, and check at every step what the induction says: no bad
    /// step, the invariant holds, the rank goes down, and the run returns
    /// within `(budget + 2) * len` steps.
    fn run_model(code: &[u8], marks: &[Mark], slots: usize, budget: u64, rng: &mut Rng) {
        use model::{invariant, rank, step, Machine, Step};
        let mut m = Machine {
            pc: 0,
            rsi: budget,
            z: None,
        };
        let limit = (budget as usize + 2) * code.len();
        for _ in 0..=limit {
            assert!(invariant(code, marks, &m), "invariant broken at {m:?}");
            let before = m;
            match step(code, slots, &mut m, &mut || rng.next() & 1 == 0) {
                model::Step::Bad => panic!("bad step at {before:?}"),
                Step::Return => return,
                Step::Go(pc) => m.pc = pc,
            }
            let (r0, r1) = (rank(code, &before), rank(code, &m));
            assert!(
                r1 < r0 || (r1 == r0 && m.pc > before.pc),
                "rank at {before:?}"
            );
        }
        panic!("did not return within {limit} steps");
    }

    /// Cross-check of the proofs on long buffers: long random programs and
    /// their mutants. For each, the checker's second stage agrees with its
    /// first, and every accepted buffer runs safely on the proofs' model.
    #[test]
    fn long_random_code_is_safe_on_the_model() {
        let mut rng = Rng(0x2545_F491_4F6C_DD1D);
        let (mut accepted, mut mutants, mut longest) = (0, 0, 0);
        for round in 0..2000 {
            let slots = 1 + rng.below(8) as usize;
            let mut code = long_program(&mut rng, slots as u32);
            // Most rounds also flip a few bytes.
            if round % 4 != 0 {
                for _ in 0..1 + rng.below(2) {
                    let i = rng.below(code.len() as u64) as usize;
                    code[i] = rng.next() as u8;
                }
            }
            let mut marks = vec![Mark::Inside; code.len()];
            let mut insns = vec![(0, Kind::Plain); code.len()];
            let first = rules(&code, slots, &mut marks, &mut insns).is_ok();
            let both = certify(&marks, 1, |q| certified(&code[..], &marks[..], q, slots)).is_ok();
            assert!(!first || both, "certify rejects what the rules accept");
            assert_eq!(check(&code, slots).is_ok(), first);
            if !first {
                continue;
            }
            accepted += 1;
            mutants += (round % 4 != 0) as u32;
            longest = longest.max(code.len());
            for _ in 0..3 {
                let budget = 1 + rng.below(20);
                run_model(&code, &marks, slots, budget, &mut rng);
            }
        }
        assert!(accepted >= 500 && mutants >= 100 && longest >= 4000);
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
