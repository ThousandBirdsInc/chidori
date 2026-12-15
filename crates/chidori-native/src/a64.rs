//! The same templates for arm64 (A64): a safe emitter and its checker.
//!
//! Calling convention of emitted code (AAPCS64): `x0` = register window
//! (`*mut f64`), `x1` = back-edge poll budget, `w2` = entry selector;
//! result in `w0`. Scratch: `x9`, `d0`, `d1` and flags, all caller-saved.
//!
//! Every A64 instruction is one 4-byte word, so decoding cannot lose
//! alignment. Two templates span several words and are checked as one
//! unit, because splitting them would be unsafe or undefined:
//!
//! - a constant: `movz x9` + three `movk x9` + `fmov d0|d1, x9`. `x9` is
//!   written only here, so a `fmov` never reads a stale value.
//! - a return: `movz w0` + `movk w0` + `ret`. Writing `w0` destroys the
//!   window pointer, so nothing may run between that write and the `ret`.
//!
//! Jumps may land only on the first word of a unit.

use crate::asm::{Arith, Cc, Label};
use crate::check::{control_flow, CheckError, Kind, Mark};

const LDR_D0: u32 = 0xFD40_0000; // ldr d0, [x0, #imm12*8]
const LDR_D1: u32 = 0xFD40_0001;
const STR_D0: u32 = 0xFD00_0000; // str d0, [x0, #imm12*8]
const IMM12_MASK: u32 = 0xFFF << 10;
const FADD: u32 = 0x1E61_2800; // d0 = d0 <op> d1
const FSUB: u32 = 0x1E61_3800;
const FMUL: u32 = 0x1E61_0800;
const FDIV: u32 = 0x1E61_1800;
const MOVZ_X9: u32 = 0xD280_0009; // | hw << 21 | imm16 << 5
const MOVK_X9: u32 = 0xF280_0009;
const IMM16_MASK: u32 = 0xFFFF << 5;
const FMOV_D0_X9: u32 = 0x9E67_0120;
const FMOV_D1_X9: u32 = 0x9E67_0121;
const FCMP_01: u32 = 0x1E61_2000; // fcmp d0, d1
const FCMP_10: u32 = 0x1E60_2020; // fcmp d1, d0
const B_COND: u32 = 0x5400_0000; // | imm19 << 5 | cond
const B: u32 = 0x1400_0000; // | imm26
const SUBS_X1_1: u32 = 0xF100_0421; // subs x1, x1, #1
const CMP_W2: u32 = 0x7100_005F; // cmp w2, #imm12
const MOVZ_W0: u32 = 0x5280_0000; // | imm16 << 5
const MOVK_W0_16: u32 = 0x72A0_0000;
const RET: u32 = 0xD65F_03C0;

// Condition codes after `fcmp a, b`: equal sets Z and C, less sets N,
// greater sets C, unordered sets C and V.
const EQ: u32 = 0x0;
const NE: u32 = 0x1;
const VS: u32 = 0x6; // unordered
const VC: u32 = 0x7;
const GE: u32 = 0xA; // greater or equal, ordered
const LT: u32 = 0xB; // less, or unordered
const GT: u32 = 0xC; // greater, ordered
const LE: u32 = 0xD; // less or equal, or unordered

#[derive(Clone, Copy, Debug)]
enum Fix {
    Cond,
    Uncond,
}

/// Emitter with the same methods, and the same meaning for every
/// condition code, as the x86-64 [`crate::asm::Asm`].
#[derive(Default, Debug)]
pub struct Asm {
    words: Vec<u32>,
    labels: Vec<Option<u32>>,
    fixups: Vec<(usize, Label, Fix)>,
    /// The flags were last set by an integer template (`spend`,
    /// `cmp_entry`), not by a float compare.
    int_flags: bool,
    /// A slot, selector or jump did not fit its field.
    overflow: bool,
}

impl Asm {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn label(&mut self) -> Label {
        self.labels.push(None);
        Label(self.labels.len() as u32 - 1)
    }

