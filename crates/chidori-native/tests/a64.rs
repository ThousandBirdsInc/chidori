//! The arm64 templates, tested without arm64 hardware (design phase 3b).
//!
//! Three checks. The emitter's words equal what LLVM's assembler produces
//! for the same instructions. An independent emulator of the A64 subset
//! (its own decoder, every A64 condition code, bounds checks on every
//! access) finds no unsafe behaviour in anything the checker accepts,
//! random programs and mutants alike. And on an x86-64 host, the same
//! random program built by both emitters gives the same window and return
//! value: x86-64 run natively, arm64 run in the emulator.

use chidori_native::a64;
use chidori_native::{Arith, Cc, Label};

#[derive(Clone)]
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
    fn f64(&mut self) -> f64 {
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

const SLOTS: usize = 6;

#[derive(Debug, PartialEq)]
enum Outcome {
    /// Returned; the value if `w0` was fully written.
    Ret(Option<u32>),
    /// Read a register or flags before anything defined them.
    Undefined,
    /// Something the checker exists to prevent.
    Fault(&'static str),
}

fn sext(v: u32, bits: u32) -> i64 {
    ((v as i64) << (64 - bits)) >> (64 - bits)
}

/// Emulate A64 `code` one word at a time. `x0` is modelled as "still the
/// window pointer or not"; any access through it once destroyed is a fault.
fn emulate(code: &[u8], w: &mut [f64], entry: u32, budget: u64) -> Outcome {
    if !code.len().is_multiple_of(4) {
        return Outcome::Fault("not whole words");
    }
    let words: Vec<u32> = code
        .chunks(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
        .collect();
    let mut d: [Option<f64>; 2] = [None, None];
    let mut x9: Option<u64> = None;
    let mut x1 = budget;
    let mut w0: Option<u32> = None; // None: x0 is still the window
    let mut w0_full = false;
    let mut nzcv: Option<(bool, bool, bool, bool)> = None;
    let mut pc = 0usize;
    for _ in 0..10_000_000u32 {
        let Some(&i) = words.get(pc) else {
            return Outcome::Fault("pc outside code");
        };
        let (rd, rn, rm) = (i & 31, (i >> 5) & 31, (i >> 16) & 31);
        if i & 0xFFC0_0000 == 0xFD40_0000 || i & 0xFFC0_0000 == 0xFD00_0000 {
            // ldr / str Dt, [Xn, #imm12*8]
            let slot = ((i >> 10) & 0xFFF) as usize;
            if rn != 0 || rd > 1 {
                return Outcome::Fault("memory access through another register");
            }
            if w0.is_some() {
                return Outcome::Fault("window pointer destroyed");
            }
            if slot >= w.len() {
                return Outcome::Fault("window access");
            }
            if i & 0x0040_0000 != 0 {
                d[rd as usize] = Some(w[slot]);
            } else {
                let Some(v) = d[rd as usize] else {
                    return Outcome::Undefined;
                };
                w[slot] = v;
            }
        } else if i & 0xFFE0_0C00 == 0x1E60_0800 {
            // fmul / fdiv / fadd / fsub Dd, Dn, Dm
            if rd > 1 || rn > 1 || rm > 1 {
                return Outcome::Fault("float register outside d0/d1");
            }
            let (Some(a), Some(b)) = (d[rn as usize], d[rm as usize]) else {
                return Outcome::Undefined;
            };
            d[rd as usize] = Some(match (i >> 12) & 0xF {
                0 => a * b,
                1 => a / b,
                2 => a + b,
                3 => a - b,
                _ => return Outcome::Fault("undecodable instruction reached"),
            });
        } else if i & 0xFFE0_FC1F == 0x1E60_2000 {
            // fcmp Dn, Dm
            if rn > 1 || rm > 1 {
                return Outcome::Fault("float register outside d0/d1");
            }
            let (Some(a), Some(b)) = (d[rn as usize], d[rm as usize]) else {
                return Outcome::Undefined;
            };
            nzcv = Some(if a.is_nan() || b.is_nan() {
                (false, false, true, true)
            } else if a == b {
                (false, true, true, false)
            } else if a < b {
                (true, false, false, false)
            } else {
                (false, false, true, false)
            });
        } else if i & 0xFF80_0000 == 0xD280_0000 || i & 0xFF80_0000 == 0xF280_0000 {
            // movz / movk Xd, #imm16, lsl #(16*hw)
            if rd != 9 {
                return Outcome::Fault("wide move to another register");
            }
            let sh = 16 * ((i >> 21) & 3);
            let imm = ((i >> 5) & 0xFFFF) as u64;
            if i & 0x2000_0000 == 0 {
                x9 = Some(imm << sh);
            } else {
                let Some(old) = x9 else {
                    return Outcome::Fault("stale x9");
                };
                x9 = Some(old & !(0xFFFF << sh) | imm << sh);
            }
        } else if i & 0xFFFF_FC00 == 0x9E67_0000 {
            // fmov Dd, Xn
            if rn != 9 || rd > 1 {
                return Outcome::Fault("fmov between other registers");
            }
            let Some(v) = x9 else {
                return Outcome::Fault("stale x9");
            };
            d[rd as usize] = Some(f64::from_bits(v));
            // A constant is consumed once; a second fmov without a fresh
            // movz would be reading a value the unit rule forbids.
            x9 = None;
        } else if i == 0xF100_0421 {
            // subs x1, x1, #1
            let r = x1.wrapping_sub(1);
            let v = (x1 as i64).checked_sub(1).is_none();
            nzcv = Some(((r as i64) < 0, r == 0, x1 >= 1, v));
            x1 = r;
        } else if i & 0xFFC0_03FF == 0x7100_005F {
            // cmp w2, #imm12
            let imm = (i >> 10) & 0xFFF;
            let r = entry.wrapping_sub(imm);
            let v = (entry as i32).checked_sub(imm as i32).is_none();
            nzcv = Some(((r as i32) < 0, r == 0, entry >= imm, v));
        } else if i & 0xFFE0_0000 == 0x5280_0000 {
            // movz Wd, #imm16
            if rd != 0 {
                return Outcome::Fault("move to another register");
            }
            w0 = Some((i >> 5) & 0xFFFF);
            w0_full = false;
        } else if i & 0xFFE0_0000 == 0x72A0_0000 {
            // movk Wd, #imm16, lsl #16
            if rd != 0 {
                return Outcome::Fault("move to another register");
            }
            let Some(lo) = w0 else {
                return Outcome::Fault("w0 built from the window pointer");
            };
            w0 = Some(lo & 0xFFFF | ((i >> 5) & 0xFFFF) << 16);
            w0_full = true;
        } else if i == 0xD65F_03C0 {
            return match w0 {
                Some(v) if w0_full => Outcome::Ret(Some(v)),
                Some(_) => Outcome::Ret(None),
                None => Outcome::Fault("returned the window pointer"),
            };
        } else if i & 0xFF00_0010 == 0x5400_0000 {
            let Some((n, z, c, v)) = nzcv else {
                return Outcome::Undefined;
            };
            let base = match (i >> 1) & 7 {
                0 => z,
                1 => c,
                2 => n,
                3 => v,
                4 => c && !z,
                5 => n == v,
                6 => n == v && !z,
                _ => true,
            };
            let taken = if i & 1 == 1 && i & 0xF != 0xF {
                !base
            } else {
                base
            };
            if taken {
                let t = pc as i64 + sext((i >> 5) & 0x7FFFF, 19);
                if t < 0 || t as usize >= words.len() {
                    return Outcome::Fault("jump outside code");
                }
                pc = t as usize;
                continue;
            }
        } else if i & 0xFC00_0000 == 0x1400_0000 {
            let t = pc as i64 + sext(i & 0x03FF_FFFF, 26);
            if t < 0 || t as usize >= words.len() {
                return Outcome::Fault("jump outside code");
            }
            pc = t as usize;
            continue;
        } else {
            return Outcome::Fault("undecodable instruction reached");
        }
        pc += 1;
    }
    Outcome::Fault("did not terminate")
}

/// The emitter interface both architectures share.
trait Emit: Sized {
    fn new() -> Self;
    fn label(&mut self) -> Label;
    fn bind(&mut self, l: Label);
    fn load0(&mut self, s: u32);
    fn load1(&mut self, s: u32);
    fn store0(&mut self, s: u32);
    fn arith(&mut self, op: Arith);
    fn const0(&mut self, k: f64);
    fn const1(&mut self, k: f64);
    fn cmp01(&mut self);
    fn cmp10(&mut self);
    fn jcc(&mut self, cc: Cc, l: Label);
    fn jmp(&mut self, l: Label);
    fn spend(&mut self);
    fn ret_imm(&mut self, v: u32);
    fn cmp_entry(&mut self, v: u32);
    fn finish(self) -> Option<Vec<u8>>;
}

macro_rules! emit_for {
    ($t:ty) => {
        impl Emit for $t {
            fn new() -> Self {
                <$t>::new()
            }
            fn label(&mut self) -> Label {
                <$t>::label(self)
            }
            fn bind(&mut self, l: Label) {
                <$t>::bind(self, l)
            }
            fn load0(&mut self, s: u32) {
                <$t>::load0(self, s)
            }
            fn load1(&mut self, s: u32) {
                <$t>::load1(self, s)
            }
            fn store0(&mut self, s: u32) {
                <$t>::store0(self, s)
            }
            fn arith(&mut self, op: Arith) {
                <$t>::arith(self, op)
            }
            fn const0(&mut self, k: f64) {
                <$t>::const0(self, k)
            }
            fn const1(&mut self, k: f64) {
                <$t>::const1(self, k)
            }
            fn cmp01(&mut self) {
                <$t>::cmp01(self)
            }
            fn cmp10(&mut self) {
                <$t>::cmp10(self)
            }
            fn jcc(&mut self, cc: Cc, l: Label) {
                <$t>::jcc(self, cc, l)
            }
            fn jmp(&mut self, l: Label) {
                <$t>::jmp(self, l)
            }
            fn spend(&mut self) {
                <$t>::spend(self)
            }
            fn ret_imm(&mut self, v: u32) {
                <$t>::ret_imm(self, v)
            }
            fn cmp_entry(&mut self, v: u32) {
                <$t>::cmp_entry(self, v)
            }
            fn finish(self) -> Option<Vec<u8>> {
                <$t>::finish(self)
            }
        }
    };
}
emit_for!(a64::Asm);
emit_for!(chidori_native::asm::Asm);

/// A random valid program. The same `rng` state gives the same program on
/// either emitter.
fn random_program<A: Emit>(rng: &mut Rng) -> Vec<u8> {
    let mut a = A::new();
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
        let fwd = if b + 1 < nblocks && rng.below(2) == 0 {
            blocks[b + 1 + rng.below((nblocks - b - 1) as u64) as usize]
        } else {
            exit
        };
        a.jcc(ccs[rng.below(8) as usize], fwd);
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

fn window(rng: &mut Rng) -> [f64; SLOTS] {
    std::array::from_fn(|_| rng.f64())
}

/// Emulate accepted `code` on a few inputs; a fault fails the test.
fn stays_safe(code: &[u8], rng: &mut Rng) {
    for _ in 0..3 {
        let mut w = window(rng);
        let out = emulate(code, &mut w, rng.below(4) as u32, 1 + rng.below(40));
        if let Outcome::Fault(why) = out {
            panic!("checker accepted unsafe code ({why}): {code:02x?}");
        }
    }
}

#[test]
fn encodings_match_llvm() {
    // Bytes from `llvm-mc --triple=aarch64 --show-encoding` for the
    // instruction named beside each case.
    let one = |f: &dyn Fn(&mut a64::Asm)| {
        let mut a = a64::Asm::new();
        f(&mut a);
        let mut code = a.finish().unwrap();
        code.truncate(code.len().min(20));
        code
    };
    // ldr d0, [x0, #40] / ldr d1, [x0, #32760] / str d0, [x0, #8]
    assert_eq!(one(&|a| a.load0(5)), [0x00, 0x14, 0x40, 0xfd]);
    assert_eq!(one(&|a| a.load1(4095)), [0x01, 0xfc, 0x7f, 0xfd]);
    assert_eq!(one(&|a| a.store0(1)), [0x00, 0x04, 0x00, 0xfd]);
    // fadd / fsub / fmul / fdiv d0, d0, d1
    assert_eq!(one(&|a| a.arith(Arith::Add)), [0x00, 0x28, 0x61, 0x1e]);
    assert_eq!(one(&|a| a.arith(Arith::Sub)), [0x00, 0x38, 0x61, 0x1e]);
    assert_eq!(one(&|a| a.arith(Arith::Mul)), [0x00, 0x08, 0x61, 0x1e]);
    assert_eq!(one(&|a| a.arith(Arith::Div)), [0x00, 0x18, 0x61, 0x1e]);
    // movz x9, #0x1234; movk x9, #0x5678, lsl #16; movk x9, #0x9abc,
    // lsl #32; movk x9, #0xdef0, lsl #48; fmov d0, x9
    let k = f64::from_bits(0xdef0_9abc_5678_1234);
    assert_eq!(
        one(&|a| a.const0(k)),
        [
            0x89, 0x46, 0x82, 0xd2, 0x09, 0xcf, 0xaa, 0xf2, 0x89, 0x57, 0xd3, 0xf2, 0x09, 0xde,
            0xfb, 0xf2, 0x20, 0x01, 0x67, 0x9e
        ]
    );
    // ... fmov d1, x9
    assert_eq!(one(&|a| a.const1(k))[16..], [0x21, 0x01, 0x67, 0x9e]);
    // fcmp d0, d1 / fcmp d1, d0
    assert_eq!(one(&|a| a.cmp01()), [0x00, 0x20, 0x61, 0x1e]);
    assert_eq!(one(&|a| a.cmp10()), [0x20, 0x20, 0x60, 0x1e]);
    // subs x1, x1, #1 / cmp w2, #77
    assert_eq!(one(&|a| a.spend()), [0x21, 0x04, 0x00, 0xf1]);
    assert_eq!(one(&|a| a.cmp_entry(77)), [0x5f, 0x34, 0x01, 0x71]);
    // movz w0, #0xbeef; movk w0, #0x8000, lsl #16; ret
    assert_eq!(
        one(&|a| a.ret_imm(0x8000_beef)),
        [0xe0, 0xdd, 0x97, 0x52, 0x00, 0x00, 0xb0, 0x72, 0xc0, 0x03, 0x5f, 0xd6]
    );
    // Branches: `b.<cond> .+8` is 0x54000040 | cond, `b .+8` is 0x14000002,
    // `b .-4` is 0x17ffffff.
    let branch = |cc: Cc| {
        let mut a = a64::Asm::new();
        let l = a.label();
        a.cmp01();
        a.jcc(cc, l);
        a.cmp01();
        a.bind(l);
        a.ret_imm(0);
        let code = a.finish().unwrap();
        u32::from_le_bytes(code[4..8].try_into().unwrap())
    };
    assert_eq!(branch(Cc::B), 0x5400_0040 | 0xB); // b.lt
    assert_eq!(branch(Cc::Ae), 0x5400_0040 | 0xA); // b.ge
    assert_eq!(branch(Cc::Be), 0x5400_0040 | 0xD); // b.le
    assert_eq!(branch(Cc::A), 0x5400_0040 | 0xC); // b.gt
    assert_eq!(branch(Cc::P), 0x5400_0040 | 0x6); // b.vs
    assert_eq!(branch(Cc::Np), 0x5400_0040 | 0x7); // b.vc
    let mut a = a64::Asm::new();
    let (top, out) = (a.label(), a.label());
    a.jmp(out);
    a.bind(top);
    a.bind(out);
    a.spend();
    a.jcc(Cc::E, out);
    a.jmp(top);
    let code = a.finish().unwrap();
    let word = |n: usize| u32::from_le_bytes(code[n * 4..n * 4 + 4].try_into().unwrap());
    assert_eq!(word(0), 0x1400_0001); // b .+4
    assert_eq!(word(2), 0x5400_0000 | 0x7FFFF << 5); // b.eq .-4
    assert_eq!(word(3), 0x17FF_FFFE); // b .-8
}

#[test]
fn checker_basics() {
    use chidori_native::CheckError;
    let mut rng = Rng(0x1234_5678_9ABC_DEF1);
    let code = random_program::<a64::Asm>(&mut rng);
    assert_eq!(a64::check(&code, SLOTS), Ok(()));
    assert!(matches!(
        a64::check(&code, 1),
        Err(CheckError::WindowAccess(_))
    ));
    assert_eq!(a64::check(&[], SLOTS), Err(CheckError::Empty));
    assert!(a64::check(&code[..code.len() - 1], SLOTS).is_err());
    let words = |ws: &[u32]| -> Vec<u8> { ws.iter().flat_map(|w| w.to_le_bytes()).collect() };
    let ret = [0x5280_0000, 0x72A0_0000, 0xD65F_03C0];
    // svc #0 ; ldr through x1 ; a bare ret ; movz w0 with no ret after it
    for bad in [0xD400_0001u32, 0xFD40_0020, 0xD65F_03C0, 0x5280_0000] {
        let mut ws = vec![bad];
        ws.extend(ret);
        assert!(
            matches!(
                a64::check(&words(&ws), SLOTS),
                Err(CheckError::UnknownInstruction(0))
            ),
            "{bad:08x}"
        );
    }
    // a bare fmov d0, x9 (no constant before it)
    let mut ws = vec![0x9E67_0120];
    ws.extend(ret);
    assert!(a64::check(&words(&ws), SLOTS).is_err());
    // a jump into the middle of a return unit
    let mut ws = vec![0x1400_0002];
    ws.extend(ret);
    assert_eq!(
        a64::check(&words(&ws), SLOTS),
        Err(CheckError::JumpTarget(0))
    );
    // b . (an unpolled loop)
    assert_eq!(
        a64::check(&words(&[0x1400_0000]), SLOTS),
        Err(CheckError::UnpolledBackEdge(0))
    );
    // falls off the end
    assert_eq!(
        a64::check(&words(&[0x1E61_2800]), SLOTS),
        Err(CheckError::FallsOffEnd)
    );
}

#[test]
fn random_programs_are_safe_in_the_emulator() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for _ in 0..3000 {
        let code = random_program::<a64::Asm>(&mut rng);
        assert_eq!(a64::check(&code, SLOTS), Ok(()), "emitter output rejected");
        for _ in 0..3 {
            let mut w = window(&mut rng);
            let out = emulate(&code, &mut w, rng.below(4) as u32, 1 + rng.below(40));
            assert!(matches!(out, Outcome::Ret(Some(_))), "{out:?}");
        }
    }
}

#[test]
fn accepted_mutants_stay_safe() {
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    let (mut accepted, mut rejected) = (0u32, 0u32);
    for _ in 0..600 {
        let base = random_program::<a64::Asm>(&mut rng);
        for _ in 0..200 {
            let mut m = base.clone();
            for _ in 0..1 + rng.below(3) {
                let i = rng.below(m.len() as u64) as usize;
                match rng.below(4) {
                    0 => m[i] = rng.next() as u8,
                    1 => m[i] ^= 1 << rng.below(8),
                    2 => m[i] = m[i].wrapping_add(1),
                    _ => {
                        // Swap two whole words: valid instructions in the
                        // wrong place.
                        let (x, y) = (i & !3, rng.below(m.len() as u64) as usize & !3);
                        for k in 0..4 {
                            m.swap(x + k, y + k);
                        }
                    }
                }
            }
            if m == base {
                continue;
            }
            if a64::check(&m, SLOTS).is_ok() {
                accepted += 1;
                stays_safe(&m, &mut rng);
            } else {
                rejected += 1;
            }
        }
    }
    assert!(accepted > 1000, "accepted {accepted}");
    assert!(rejected > 10_000, "rejected {rejected}");
}

#[test]
fn truncated_and_random_words() {
    let mut rng = Rng(0xA076_1D64_78BD_642F);
    for _ in 0..300 {
        let base = random_program::<a64::Asm>(&mut rng);
        for cut in 0..base.len() {
            let m = &base[..cut];
            if a64::check(m, SLOTS).is_ok() {
                stays_safe(m, &mut rng);
            }
        }
    }
    // Random words drawn mostly from the template opcodes with random
    // fields, so a useful share decodes.
    let bases = [
        0xFD40_0000u32,
        0xFD00_0000,
        0x1E61_2800,
        0xD280_0009,
        0xF2A0_0009,
        0xF2C0_0009,
        0xF2E0_0009,
        0x9E67_0120,
        0x1E61_2000,
        0x5400_0000,
        0x1400_0000,
        0xF100_0421,
        0x7100_005F,
        0x5280_0000,
        0x72A0_0000,
        0xD65F_03C0,
    ];
    for _ in 0..200_000 {
        let n = 1 + rng.below(8) as usize;
        let m: Vec<u8> = (0..n)
            .flat_map(|_| {
                let b = bases[rng.below(bases.len() as u64) as usize];
                let noise = match rng.below(4) {
                    0 => 0,
                    1 => (rng.next() as u32) & 0x0000_7C00,
                    2 => (rng.next() as u32) & 0x001F_FFFF,
                    _ => 1 << rng.below(32),
                };
                (b ^ noise).to_le_bytes()
            })
            .collect();
        if a64::check(&m, SLOTS).is_ok() {
            stays_safe(&m, &mut rng);
        }
    }
}

/// The same program on both architectures: x86-64 on the processor, arm64
/// in the emulator.
#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
#[test]
fn arm64_in_the_emulator_matches_x86_on_the_processor() {
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    for _ in 0..3000 {
        let x86 = random_program::<chidori_native::asm::Asm>(&mut rng.clone());
        let arm = random_program::<a64::Asm>(&mut rng);
        let unit = chidori_native::Unit::new(&x86, SLOTS).expect("x86 program loads");
        assert_eq!(a64::check(&arm, SLOTS), Ok(()));
        for _ in 0..4 {
            let w0 = window(&mut rng);
            let entry = rng.below(4) as u32;
            let budget = 1 + rng.below(40);
            let (mut wx, mut wa) = (w0, w0);
            let got = unit.run(&mut wx, entry, budget);
            let out = emulate(&arm, &mut wa, entry, budget);
            assert_eq!(out, Outcome::Ret(Some(got)), "return value, start {w0:?}");
            for (x, a) in wx.iter().zip(&wa) {
                assert!(
                    x.to_bits() == a.to_bits() || (x.is_nan() && a.is_nan()),
                    "window differs\n start {w0:?}\n x86 {wx:?}\n arm {wa:?}"
                );
            }
        }
    }
}

/// A decrement that is not the poll of a back-edge could take the budget
/// through zero, after which a later poll would not fire for 2^64 turns.
#[test]
fn rejects_a_spend_without_its_exit() {
    let mut a = a64::Asm::new();
    let (top, poll) = (a.label(), a.label());
    a.spend();
    a.bind(top);
    a.spend();
    a.jcc(Cc::E, poll);
    a.jmp(top);
    a.bind(poll);
    a.ret_imm(0);
    assert!(a64::check(&a.finish().unwrap(), 4).is_err());
}
