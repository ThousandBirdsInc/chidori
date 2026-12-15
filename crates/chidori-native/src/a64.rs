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
use crate::check::CheckError;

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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Plain,
    Spend,
    /// conditional branch (target word index, is `b.eq`)
    Cond(usize, bool),
    Jump(usize),
    Ret,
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
        return Ok((1, Kind::Cond(t, cond == EQ)));
    }
    if w & 0xFC00_0000 == B {
        return Ok((1, Kind::Jump(target(sign_extend(w & 0x03FF_FFFF, 26))?)));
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
    let mut starts = vec![false; words.len()];
    let mut units = vec![(0, Kind::Plain); words.len()];
    check_words(&words, slots, &mut starts, &mut units)
}

/// The checker proper, on whole words. `starts` and `units` are scratch
/// space as long as `words`; it allocates nothing, which is what lets the
/// model checker in `proofs` cover it exhaustively.
fn check_words(
    words: &[u32],
    slots: usize,
    starts: &mut [bool],
    units: &mut [(usize, Kind)],
) -> Result<(), CheckError> {
    if words.is_empty() {
        return Err(CheckError::Empty);
    }
    let mut count = 0;
    let mut i = 0;
    while i < words.len() {
        let (len, kind) = decode(words, i, slots)?;
        starts[i] = true;
        units[count] = (i, kind);
        count += 1;
        i += len;
    }
    let units = &units[..count];
    for n in 0..count {
        let (at, kind) = units[n];
        let target = match kind {
            Kind::Cond(t, _) | Kind::Jump(t) => t,
            _ => continue,
        };
        if target >= words.len() || !starts[target] {
            return Err(CheckError::JumpTarget(at * 4));
        }
        if target <= at {
            // A backward jump must be `subs x1,x1,#1; b.eq <forward>;
            // b <back>`. Nothing may jump onto the `b.eq` or the `b`, and
            // the `b.eq` must go to a return: if control could reach
            // another back-edge at zero budget, the count would wrap and
            // never be zero again.
            let shape = matches!(kind, Kind::Jump(_)) && n >= 2 && units[n - 2].1 == Kind::Spend;
            let exit = match (shape, units[n.saturating_sub(1)]) {
                (true, (eq_at, Kind::Cond(t, true))) if t > eq_at => Some((eq_at, t)),
                _ => None,
            };
            let Some((eq_at, exit)) = exit else {
                return Err(CheckError::UnpolledBackEdge(at * 4));
            };
            let mut exit_returns = false;
            for &(u_at, u_kind) in units {
                match u_kind {
                    Kind::Cond(t, _) | Kind::Jump(t) if t == eq_at || t == at => {
                        return Err(CheckError::UnpolledBackEdge(at * 4));
                    }
                    Kind::Ret if u_at == exit => exit_returns = true,
                    _ => {}
                }
            }
            if !exit_returns {
                return Err(CheckError::UnpolledBackEdge(at * 4));
            }
        }
    }
    match units[count - 1].1 {
        Kind::Ret | Kind::Jump(_) => Ok(()),
        _ => Err(CheckError::FallsOffEnd),
    }
}

/// Machine-checked (bounded) safety of [`check_words`], run with
/// `cargo kani -p chidori-native`.
///
/// For EVERY sequence of up to `WORDS` 32-bit words that it accepts,
/// every window size up to `SLOTS`, every budget from 1 to `BUDGET`, and
/// every outcome of every float comparison, a separate model of the
/// processor (its own decoder, below) runs the words from offset 0 and
/// never: touches memory outside the window, uses the window pointer
/// after it was overwritten, reads the constant register before a full
/// constant was built, leaves the buffer, reaches a word outside the
/// template set, or runs more than `WORDS * (BUDGET + 1)` steps.
///
/// The model tracks only what safety depends on. Float values are not
/// modelled; any conditional branch on float flags may go either way.
#[cfg(kani)]
mod proofs {
    use super::{check_words, Kind};

    const WORDS: usize = 4;
    const SLOTS: usize = 3;
    const BUDGET: u64 = 1;

    fn sext(v: u32, bits: u32) -> i64 {
        ((v as i64) << (64 - bits)) >> (64 - bits)
    }