    pub fn bind(&mut self, l: Label) {
        self.labels[l.0 as usize] = Some(self.words.len() as u32);
    }

    fn slot(&mut self, base: u32, slot: u32) {
        self.overflow |= slot > 0xFFF;
        self.words.push(base | (slot & 0xFFF) << 10);
    }

    /// `ldr d0, [x0, #slot*8]`
    pub fn load0(&mut self, slot: u32) {
        self.slot(LDR_D0, slot);
    }

    /// `ldr d1, [x0, #slot*8]`
    pub fn load1(&mut self, slot: u32) {
        self.slot(LDR_D1, slot);
    }

    /// `str d0, [x0, #slot*8]`
    pub fn store0(&mut self, slot: u32) {
        self.slot(STR_D0, slot);
    }

    /// `d0 = d0 <op> d1`
    pub fn arith(&mut self, op: Arith) {
        self.words.push(match op {
            Arith::Add => FADD,
            Arith::Sub => FSUB,
            Arith::Mul => FMUL,
            Arith::Div => FDIV,
        });
    }

    fn constant(&mut self, k: f64, fmov: u32) {
        let bits = k.to_bits();
        for hw in 0..4u32 {
            let imm = (bits >> (16 * hw)) as u32 & 0xFFFF;
            let base = if hw == 0 { MOVZ_X9 } else { MOVK_X9 };
            self.words.push(base | hw << 21 | imm << 5);
        }
        self.words.push(fmov);
    }

    /// `d0 = k`
    pub fn const0(&mut self, k: f64) {
        self.constant(k, FMOV_D0_X9);
    }

    /// `d1 = k`
    pub fn const1(&mut self, k: f64) {
        self.constant(k, FMOV_D1_X9);
    }

    /// `fcmp d0, d1`
    pub fn cmp01(&mut self) {
        self.words.push(FCMP_01);
        self.int_flags = false;
    }

    /// `fcmp d1, d0`
    pub fn cmp10(&mut self) {
        self.words.push(FCMP_10);
        self.int_flags = false;
    }

    fn b_cond(&mut self, cond: u32, l: Label) {
        self.fixups.push((self.words.len(), l, Fix::Cond));
        self.words.push(B_COND | cond);
    }

    /// Conditional jump with the x86 meaning of `cc`: after a float
    /// compare, `E` is "equal or unordered" and `Ne` is "ordered and not
    /// equal", which take two branches each here.
    pub fn jcc(&mut self, cc: Cc, l: Label) {
        if self.int_flags {
            // After `spend` / `cmp_entry` only equality is meaningful.
            match cc {
                Cc::E => self.b_cond(EQ, l),
                Cc::Ne => self.b_cond(NE, l),
                _ => self.overflow = true,
            }
            return;
        }
        match cc {
            Cc::B => self.b_cond(LT, l),
            Cc::Ae => self.b_cond(GE, l),
            Cc::Be => self.b_cond(LE, l),
            Cc::A => self.b_cond(GT, l),
            Cc::P => self.b_cond(VS, l),
            Cc::Np => self.b_cond(VC, l),
            Cc::E => {
                self.b_cond(EQ, l);
                self.b_cond(VS, l);
            }
            Cc::Ne => {
                // b.vs over the next word; b.ne l
                self.words.push(B_COND | 2 << 5 | VS);
                self.b_cond(NE, l);
            }
        }
    }

    /// `b l`
    pub fn jmp(&mut self, l: Label) {
        self.fixups.push((self.words.len(), l, Fix::Uncond));
        self.words.push(B);
    }

    /// `subs x1, x1, #1` — spend one unit of poll budget.
    pub fn spend(&mut self) {
        self.words.push(SUBS_X1_1);
        self.int_flags = true;
    }

