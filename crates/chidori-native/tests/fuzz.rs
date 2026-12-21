//! Differential fuzzing of the checker and loader (design phase 3b).
//!
//! An independent emulator of the template set (`chidori_native::emu`, via
//! `x86_common`) — its own
//! decoder, written without reference to `check.rs` — runs every program
//! the checker accepts and must agree with the real machine code on the
//! final register window and the returned value. The emulator bounds-checks every window access
//! and every jump, so a program the checker accepts but should not have
//! shows up as an emulator fault, not as memory corruption in the test.
//!
//! Two sources of programs: random ones built with the emitter (always
//! valid, exercising every template), and byte-level mutations of those
//! (mostly invalid; the interesting ones are the mutants the checker still
//! accepts).

#![cfg(all(target_arch = "x86_64", target_os = "linux"))]

mod x86_common;

use chidori_native::{check, Unit};
use x86_common::{emulate, mutate, random_program, Outcome, Rng, SLOTS};

fn window(rng: &mut Rng) -> [f64; SLOTS] {
    std::array::from_fn(|_| rng.f64())
}

/// Run `code` both ways and compare. Returns whether results were compared.
fn agree(code: &[u8], rng: &mut Rng) -> bool {
    let Some(unit) = Unit::new(code, SLOTS) else {
        panic!("checker accepted but loader declined");
    };
    let mut compared = false;
    for _ in 0..3 {
        let w0 = window(rng);
        let entry = rng.below(4) as u32;
        let budget = 1 + rng.below(40);
        let mut we = w0;
        let expect = emulate(code, &mut we, entry, budget);
        if let Outcome::Fault(why) = expect {
            panic!("checker accepted unsafe code ({why}): {code:02x?}");
        }
        // Always run natively: an accepted program must at least return.
        let mut wn = w0;
        let got = unit.run(&mut wn, entry, budget);
        match expect {
            Outcome::Ret(v) => {
                if let Some(v) = v {
                    assert_eq!(got, v, "return value: {code:02x?}");
                }
                let (be, bn): (Vec<u64>, Vec<u64>) = (
                    we.iter().map(|x| x.to_bits()).collect(),
                    wn.iter().map(|x| x.to_bits()).collect(),
                );
                // NaN payloads follow the processor's operand rules, which
                // the emulator (compiled Rust) is free to order differently.
                for (e, n) in be.iter().zip(&bn) {
                    let (fe, fnn) = (f64::from_bits(*e), f64::from_bits(*n));
                    assert!(
                        e == n || (fe.is_nan() && fnn.is_nan()),
                        "window differs: {code:02x?}\n start {w0:?}\n emu {we:?}\n native {wn:?}"
                    );
                }
                compared = true;
            }
            Outcome::Undefined => {}
            Outcome::Fault(_) => unreachable!(),
        }
    }
    compared
}

#[test]
fn random_programs_match_the_emulator() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut compared = 0;
    for _ in 0..3000 {
        let code = random_program(&mut rng);
        assert_eq!(check(&code, SLOTS), Ok(()), "emitter output rejected");
        if agree(&code, &mut rng) {
            compared += 1;
        }
    }
    assert_eq!(compared, 3000);
}

#[test]
fn accepted_mutants_stay_safe_and_match_the_emulator() {
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    let (mut accepted, mut rejected) = (0u32, 0u32);
    for _ in 0..600 {
        let base = random_program(&mut rng);
        for _ in 0..200 {
            let m = mutate(&base, &mut rng);
            if m == base {
                continue;
            }
            if check(&m, SLOTS).is_ok() {
                accepted += 1;
                agree(&m, &mut rng);
            } else {
                rejected += 1;
            }
        }
    }
    // Both sides of the checker must actually be exercised.
    assert!(accepted > 1000, "accepted {accepted}");
    assert!(rejected > 10_000, "rejected {rejected}");
}

/// Truncations and random byte strings: never a panic, and whatever is
/// accepted is safe.
#[test]
fn truncated_and_random_bytes() {
    let mut rng = Rng(0xA076_1D64_78BD_642F);
    for _ in 0..300 {
        let base = random_program(&mut rng);
        for cut in 0..base.len() {
            let m = &base[..cut];
            if check(m, SLOTS).is_ok() {
                agree(m, &mut rng);
            }
        }
    }
    for _ in 0..200_000 {
        let n = 1 + rng.below(24) as usize;
        let m: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
        if check(&m, SLOTS).is_ok() {
            agree(&m, &mut rng);
        }
    }
}
