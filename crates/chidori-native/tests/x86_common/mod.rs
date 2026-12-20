//! Shared by the x86-64 differential tests (`fuzz.rs`, `x86_model.rs`):
//! the program generator, the byte-level mutator, and an independent
//! emulator of the template set — its own decoder, written without
//! reference to `check.rs`.

#![allow(dead_code)]

use chidori_native::{Arith, Asm, Cc, Label};

pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    pub fn f64(&mut self) -> f64 {
        match self.below(10) {
            0 => f64::NAN,
            1 => f64::INFINITY,
            2 => f64::NEG_INFINITY,
            3 => 0.0,
            4 => -0.0,
            5 => f64::from_bits(self.next()),
            _ => (self.below(2001) as f64 - 1000.0) / 8.0,
        }
    }
}

pub const SLOTS: usize = 6;

#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// Returned this value (`None`: `eax` was never written).
    Ret(Option<u32>),
    /// Used a register or flag before anything defined it: the real
    /// machine's result depends on what the caller left there, so only
    /// crash-freedom is checked.
    Undefined,
    /// The checker accepted something it must not have.
    Fault(&'static str),
}

/// The scratch state the templates read and write. `None`: unknown (the
/// caller's leftovers). Flags are `(zf, pf, cf)`, the only ones the
/// accepted conditions read.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Regs {
    pub x0: Option<f64>,
    pub x1: Option<f64>,
    pub rax: Option<u64>,
    pub flags: Option<(bool, bool, bool)>,
}

/// Run `code` on `w` exactly as the processor would, for the templates the
/// tier uses, from unknown scratch registers.
pub fn emulate(code: &[u8], w: &mut [f64], entry: u32, budget: u64) -> Outcome {
    let mut regs = Regs::default();
    let mut budget = budget;
    emulate_from(code, w, entry, &mut budget, &mut regs)
}

/// [`emulate`] from the scratch state `regs`, leaving the final state in
/// `regs` and the remaining budget (`rsi`) in `budget`.
pub fn emulate_from(
    code: &[u8],
    w: &mut [f64],
    entry: u32,
    budget: &mut u64,
    regs: &mut Regs,
) -> Outcome {
    let Regs { x0, x1, rax, flags } = regs;
    let mut pc = 0usize;
    let mut steps = 0u64;
    let u32_at = |at: usize| -> Option<u32> {
        Some(u32::from_le_bytes(code.get(at..at + 4)?.try_into().ok()?))
    };
    let parity = |v: u64| (v as u8).count_ones().is_multiple_of(2);
    loop {
        steps += 1;
        if steps > 10_000_000 {
            return Outcome::Fault("did not terminate");
        }
        let Some(rest) = code.get(pc..) else {
            return Outcome::Fault("pc outside code");
        };
        let slot = |at: usize| -> Result<usize, Outcome> {
            let d = u32_at(at).ok_or(Outcome::Fault("truncated"))? as usize;
            if !d.is_multiple_of(8) || d / 8 >= w.len() {
                return Err(Outcome::Fault("window access"));
            }
            Ok(d / 8)
        };
        match rest {
            [0xF2, 0x0F, 0x10, 0x87, ..] => match slot(pc + 4) {
                Ok(i) => {
                    *x0 = Some(w[i]);
                    pc += 8;
                }
                Err(o) => return o,
            },
            [0xF2, 0x0F, 0x10, 0x8F, ..] => match slot(pc + 4) {
                Ok(i) => {
                    *x1 = Some(w[i]);
                    pc += 8;
                }
                Err(o) => return o,
            },
            [0xF2, 0x0F, 0x11, 0x87, ..] => match slot(pc + 4) {
                Ok(i) => {
                    let Some(v) = *x0 else {
                        return Outcome::Undefined;
                    };
                    w[i] = v;
                    pc += 8;
                }
                Err(o) => return o,
            },
            [0xF2, 0x0F, op @ (0x58 | 0x59 | 0x5C | 0x5E), 0xC1, ..] => {
                let (Some(a), Some(b)) = (*x0, *x1) else {
                    return Outcome::Undefined;
                };
                *x0 = Some(match op {
                    0x58 => a + b,
                    0x59 => a * b,
                    0x5C => a - b,
                    _ => a / b,
                });
                pc += 4;
            }
            [0x48, 0xB8, ..] => {
                let Some(b) = code.get(pc + 2..pc + 10) else {
                    return Outcome::Fault("truncated");
                };
                *rax = Some(u64::from_le_bytes(b.try_into().unwrap()));
                pc += 10;
            }
            [0x66, 0x48, 0x0F, 0x6E, r @ (0xC0 | 0xC8), ..] => {
                let Some(v) = *rax else {
                    return Outcome::Undefined;
                };
                if *r == 0xC0 {
                    *x0 = Some(f64::from_bits(v));
                } else {
                    *x1 = Some(f64::from_bits(v));
                }
                pc += 5;
            }
            [0x66, 0x0F, 0x2E, r @ (0xC1 | 0xC8), ..] => {
                let (Some(a), Some(b)) = (*x0, *x1) else {
                    return Outcome::Undefined;
                };
                let (l, r) = if *r == 0xC1 { (a, b) } else { (b, a) };
                *flags = Some(if l.is_nan() || r.is_nan() {
                    (true, true, true)
                } else {
                    (l == r, false, l < r)
                });
                pc += 4;
            }
            [0x48, 0x83, 0xEE, 0x01, ..] => {
                let new = budget.wrapping_sub(1);
                *flags = Some((new == 0, parity(new), *budget < 1));
                *budget = new;
                pc += 4;
            }
            [0x81, 0xFA, ..] => {
                let Some(imm) = u32_at(pc + 2) else {
                    return Outcome::Fault("truncated");
                };
                let r = entry.wrapping_sub(imm);
                *flags = Some((r == 0, parity(r as u64), entry < imm));
                pc += 6;
            }
            [0xB8, ..] => {
                let Some(imm) = u32_at(pc + 1) else {
                    return Outcome::Fault("truncated");
                };
                *rax = Some(imm as u64);
                pc += 5;
            }
            [0x0F, cc @ (0x82..=0x87 | 0x8A | 0x8B), ..] => {
                let Some(rel) = u32_at(pc + 2) else {
                    return Outcome::Fault("truncated");
                };
                let Some((zf, pf, cf)) = *flags else {
                    return Outcome::Undefined;
                };
                let taken = match cc {
                    0x82 => cf,
                    0x83 => !cf,
                    0x84 => zf,
                    0x85 => !zf,
                    0x86 => cf || zf,
                    0x87 => !cf && !zf,
                    0x8A => pf,
                    _ => !pf,
                };
                pc += 6;
                if taken {
                    let t = pc as i64 + rel as i32 as i64;
                    if t < 0 || t as usize >= code.len() {
                        return Outcome::Fault("jump outside code");
                    }
                    pc = t as usize;
                }
            }
            [0xE9, ..] => {
                let Some(rel) = u32_at(pc + 1) else {
                    return Outcome::Fault("truncated");
                };
                let t = pc as i64 + 5 + rel as i32 as i64;
                if t < 0 || t as usize >= code.len() {
                    return Outcome::Fault("jump outside code");
                }
                pc = t as usize;
            }
            [0xC3, ..] => return Outcome::Ret(rax.map(|v| v as u32)),
            _ => return Outcome::Fault("undecodable instruction reached"),
        }
    }
}