    /// `movz w0, #lo; movk w0, #hi, lsl #16; ret`
    pub fn ret_imm(&mut self, v: u32) {
        self.words.push(MOVZ_W0 | (v & 0xFFFF) << 5);
        self.words.push(MOVK_W0_16 | (v >> 16) << 5);
        self.words.push(RET);
    }

    /// `cmp w2, #v` — entry selector test (`v` below 4096).
    pub fn cmp_entry(&mut self, v: u32) {
        self.overflow |= v > 0xFFF;
        self.words.push(CMP_W2 | (v & 0xFFF) << 10);
        self.int_flags = true;
    }

    /// Resolve labels. `None` if a used label was never bound or a value
    /// did not fit its field.
    pub fn finish(mut self) -> Option<Vec<u8>> {
        if self.overflow {
            return None;
        }
        for &(at, l, fix) in &self.fixups {
            let rel = self.labels[l.0 as usize]? as i64 - at as i64;
            let (bits, shift) = match fix {
                Fix::Cond => (19, 5),
                Fix::Uncond => (26, 0),
            };
            if rel < -(1 << (bits - 1)) || rel >= 1 << (bits - 1) {
                return None;
            }
            self.words[at] |= (rel as u32 & ((1 << bits) - 1)) << shift;
        }
        Some(self.words.iter().flat_map(|w| w.to_le_bytes()).collect())
    }
}

fn sign_extend(v: u32, bits: u32) -> i64 {
    ((v as i64) << (64 - bits)) >> (64 - bits)
}

/// Decode the unit starting at word `i`: its length in words and kind.
fn decode(words: &[u32], i: usize, slots: usize) -> Result<(usize, Kind), CheckError> {
    let at = i * 4;
    let unknown = CheckError::UnknownInstruction(at);
    let w = words[i];
    let target = |rel: i64| usize::try_from(i as i64 + rel).map_err(|_| CheckError::JumpTarget(at));
    let next = |n: usize| words.get(i + n).copied().ok_or(unknown);

    let mem = w & !IMM12_MASK;
    if mem == LDR_D0 || mem == LDR_D1 || mem == STR_D0 {
        if ((w & IMM12_MASK) >> 10) as usize >= slots {
            return Err(CheckError::WindowAccess(at));
        }
        return Ok((1, Kind::Plain));
    }
    if matches!(w, FADD | FSUB | FMUL | FDIV | FCMP_01 | FCMP_10) {
        return Ok((1, Kind::Plain));
    }
    if w == SUBS_X1_1 {
        return Ok((1, Kind::Spend));
    }
    if w & !IMM12_MASK == CMP_W2 {
        return Ok((1, Kind::Plain));
    }
    // movz x9, #a ; movk x9 at shifts 16, 32, 48 ; fmov d0|d1, x9
    if w & !IMM16_MASK == MOVZ_X9 {
        for hw in 1..4u32 {
            if next(hw as usize)? & !IMM16_MASK != MOVK_X9 | hw << 21 {
                return Err(unknown);
            }
        }
        if !matches!(next(4)?, FMOV_D0_X9 | FMOV_D1_X9) {
            return Err(unknown);
        }
        return Ok((5, Kind::Plain));
    }
    // movz w0, #lo ; movk w0, #hi, lsl #16 ; ret
    if w & !IMM16_MASK == MOVZ_W0 {
        if next(1)? & !IMM16_MASK != MOVK_W0_16 || next(2)? != RET {
            return Err(unknown);
        }
        return Ok((3, Kind::Ret));
    }
    if w & 0xFF00_0010 == B_COND {
        let cond = w & 0xF;
        if !matches!(cond, EQ | NE | VS | VC | GE | LT | GT | LE) {
            return Err(unknown);
        }
        let t = target(sign_extend((w >> 5) & 0x7FFFF, 19))?;
        return Ok((1, Kind::Jcc(t, cond == EQ)));
    }
    if w & 0xFC00_0000 == B {
        return Ok((1, Kind::Jmp(target(sign_extend(w & 0x03FF_FFFF, 26))?)));
    }
    Err(unknown)
}

