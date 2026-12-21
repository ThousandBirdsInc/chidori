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
use crate::check::{certified_unit, certify, control_flow, Buf, CheckError, Kind, Mark};
use crate::store::{Slots, Store};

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

#[derive(Clone, Copy, Debug, Default)]
enum Fix {
    #[default]
    Cond,
    Uncond,
}

/// Emitter with the same methods, and the same meaning for every
/// condition code, as the x86-64 [`crate::asm::Asm`].
#[derive(Default, Debug)]
pub struct Asm {
    /// Each word without its operand field (the part labels patch).
    words: Store<u32>,
    /// Each word's operand field (a register slot or a constant's 16
    /// bits), and the mask of the bits it may occupy; `(0, 0)` for
    /// words with none. The word is `words[i] | field`. Kept apart so
    /// that the bytes outside a field are plain constants to the model
    /// checker in `crate::tier`'s proofs when the field is symbolic.
    fields: Store<(u32, u32)>,
    labels: Store<Option<u32>>,
    fixups: Store<(usize, Label, Fix)>,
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
        self.labels
            .set_at(l.0 as usize, Some(self.words.len() as u32));
    }

    /// Byte offset `l` is bound to, if it is bound.
    pub fn offset(&self, l: Label) -> Option<usize> {
        self.labels.at(l.0 as usize).map(|o| o as usize * 4)
    }

    /// Append a word with no operand field.
    fn word(&mut self, w: u32) {
        self.words.push(w);
        self.fields.push((0, 0));
    }

    /// Append `base | field`, with `field` confined to `mask`.
    fn word_with(&mut self, base: u32, field: u32, mask: u32) {
        self.words.push(base);
        self.fields.push((field & mask, mask));
    }

    fn slot(&mut self, base: u32, slot: u32) {
        self.overflow |= slot > 0xFFF;
        self.word_with(base, (slot & 0xFFF) << 10, 0xFFF << 10);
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
        self.word(match op {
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
            self.word_with(base | hw << 21, imm << 5, 0xFFFF << 5);
        }
        self.word(fmov);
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
        self.word(FCMP_01);
        self.int_flags = false;
    }

    /// `fcmp d1, d0`
    pub fn cmp10(&mut self) {
        self.word(FCMP_10);
        self.int_flags = false;
    }

    fn b_cond(&mut self, cond: u32, l: Label) {
        self.fixups.push((self.words.len(), l, Fix::Cond));
        self.word(B_COND | cond);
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
                self.word(B_COND | 2 << 5 | VS);
                self.b_cond(NE, l);
            }
        }
    }

    /// `b l`
    pub fn jmp(&mut self, l: Label) {
        self.fixups.push((self.words.len(), l, Fix::Uncond));
        self.word(B);
    }

    /// `subs x1, x1, #1` — spend one unit of poll budget.
    pub fn spend(&mut self) {
        self.word(SUBS_X1_1);
        self.int_flags = true;
    }

    /// `movz w0, #lo; movk w0, #hi, lsl #16; ret`
    pub fn ret_imm(&mut self, v: u32) {
        self.word(MOVZ_W0 | (v & 0xFFFF) << 5);
        self.word(MOVK_W0_16 | (v >> 16) << 5);
        self.word(RET);
    }

    /// `cmp w2, #v` — entry selector test (`v` below 4096).
    pub fn cmp_entry(&mut self, v: u32) {
        self.overflow |= v > 0xFFF;
        self.word(CMP_W2 | (v & 0xFFF) << 10);
        self.int_flags = true;
    }

    /// Resolve labels. `None` if a used label was never bound or a value
    /// did not fit its field.
    pub fn finish(mut self) -> Option<Store<u8>> {
        self.link().then(|| self.into_code())
    }

    /// Resolve labels in place; `false` if a used label was never bound
    /// or a value did not fit its field. (See `crate::asm::Asm::link`.)
    pub fn link(&mut self) -> bool {
        // An operand that did not fit fails the link, but only after the
        // jumps are patched: whether a symbolic operand fits must not
        // change the bytes the model checker sees (`crate::tier`).
        let fits = !self.overflow;
        for k in 0..self.fixups.len() {
            let (at, l, fix) = self.fixups.at(k);
            let Some(target) = self.labels.at(l.0 as usize) else {
                return false;
            };
            let rel = target as i64 - at as i64;
            let (bits, shift) = match fix {
                Fix::Cond => (19, 5),
                Fix::Uncond => (26, 0),
            };
            if rel < -(1 << (bits - 1)) || rel >= 1 << (bits - 1) {
                return false;
            }
            let w = self.words.at(at) | (rel as u32 & ((1 << bits) - 1)) << shift;
            self.words.set_at(at, w);
        }
        fits
    }

    /// The code as bytes, after [`Asm::link`].
    pub fn into_code(self) -> Store<u8> {
        let mut out = Store::new();
        for k in 0..self.words.len() {
            let (w, (f, m)) = (self.words.at(k), self.fields.at(k));
            for i in 0..4 {
                // `f & m == f`: masking again changes nothing, but tells
                // the model checker which bytes `f` cannot touch.
                out.push((w >> (8 * i)) as u8 | (f >> (8 * i)) as u8 & (m >> (8 * i)) as u8);
            }
        }
        out
    }
}