/// A random valid program: straight-line template runs joined by forward
/// conditional jumps, polled back-edges and entry tests.
pub fn random_program(rng: &mut Rng) -> Vec<u8> {
    let mut a = Asm::new();
    let nblocks = 2 + rng.below(5) as usize;
    let blocks: Vec<Label> = (0..nblocks).map(|_| a.label()).collect();
    let exit = a.label();
    let poll = a.label();
    for (b, &block) in blocks.iter().enumerate().take(3).skip(1) {
        if rng.below(2) == 0 {
            a.cmp_entry(b as u32);
            a.jcc(Cc::E, block);
        }
    }
    let ccs = [Cc::B, Cc::Ae, Cc::E, Cc::Ne, Cc::Be, Cc::A, Cc::P, Cc::Np];
    let ops = [Arith::Add, Arith::Sub, Arith::Mul, Arith::Div];
    for b in 0..nblocks {
        a.bind(blocks[b]);
        // Define both scratch registers before anything reads them.
        a.load0(rng.below(SLOTS as u64) as u32);
        a.load1(rng.below(SLOTS as u64) as u32);
        for _ in 0..rng.below(6) {
            match rng.below(7) {
                0 => a.load0(rng.below(SLOTS as u64) as u32),
                1 => a.load1(rng.below(SLOTS as u64) as u32),
                2 => a.store0(rng.below(SLOTS as u64) as u32),
                3 => a.arith(ops[rng.below(4) as usize]),
                4 => a.const0(rng.f64()),
                5 => a.const1(rng.f64()),
                _ => {
                    a.arith(ops[rng.below(4) as usize]);
                    a.store0(rng.below(SLOTS as u64) as u32);
                }
            }
        }
        if rng.below(2) == 0 {
            a.cmp01();
        } else {
            a.cmp10();
        }
        // Forward conditional exit or skip.
        let fwd = if b + 1 < nblocks && rng.below(2) == 0 {
            blocks[b + 1 + rng.below((nblocks - b - 1) as u64) as usize]
        } else {
            exit
        };
        a.jcc(ccs[rng.below(8) as usize], fwd);
        // Sometimes loop back to an earlier (or this) block, polled.
        if rng.below(3) == 0 {
            a.spend();
            a.jcc(Cc::E, poll);
            a.jmp(blocks[rng.below(b as u64 + 1) as usize]);
        }
    }
    a.bind(exit);
    a.ret_imm(rng.below(1000) as u32);
    a.bind(poll);
    a.ret_imm(0x8000_0000 | rng.below(1000) as u32);
    a.finish().expect("all labels bound")
}

/// One to three byte-level edits of `base` (may equal `base`).
pub fn mutate(base: &[u8], rng: &mut Rng) -> Vec<u8> {
    let mut m = base.to_vec();
    for _ in 0..1 + rng.below(3) {
        let i = rng.below(m.len() as u64) as usize;
        match rng.below(4) {
            0 => m[i] = rng.next() as u8,
            1 => m[i] ^= 1 << rng.below(8),
            2 => m[i] = m[i].wrapping_add(1),
            _ => m[i] = [0x00, 0xC3, 0xE9, 0x0F, 0x87, 0xF2][rng.below(6) as usize],
        }
    }
    m
}