/// Accept arm64 `code` for a window of `slots` f64 registers, or say why
/// not. The rules are those of the x86-64 [`crate::check::check`].
pub fn check(code: &[u8], slots: usize) -> Result<(), CheckError> {
    if !code.len().is_multiple_of(4) {
        return Err(CheckError::UnknownInstruction(code.len() & !3));
    }
    let words: Vec<u32> = code
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    let mut marks = vec![Mark::Inside; words.len()];
    let mut units = vec![(0, Kind::Plain); words.len()];
    check_words(&words, slots, &mut marks, &mut units)
}

/// The checker proper, on whole words. `marks` (all [`Mark::Inside`] on
/// entry) and `units` are scratch space as long as `words`; it allocates
/// nothing, which is what lets the model checker in `proofs` cover it
/// exhaustively.
fn check_words(
    words: &[u32],
    slots: usize,
    marks: &mut [Mark],
    units: &mut [(usize, Kind)],
) -> Result<(), CheckError> {
    if words.is_empty() {
        return Err(CheckError::Empty);
    }
    let mut count = 0;
    let mut i = 0;
    while i < words.len() {
        let (len, kind) = decode(words, i, slots)?;
        marks[i] = if kind == Kind::Ret {
            Mark::Return
        } else {
            Mark::Start
        };
        units[count] = (i, kind);
        count += 1;
        i += len;
    }
    control_flow(&units[..count], marks, 4)
}

/// Machine-checked proofs of [`check_words`], run with
/// `cargo kani -p chidori-native`. They follow `check::proofs`, which
/// explains the method; only the differences are described here.
///
/// A step is one unit (at most five words) of a separate model of the
/// processor (its own decoder, below). On top of the x86-64 properties,
/// *safety* here includes: the window pointer is not used after it was
/// overwritten, the constant register is not read before it was written,
/// and `ret` runs only after the whole result was written. The invariant
/// adds that at a unit start the window pointer is intact and the
/// constant register is stale. Every taken branch lands on a unit start.
///
/// - `unit_keeps_invariant_and_lowers_rank`: the whole checker, end to
///   end, on EVERY sequence of up to `WORDS` words, for every window size
///   (any `usize`), budget value (any `u64`) and branch outcome. It also
///   shows the checker cannot panic on any such sequence.
/// - `decode_agrees_with_model`: `decode` alone, at every word of every
///   sequence of up to 16 words. With the shared
///   `control_flow_keeps_invariant_and_lowers_rank` in `check::proofs`
///   this is a second route to the same result, split at the decoder as
///   explained there.
/// - `accepted_code_is_safe`: an older, independent cross-check that does
///   unroll: whole executions from word 0, for up to `RUN_WORDS` words, a
///   window of up to 3 slots and a budget up to `RUN_BUDGET`.
///
/// Bounds as verified (Kani 0.68, CBMC 6.11; solver time on four shared
/// cores): `WORDS` = 16, 7 to 10 minutes and 6 GB; the decoder lemma,
/// 10 seconds; `RUN_WORDS` = 7 with `RUN_BUDGET` = 2, which has room for
/// a polled loop, about 6 minutes and 6.5 GB.
///
/// Not covered: sequences beyond these bounds; that the words mean what
/// the model says (see `tests/a64.rs`); the loader. Float values are not
/// modelled: a conditional branch on float flags may go either way.
#[cfg(kani)]
mod proofs {
    use super::{check_words, decode, Kind, Mark};

    const WORDS: usize = 16;
    const RUN_WORDS: usize = 7;
    const RUN_BUDGET: u64 = 2;

    #[derive(Clone, Copy)]
    struct Machine {
        pc: usize,
        x1: u64,
        /// Z flag when the flags came from `subs x1`; `None`: unknown.
        z: Option<bool>,
        /// Writes to `w0` so far: 0 (it is the window pointer), 1 (`movz`
        /// done), 2 (`movk` done: the whole result is written).
        w0: u8,
        /// `x9` was written since the last `fmov` read it.
        x9_fresh: bool,
    }