fn sign_extend(v: u32, bits: u32) -> i64 {
    ((v as i64) << (64 - bits)) >> (64 - bits)
}

/// Decode the unit starting at word `i`: its length in words and kind.
fn decode<B: Buf<u32> + ?Sized>(
    words: &B,
    i: usize,
    slots: usize,
) -> Result<(usize, Kind), CheckError> {
    let at = i * 4;
    let unknown = CheckError::UnknownInstruction(at);
    let w = words.item(i);
    let target = |rel: i64| usize::try_from(i as i64 + rel).map_err(|_| CheckError::JumpTarget(at));
    let next = |n: usize| {
        if n < words.size() - i {
            Ok(words.item(i + n))
        } else {
            Err(unknown)
        }
    };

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
/// exhaustively. Two stages, as in [`crate::check::check_bytes`].
fn check_words(
    words: &[u32],
    slots: usize,
    marks: &mut [Mark],
    units: &mut [(usize, Kind)],
) -> Result<(), CheckError> {
    rules(words, slots, marks, units)?;
    certify(marks, 4, |q| certified(words, &*marks, q, slots))
}

/// [`certified_unit`] for arm64: a return is one unit, so no unit is the
/// first half of one; the longest unit is five words.
fn certified<C: Buf<u32> + ?Sized, M: Buf<Mark> + ?Sized>(
    words: &C,
    marks: &M,
    q: usize,
    slots: usize,
) -> bool {
    certified_unit(
        words,
        marks,
        q,
        |c, i| decode(c, i, slots).ok(),
        |_, _| false,
        5,
    )
}

/// The first stage: decode linearly from word 0, mark the unit starts and
/// returns, and apply [`control_flow`].
fn rules(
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

/// A model of the processor for the arm64 templates, written apart from
/// [`decode`]: what the proofs check the checker against, and what the
/// randomized test runs. One step is one word. `choose` stands for what
/// the model does not track (the outcome of a float comparison).
#[cfg(any(test, kani))]
pub(crate) mod model {
    use crate::check::{Buf, Mark};

    #[derive(Clone, Copy, Debug)]
    pub(crate) struct Machine {
        pub(crate) pc: usize,
        pub(crate) x1: u64,
        /// Z flag when the flags came from `subs x1`; `None`: unknown.
        pub(crate) z: Option<bool>,
        /// Writes to `w0` so far: 0 (it is the window pointer), 1 (`movz`
        /// done), 2 (`movk` done: the whole result is written).
        pub(crate) w0: u8,
        /// `x9` was written since the last `fmov` read it.
        pub(crate) x9_fresh: bool,
    }

    pub(crate) enum Step {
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
    pub(crate) fn step<C: Buf<u32> + ?Sized>(
        words: &C,
        slots: usize,
        m: &mut Machine,
        choose: &mut impl FnMut() -> bool,
    ) -> Step {
        if m.pc >= words.size() {
            return Step::Bad; // ran off the buffer
        }
        let i = words.item(m.pc);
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
                _ => choose(),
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

    pub(crate) fn is_start<M: Buf<Mark> + ?Sized>(marks: &M, at: usize) -> bool {
        at < marks.size() && marks.item(at) != Mark::Inside
    }

    /// At a unit start the window pointer is intact and the constant
    /// register stale; and the budget is at least 1, or a return unit
    /// begins here, or the last unit was a spend that reached zero.
    pub(crate) fn invariant<C: Buf<u32> + ?Sized, M: Buf<Mark> + ?Sized>(
        words: &C,
        marks: &M,
        m: &Machine,
    ) -> bool {
        is_start(marks, m.pc)
            && m.w0 == 0
            && !m.x9_fresh
            && (m.x1 >= 1
                // a return unit begins with `movz w0`
                || words.item(m.pc) & 0xFFE0_001F == 0x5280_0000
                || (m.z == Some(true)
                    && m.pc >= 1
                    && is_start(marks, m.pc - 1)
                    && words.item(m.pc - 1) == 0xF100_0421))
    }

    /// A `b` at word `at` that does not go forward.
    fn back_b<C: Buf<u32> + ?Sized>(words: &C, at: usize) -> bool {
        at < words.size()
            && words.item(at) & 0xFC00_0000 == 0x1400_0000
            && sext(words.item(at) & 0x03FF_FFFF, 26) <= 0
    }

    /// First part of the rank: the budget, plus one between a spend and
    /// its backward jump (on the `b.eq` or on the `b`). The second part is
    /// the words left.
    pub(crate) fn rank<C: Buf<u32> + ?Sized>(words: &C, m: &Machine) -> u128 {
        let pending = back_b(words, m.pc) || back_b(words, m.pc + 1);
        m.x1 as u128 + pending as u128
    }

    /// Run one unit: words until the next unit start, a return, or a
    /// bad step (at most five words, the longest unit). `None`: a bad
    /// step, or a unit that is longer than five words.
    #[cfg(test)]
    pub(crate) fn unit<C: Buf<u32> + ?Sized, M: Buf<Mark> + ?Sized>(
        words: &C,
        marks: &M,
        slots: usize,
        m: &mut Machine,
        choose: &mut impl FnMut() -> bool,
    ) -> Option<bool> {
        for _ in 0..5 {
            match step(words, slots, m, choose) {
                Step::Bad => return None,
                Step::Return => return Some(true),
                Step::Jump(t) => {
                    if !is_start(marks, t) {
                        return None;
                    }
                    m.pc = t;
                }
                Step::Next => m.pc += 1,
            }
            if is_start(marks, m.pc) {
                return Some(false);
            }
        }
        None
    }
}

/// Machine-checked proofs of [`check_words`], run with
/// `cargo kani -p chidori-native`. They follow `check::proofs`, which
/// states the theorem and the induction; only the differences are
/// described here.
///
/// A step is one unit (at most five words) of [`model`]. On top of the
/// x86-64 properties, *safety* here includes: the window pointer is not
/// used after it was overwritten, the constant register is not read before
/// it was written, and `ret` runs only after the whole result was written.
/// At every unit start the window pointer is intact and the constant
/// register is stale.
///
/// The induction for sequences of any length (up to 2^62 words) is the
/// one in `check::proofs`, with: acceptance giving [`certified`] at every
/// marked word and a mark on word 0 (read off [`certify`]);
/// `decode_agrees_with_model` here as the decoder lemma, at any word of a
/// sequence of any length; and the shared unit-level step
/// `any_length_flow_a64_{plain,spend,jcc,jmp}` in `check::proofs`, with
/// units of up to five words.
///
/// - `rules_pass_certify`: the checker's second stage accepts whatever its
///   first stage does, on EVERY sequence of up to `WORDS` words; for long
///   sequences the randomized test `long_random_code_is_safe_on_the_model`
///   checks the same.
/// - `unit_keeps_invariant_and_lowers_rank`: an independent bounded
///   cross-check, end to end on EVERY sequence of up to `WORDS` words
///   against the word-level model with its own invariant and rank. It also
///   shows the checker cannot panic on any such sequence.
/// - `accepted_code_is_safe`: an older, independent cross-check that does
///   unroll: whole executions from word 0, for up to `RUN_WORDS` words
///   that the first stage accepts, a window of up to 3 slots and a budget
///   up to `RUN_BUDGET`.
///
/// Not covered: that the words mean what the model says (see
/// `tests/a64.rs`; not run on arm64 hardware); the loader. Float values
/// are not modelled: a conditional branch on float flags may go either
/// way.
#[cfg(kani)]
mod proofs {
    use super::model::{invariant, is_start, rank, step, Machine, Step};
    use super::{certified, check_words, decode, rules, Kind, Mark};
    use crate::check::sparse::Sparse;

    const WORDS: usize = 16;
    const RUN_WORDS: usize = 7;
    const RUN_BUDGET: u64 = 2;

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
            match step(words, slots, &mut m, &mut || kani::any()) {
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

    /// The checker's second stage accepts whatever its first stage does.
    /// (The default solver runs out of memory here; kissat does not.)
    #[kani::proof]
    #[kani::unwind(18)]
    #[kani::solver(kissat)]
    fn rules_pass_certify() {
        let words: [u32; WORDS] = kani::any();
        let len: usize = kani::any();
        kani::assume(len >= 1 && len <= WORDS);
        let slots: usize = kani::any();
        let mut marks = [Mark::Inside; WORDS];
        let mut units = [(0, Kind::Plain); WORDS];
        let (words, marks) = (&words[..len], &mut marks[..len]);
        if rules(words, slots, marks, &mut units[..len]).is_ok() {
            assert!(is_start(&*marks, 0));
            for q in 0..len {
                assert!(marks[q] == Mark::Inside || certified(words, &*marks, q, slots));
            }
        }
    }

    /// The decoder lemma: whatever `decode` accepts at any word of a
    /// sequence of any length, the model runs as one harmless unit of the
    /// same length whose effect is what the returned [`Kind`] says, and
    /// which leaves the window pointer intact and the constant register
    /// stale. This is all the control-flow lemmas are told about the words
    /// (see `any_length_flow_a64` in `check::proofs`). The sequence is a
    /// [`Sparse`] with one window at the unit, which is all that `decode`
    /// and the model read.
    #[kani::proof]
    #[kani::unwind(6)]
    fn decode_agrees_with_model() {
        let len: usize = kani::any();
        kani::assume(len >= 1 && len <= 1 << 62);
        let at: usize = kani::any();
        kani::assume(at < len);
        let words = &Sparse::<u32, 5>::new(len, at);
        let slots: usize = kani::any();
        let Ok((n, kind)) = decode(words, at, slots) else {
            return;
        };
        assert!(n >= 1 && n <= 5 && n <= len - at);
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
            assert!(matches!(
                step(words, slots, &mut m, &mut || kani::any()),
                Step::Next
            ));
            m.pc += 1;
            assert!(m.x1 == before.x1 && m.z == before.z);
        }
        let step = step(words, slots, &mut m, &mut || kani::any());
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
            match step(words, slots, &mut m, &mut || kani::any()) {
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
        // The first stage only: up to `WORDS` words the second accepts
        // whatever it does (`rules_pass_certify`), and both together do not
        // fit in memory here.
        if rules(words, slots, &mut marks[..len], &mut units[..len]).is_ok() {
            assert!(safe(words, slots, budget));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::model::{invariant, rank, unit, Machine};
    use super::{certified, certify, check, rules, Asm, Kind, Mark};
    use crate::asm::{Arith, Cc};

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
                match rng.below(7) {
                    0 => a.load0(rng.below(slots as u64) as u32),
                    1 => a.load1(rng.below(slots as u64) as u32),
                    2 => a.store0(rng.below(slots as u64) as u32),
                    3 => a.arith(ops[rng.below(4) as usize]),
                    4 => a.const0(rng.below(100) as f64),
                    5 => a.const1(rng.below(100) as f64),
                    _ => a.cmp01(),
                }
            }
            if rng.below(2) == 0 {
                let to = if b + 1 < nblocks && rng.below(3) != 0 {
                    blocks[b + 1 + rng.below((nblocks - b - 1) as u64) as usize]
                } else {
                    exit
                };
                a.cmp10();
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

    /// Cross-check of the proofs on long sequences, as the x86-64 test in
    /// `check::tests`: the second stage agrees with the first, and every
    /// accepted sequence runs safely on the proofs' model, unit by unit,
    /// with the invariant holding and the rank going down.
    #[test]
    fn long_random_code_is_safe_on_the_model() {
        let mut rng = Rng(0x2545_F491_4F6C_DD1D);
        let (mut accepted, mut mutants, mut longest) = (0, 0, 0);
        for round in 0..2000 {
            let slots = 1 + rng.below(8) as usize;
            let mut code = long_program(&mut rng, slots as u32);
            if round % 4 != 0 {
                for _ in 0..1 + rng.below(2) {
                    let i = rng.below(code.len() as u64) as usize;
                    code[i] = rng.next() as u8;
                }
            }
            let words: Vec<u32> = code
                .chunks_exact(4)
                .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect();
            let mut marks = vec![Mark::Inside; words.len()];
            let mut units = vec![(0, Kind::Plain); words.len()];
            let first = rules(&words, slots, &mut marks, &mut units).is_ok();
            let both = certify(&marks, 4, |q| certified(&words[..], &marks[..], q, slots)).is_ok();
            assert!(!first || both, "certify rejects what the rules accept");
            assert_eq!(check(&code, slots).is_ok(), first);
            if !first {
                continue;
            }
            accepted += 1;
            mutants += (round % 4 != 0) as u32;
            longest = longest.max(words.len());
            for _ in 0..3 {
                let budget = 1 + rng.below(20);
                let mut m = Machine {
                    pc: 0,
                    x1: budget,
                    z: None,
                    w0: 0,
                    x9_fresh: false,
                };
                let limit = (budget as usize + 2) * words.len();
                let mut returned = false;
                for _ in 0..=limit {
                    assert!(invariant(&words[..], &marks[..], &m), "invariant at {m:?}");
                    let before = m;
                    let mut choose = || rng.next() & 1 == 0;
                    match unit(&words[..], &marks[..], slots, &mut m, &mut choose) {
                        None => panic!("bad step in the unit at {before:?}"),
                        Some(true) => {
                            returned = true;
                            break;
                        }
                        Some(false) => {}
                    }
                    let (r0, r1) = (rank(&words[..], &before), rank(&words[..], &m));
                    assert!(
                        r1 < r0 || (r1 == r0 && m.pc > before.pc),
                        "rank at {before:?}"
                    );
                }
                assert!(returned, "did not return within {limit} units");
            }
        }
        assert!(accepted >= 500 && mutants >= 100 && longest >= 1000);
    }
}
