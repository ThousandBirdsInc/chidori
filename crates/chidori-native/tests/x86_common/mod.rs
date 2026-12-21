//! Shared by the x86-64 differential tests (`fuzz.rs`, `x86_model.rs`):
//! the program generator, the byte-level mutator, and the entry points
//! into the crate's emulator (`chidori_native::emu`) — its own decoder,
//! written without reference to `check.rs`.

#![allow(dead_code)]

use chidori_native::{emu, Arith, Asm, Cc, Label};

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

/// Run `code` on `w` from offset 0 in the crate's emulator
/// ([`chidori_native::emu`], the processor semantics the tier's
/// correctness proofs are stated against), from unknown scratch registers.
/// These tests are what tie it to the real processor.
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
    let start = emu::Start::whole(entry);
    let mut m = emu::X86::new(start.at, entry);
    m.x0 = regs.x0;
    m.x1 = regs.x1;
    m.rax = regs.rax;
    m.flags = regs.flags.map(|(zf, pf, cf)| emu::Flags::new([zf, pf, cf]));
    let out = emu::drive(
        &mut m,
        &mut emu::Hardware,
        code,
        w,
        budget,
        start.stop,
        start.max_steps,
    );
    *regs = Regs {
        x0: m.x0,
        x1: m.x1,
        rax: m.rax,
        flags: m.flags.map(|f| {
            let [zf, pf, cf] = f.get::<3>();
            (zf, pf, cf)
        }),
    };
    match out {
        emu::Outcome::Ret(v) => Outcome::Ret(v),
        emu::Outcome::Undefined => Outcome::Undefined,
        emu::Outcome::Fault(why) => Outcome::Fault(why),
        emu::Outcome::Stop(_) => unreachable!("no stop offsets"),
        emu::Outcome::OutOfSteps => Outcome::Fault("did not terminate"),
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