    enum Step {
        /// Fall through to the next word.
        Next,
        /// A taken branch to this word.
        Jump(usize),
        Return,
        /// Something the proof must rule out.
        Bad,
    }

    fn sext(v: u32, bits: u32) -> i64 {
        ((v as i64) << (64 - bits)) >> (64 - bits)
    }

    /// One word of the processor, as far as safety depends on it.
    fn step(words: &[u32], slots: usize, m: &mut Machine) -> Step {
        if m.pc >= words.len() {
            return Step::Bad; // ran off the buffer
        }
        let i = words[m.pc];
        let (rd, rn, rm) = (i & 31, (i >> 5) & 31, (i >> 16) & 31);
        if i & 0xFFC0_0000 == 0xFD40_0000 || i & 0xFFC0_0000 == 0xFD00_0000 {
            // ldr / str Dt, [Xn, #imm12*8]
            let slot = ((i >> 10) & 0xFFF) as u64;
            if rn != 0 || rd > 1 || m.w0 != 0 || slot >= slots as u64 {
                return Step::Bad;
            }
        } else if i & 0xFFE0_0C00 == 0x1E60_0800 && (i >> 12) & 0xF <= 3 {
            // fmul / fdiv / fadd / fsub Dd, Dn, Dm
            if rd > 1 || rn > 1 || rm > 1 {
                return Step::Bad;
            }
        } else if i & 0xFFE0_FC1F == 0x1E60_2000 {
            // fcmp Dn, Dm
            if rn > 1 || rm > 1 {
                return Step::Bad;
            }
            m.z = None;
        } else if i & 0xFF80_0000 == 0xD280_0000 {
            // movz Xd, #imm16, lsl #(16*hw): defines all of Xd
            if rd != 9 {
                return Step::Bad;
            }
            m.x9_fresh = true;
        } else if i & 0xFF80_0000 == 0xF280_0000 {
            // movk Xd, #imm16, lsl #(16*hw): keeps the rest of Xd
            if rd != 9 || !m.x9_fresh {
                return Step::Bad;
            }
        } else if i & 0xFFFF_FC00 == 0x9E67_0000 {
            // fmov Dd, Xn
            if rn != 9 || rd > 1 || !m.x9_fresh {
                return Step::Bad;
            }
            m.x9_fresh = false;
        } else if i == 0xF100_0421 {
            // subs x1, x1, #1
            if m.x1 == 0 {
                return Step::Bad; // the budget would wrap
            }
            m.x1 -= 1;
            m.z = Some(m.x1 == 0);
        } else if i & 0xFFC0_03FF == 0x7100_005F {
            // cmp w2, #imm12
            m.z = None;
        } else if i & 0xFFE0_001F == 0x5280_0000 {
            // movz w0, #imm16: the window pointer is gone
            m.w0 = 1;
        } else if i & 0xFFE0_001F == 0x72A0_0000 {
            // movk w0, #imm16, lsl #16: keeps the low half, which must
            // not still be part of the window pointer
            if m.w0 == 0 {
                return Step::Bad;
            }
            m.w0 = 2;
        } else if i == 0xD65F_03C0 {
            // ret: must not hand any of the window pointer back
            return if m.w0 == 2 { Step::Return } else { Step::Bad };
        } else if i & 0xFF00_0010 == 0x5400_0000 {
            // b.cond, any condition
            let taken = match (i & 0xF, m.z) {
                (0, Some(z)) => z,
                (1, Some(z)) => !z,
                _ => kani::any(),
            };
            if taken {
                let t = m.pc as i64 + sext((i >> 5) & 0x7FFFF, 19);
                return if t < 0 {
                    Step::Bad
                } else {
                    Step::Jump(t as usize)
                };
            }
        } else if i & 0xFC00_0000 == 0x1400_0000 {
            let t = m.pc as i64 + sext(i & 0x03FF_FFFF, 26);
            return if t < 0 {
                Step::Bad
            } else {
                Step::Jump(t as usize)
            };
        } else {
            return Step::Bad; // not a template
        }
        Step::Next
    }