    /// Run the safety model; `false` on any violation.
    fn safe(words: &[u32], slots: usize, mut x1: u64) -> bool {
        let mut pc = 0usize;
        let mut x0_is_window = true;
        // How many of the four 16-bit pieces of x9 are fresh (0 = stale).
        let mut x9_pieces = 0u32;
        // Z flag when the flags came from `subs x1`; `None`: unknown.
        let mut z: Option<bool> = None;
        let mut steps = 0usize;
        loop {
            if steps >= WORDS * (BUDGET as usize + 1) {
                return false; // did not terminate in the bound
            }
            steps += 1;
            if pc >= words.len() {
                return false; // ran off the buffer
            }
            let i = words[pc];
            let (rd, rn, rm) = (i & 31, (i >> 5) & 31, (i >> 16) & 31);
            if i & 0xFFC0_0000 == 0xFD40_0000 || i & 0xFFC0_0000 == 0xFD00_0000 {
                // ldr / str Dt, [Xn, #imm12*8]
                let slot = ((i >> 10) & 0xFFF) as usize;
                if rn != 0 || rd > 1 || !x0_is_window || slot >= slots {
                    return false;
                }
            } else if i & 0xFFE0_0C00 == 0x1E60_0800 && (i >> 12) & 0xF <= 3 {
                // fmul / fdiv / fadd / fsub Dd, Dn, Dm
                if rd > 1 || rn > 1 || rm > 1 {
                    return false;
                }
            } else if i & 0xFFE0_FC1F == 0x1E60_2000 {
                // fcmp Dn, Dm
                if rn > 1 || rm > 1 {
                    return false;
                }
                z = None;
            } else if i & 0xFF80_0000 == 0xD280_0000 {
                // movz Xd, #imm16, lsl #(16*hw)
                if rd != 9 {
                    return false;
                }
                x9_pieces = 1;
            } else if i & 0xFF80_0000 == 0xF280_0000 {
                // movk Xd, #imm16, lsl #(16*hw)
                if rd != 9 || x9_pieces == 0 {
                    return false;
                }
                x9_pieces += 1;
            } else if i & 0xFFFF_FC00 == 0x9E67_0000 {
                // fmov Dd, Xn
                if rn != 9 || rd > 1 || x9_pieces < 4 {
                    return false;
                }
                x9_pieces = 0;
            } else if i == 0xF100_0421 {
                // subs x1, x1, #1
                x1 = x1.wrapping_sub(1);
                z = Some(x1 == 0);
            } else if i & 0xFFC0_03FF == 0x7100_005F {
                // cmp w2, #imm12
                z = None;
            } else if i & 0xFFE0_001F == 0x5280_0000 || i & 0xFFE0_001F == 0x72A0_0000 {
                // movz / movk w0: the window pointer is gone
                x0_is_window = false;
            } else if i == 0xD65F_03C0 {
                // ret: must not hand the window pointer back as a number
                return !x0_is_window;
            } else if i & 0xFF00_0010 == 0x5400_0000 {
                let cond = i & 0xF;
                let taken = match (cond, z) {
                    (0, Some(z)) => z,
                    (1, Some(z)) => !z,
                    _ => kani::any(),
                };
                if taken {
                    let t = pc as i64 + sext((i >> 5) & 0x7FFFF, 19);
                    if t < 0 {
                        return false;
                    }
                    pc = t as usize;
                    continue;
                }
            } else if i & 0xFC00_0000 == 0x1400_0000 {
                let t = pc as i64 + sext(i & 0x03FF_FFFF, 26);
                if t < 0 {
                    return false;
                }
                pc = t as usize;
                continue;
            } else {
                return false; // not a template
            }
            pc += 1;
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn accepted_code_is_safe() {
        let words: [u32; WORDS] = kani::any();
        let len: usize = kani::any();
        kani::assume(len >= 1 && len <= WORDS);
        let slots: usize = kani::any();
        kani::assume(slots <= SLOTS);
        let budget: u64 = kani::any();
        kani::assume(budget >= 1 && budget <= BUDGET);
        let mut starts = [false; WORDS];
        let mut units = [(0, Kind::Plain); WORDS];
        let words = &words[..len];
        if check_words(words, slots, &mut starts[..len], &mut units[..len]).is_ok() {
            assert!(safe(words, slots, budget));
        }
    }
}