    fn is_start(marks: &[Mark], at: usize) -> bool {
        at < marks.len() && marks[at] != Mark::Inside
    }

    fn invariant(words: &[u32], marks: &[Mark], m: &Machine) -> bool {
        is_start(marks, m.pc)
            && m.w0 == 0
            && !m.x9_fresh
            && (m.x1 >= 1
                // a return unit begins with `movz w0`
                || words[m.pc] & 0xFFE0_001F == 0x5280_0000
                || (m.z == Some(true)
                    && m.pc >= 1
                    && is_start(marks, m.pc - 1)
                    && words[m.pc - 1] == 0xF100_0421))
    }

    /// A `b` at word `at` that does not go forward.
    fn back_b(words: &[u32], at: usize) -> bool {
        at < words.len()
            && words[at] & 0xFC00_0000 == 0x1400_0000
            && sext(words[at] & 0x03FF_FFFF, 26) <= 0
    }

    /// First part of the rank: the budget, plus one between a spend and
    /// its backward jump (on the `b.eq` or on the `b`).
    fn rank(words: &[u32], m: &Machine) -> u128 {
        let pending = back_b(words, m.pc) || back_b(words, m.pc + 1);
        m.x1 as u128 + pending as u128
    }

    /// Any accepted buffer, with the checker's marks.
    fn accepted() -> ([u32; WORDS], usize, usize, [Mark; WORDS]) {
        let words: [u32; WORDS] = kani::any();
        let len: usize = kani::any();
        kani::assume(len >= 1 && len <= WORDS);
        let slots: usize = kani::any();
        let mut marks = [Mark::Inside; WORDS];
        let mut units = [(0, Kind::Plain); WORDS];
        let ok = check_words(&words[..len], slots, &mut marks[..len], &mut units[..len]).is_ok();
        kani::assume(ok);
        (words, len, slots, marks)
    }

    #[kani::proof]
    #[kani::unwind(18)]
    fn unit_keeps_invariant_and_lowers_rank() {
        let (words, len, slots, marks) = accepted();
        let (words, marks) = (&words[..len], &marks[..len]);
        // Entry is at word 0 with a budget of at least 1, the window
        // pointer intact and the constant register stale, which satisfies
        // the invariant because word 0 is a unit start.
        assert!(is_start(marks, 0));
        let mut m = Machine {
            pc: kani::any(),
            x1: kani::any(),
            z: kani::any(),
            w0: kani::any(),
            x9_fresh: kani::any(),
        };
        kani::assume(invariant(words, marks, &m));
        let before = m;
        // The longest unit is five words.
        let mut arrived = false;
        for _ in 0..5 {
            match step(words, slots, &mut m) {
                Step::Bad => panic!("unsafe step"),
                Step::Return => return,
                Step::Jump(t) => {
                    assert!(is_start(marks, t));
                    m.pc = t;
                }
                Step::Next => m.pc += 1,
            }
            if is_start(marks, m.pc) {
                arrived = true;
                break;
            }
        }
        assert!(arrived);
        assert!(invariant(words, marks, &m));
        let (r0, r1) = (rank(words, &before), rank(words, &m));
        assert!(r1 < r0 || (r1 == r0 && m.pc > before.pc));
        // The proof is not vacuous: accepted buffers do loop, and do
        // reach the poll exit at zero budget.
        kani::cover!(m.pc < before.pc, "a backward jump is taken");
        kani::cover!(m.x1 == 0 && m.pc > before.pc + 1, "the poll exit is taken");
    }

    /// The decoder lemma: whatever `decode` accepts at any word of any
    /// buffer up to `DECODE_WORDS` long, the model runs as one harmless
    /// unit of the same length whose effect is what the returned [`Kind`]
    /// says, and which leaves the window pointer intact and the constant
    /// register stale. This is all `control_flow` is told about the words
    /// (see `control_flow_keeps_invariant_and_lowers_rank` in
    /// `check::proofs`).
    #[kani::proof]
    #[kani::unwind(6)]
    fn decode_agrees_with_model() {
        const DECODE_WORDS: usize = 16;
        let words: [u32; DECODE_WORDS] = kani::any();
        let len: usize = kani::any();
        kani::assume(len >= 1 && len <= DECODE_WORDS);
        let words = &words[..len];
        let at: usize = kani::any();
        kani::assume(at < len);
        let slots: usize = kani::any();
        let Ok((n, kind)) = decode(words, at, slots) else {
            return;
        };
        assert!(n >= 1 && n <= 5 && at + n <= len);
        let before = Machine {
            pc: at,
            x1: kani::any(),
            z: kani::any(),
            w0: 0,
            x9_fresh: false,
        };
        let mut m = before;
        // All words but the last fall through and leave budget and flags.
        for _ in 1..n {
            assert!(matches!(step(words, slots, &mut m), Step::Next));
            m.pc += 1;
            assert!(m.x1 == before.x1 && m.z == before.z);
        }
        let step = step(words, slots, &mut m);
        let same = m.x1 == before.x1 && m.z == before.z;
        let intact = m.pc + 1 == at + n && m.w0 == 0 && !m.x9_fresh;
        match kind {
            Kind::Plain => {
                assert!(matches!(step, Step::Next) && intact);
                assert!(m.x1 == before.x1 && (m.z == before.z || m.z.is_none()));
            }
            Kind::Spend if before.x1 == 0 => {
                assert!(matches!(step, Step::Bad));
            }
            Kind::Spend => {
                assert!(matches!(step, Step::Next) && intact);
                assert!(m.x1 == before.x1 - 1 && m.z == Some(m.x1 == 0));
            }
            Kind::Jcc(t, eq) => {
                assert!(same && intact);
                let taken = match step {
                    Step::Jump(pc) => {
                        assert!(pc == t);
                        true
                    }
                    Step::Next => false,
                    _ => panic!("unsafe jump"),
                };
                if let (true, Some(z)) = (eq, before.z) {
                    assert!(taken == z);
                }
            }
            Kind::Jmp(t) => {
                assert!(same && intact && matches!(step, Step::Jump(pc) if pc == t));
            }
            Kind::Ret => {
                assert!(matches!(step, Step::Return));
            }
        }
    }

    /// Run whole executions from word 0; `false` on any violation,
    /// including more than `RUN_WORDS * (RUN_BUDGET + 1)` words run.
    fn safe(words: &[u32], slots: usize, x1: u64) -> bool {
        let mut m = Machine {
            pc: 0,
            x1,
            z: None,
            w0: 0,
            x9_fresh: false,
        };
        for _ in 0..RUN_WORDS * (RUN_BUDGET as usize + 1) {
            match step(words, slots, &mut m) {
                Step::Bad => return false,
                Step::Return => return true,
                Step::Jump(t) => m.pc = t,
                Step::Next => m.pc += 1,
            }
        }
        false // did not return in the bound
    }

    #[kani::proof]
    #[kani::unwind(23)]
    fn accepted_code_is_safe() {
        let words: [u32; RUN_WORDS] = kani::any();
        let len: usize = kani::any();
        kani::assume(len >= 1 && len <= RUN_WORDS);
        let slots: usize = kani::any();
        kani::assume(slots <= 3);
        let budget: u64 = kani::any();
        kani::assume(budget >= 1 && budget <= RUN_BUDGET);
        let mut marks = [Mark::Inside; RUN_WORDS];
        let mut units = [(0, Kind::Plain); RUN_WORDS];
        let words = &words[..len];
        if check_words(words, slots, &mut marks[..len], &mut units[..len]).is_ok() {
            assert!(safe(words, slots, budget));
        }
    }
}
