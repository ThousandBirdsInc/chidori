//! A third, independent oracle for x86-64: a formal model of the processor.
//!
//! `tests/fuzz.rs` compares checker-accepted code run natively with our own
//! emulator (`chidori_native::emu`, via `x86_common`). Both of those could share a misreading of an
//! instruction; this file adds a model of x86-64 that we did not write: the
//! executable x86 semantics from Anthropic's Rattle research repository
//! (`x86-model`, Lean 4, Apache-2.0), whose `x86-run` runner executes a
//! Linux ELF binary on the model.
//!
//! Each batch of checker-accepted buffers (random emitter programs, and
//! accepted byte-level mutants, prefixes and random byte strings) is wrapped in one minimal static ELF. For
//! every case the ELF's driver sets up what the loader sets up — `rdi` =
//! the register window, `rsi` = the poll budget, `edx` = the entry selector,
//! a return address on the stack — plus known values in every other register
//! the templates read (`rax`, all 128 bits of `xmm0`/`xmm1`, and the flags),
//! calls the buffer, and writes the returned state to stdout: `rax`, `rsi`,
//! the arithmetic flags, `xmm0`, `xmm1` and the window. The window ends at
//! the end of a page with nothing mapped after it, so an access past it
//! faults rather than going unnoticed.
//!
//! The same ELF runs natively and under `x86-run`; their outputs must be
//! identical bit for bit (NaN payloads and upper `xmm` halves included).
//! Both are also compared with our emulator (NaN-loosely, low lanes only, as
//! in `fuzz.rs`) and, where the program does not depend on leftover
//! registers, with the loader itself (`Unit::run`, in process).
//!
//! The model run is slow and needs a built `x86-run`, so the comparison is
//! `#[ignore]`d; see the crate README ("Formal x86 model oracle"). The
//! native half of the harness runs in the default test path as
//! `elf_harness_matches_emulator_natively`, so the wrapper stays honest.

#![cfg(all(target_arch = "x86_64", target_os = "linux"))]

mod x86_common;

use std::path::{Path, PathBuf};
use std::process::Command;

use chidori_native::{check, Unit};
use x86_common::{emulate, emulate_from, mutate, random_program, Outcome, Regs, Rng, SLOTS};

/// Everything a case starts from.
#[derive(Clone, Debug)]
struct Case {
    code: Vec<u8>,
    window: [f64; SLOTS],
    entry: u32,
    budget: u64,
    rax: u64,
    /// Full 128-bit `xmm0` / `xmm1` as (low, high) quadwords.
    xmm0: [u64; 2],
    xmm1: [u64; 2],
    /// Flags come from `cmp ecx, b` with `ecx = a`.
    flags_ab: (u32, u32),
    /// Where the program came from, for reports.
    origin: &'static str,
}

/// What a case leaves behind, as the ELF reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Record {
    index: u64,
    rax: u64,
    rsi: u64,
    rflags: u64,
    xmm0: [u64; 2],
    xmm1: [u64; 2],
    window: [u64; SLOTS],
}

/// CF, PF, AF, ZF, SF, OF: the flags every accepted template defines.
const ARITH_FLAGS: u64 = 0x8D5;
const RECORD: usize = 64 + 8 * SLOTS;

const TEXT: u64 = 0x40_0000;
const DATA: u64 = 0x1000_0000;
/// The window ends exactly at the end of the data page.
const WIN_OFF: u32 = 4096 - 8 * SLOTS as u32;
/// Scratch for loading the 128-bit `xmm` start values.
const INIT_OFF: u32 = 0x200;

fn imm64(b: &mut Vec<u8>, op: &[u8], v: u64) {
    b.extend_from_slice(op);
    b.extend_from_slice(&v.to_le_bytes());
}

fn rcx_disp32(b: &mut Vec<u8>, op: &[u8], d: u32) {
    b.extend_from_slice(op);
    b.extend_from_slice(&d.to_le_bytes());
}

/// `mov [rcx + d], rax` after `mov rax, v`.
fn store_rcx(b: &mut Vec<u8>, d: u32, v: u64) {
    imm64(b, &[0x48, 0xB8], v);
    rcx_disp32(b, &[0x48, 0x89, 0x81], d);
}

/// A static x86-64 Linux ELF that runs every case in order and writes one
/// [`RECORD`]-byte record per case to stdout, then exits 0.
fn build_elf(cases: &[Case]) -> Vec<u8> {
    const HEADERS: usize = 64 + 3 * 56;
    let mut t: Vec<u8> = Vec::new();
    let mut calls = Vec::new();
    for (i, c) in cases.iter().enumerate() {
        imm64(&mut t, &[0x48, 0xB9], DATA); // mov rcx, DATA
        for (k, v) in c.window.iter().enumerate() {
            store_rcx(&mut t, WIN_OFF + 8 * k as u32, v.to_bits());
        }
        store_rcx(&mut t, INIT_OFF, c.xmm0[0]);
        store_rcx(&mut t, INIT_OFF + 8, c.xmm0[1]);
        store_rcx(&mut t, INIT_OFF + 16, c.xmm1[0]);
        store_rcx(&mut t, INIT_OFF + 24, c.xmm1[1]);
        rcx_disp32(&mut t, &[0x0F, 0x10, 0x81], INIT_OFF); // movups xmm0, [rcx+..]
        rcx_disp32(&mut t, &[0x0F, 0x10, 0x89], INIT_OFF + 16); // movups xmm1, [rcx+..]

        // The loader's calling convention.
        imm64(&mut t, &[0x48, 0xBF], DATA + WIN_OFF as u64); // mov rdi, window
        imm64(&mut t, &[0x48, 0xBE], c.budget); // mov rsi, budget
        t.push(0xBA); // mov edx, entry
        t.extend_from_slice(&c.entry.to_le_bytes());
        imm64(&mut t, &[0x48, 0xB8], c.rax); // mov rax, start value
        t.push(0xB9); // mov ecx, a
        t.extend_from_slice(&c.flags_ab.0.to_le_bytes());
        t.extend_from_slice(&[0x81, 0xF9]); // cmp ecx, b
        t.extend_from_slice(&c.flags_ab.1.to_le_bytes());
        t.push(0xE8); // call rel32, patched below
        calls.push(t.len());
        t.extend_from_slice(&[0; 4]);

        // Record the state the code left.
        t.push(0x9C); // pushfq
        imm64(&mut t, &[0x48, 0xB9], DATA); // mov rcx, DATA
        t.extend_from_slice(&[0x48, 0x89, 0x41, 0x08]); // mov [rcx+8], rax
        t.extend_from_slice(&[0x48, 0x89, 0x71, 0x10]); // mov [rcx+16], rsi
        t.push(0x58); // pop rax
        t.extend_from_slice(&[0x48, 0x89, 0x41, 0x18]); // mov [rcx+24], rax
        t.extend_from_slice(&[0x0F, 0x11, 0x41, 0x20]); // movups [rcx+32], xmm0
        t.extend_from_slice(&[0x0F, 0x11, 0x49, 0x30]); // movups [rcx+48], xmm1
        imm64(&mut t, &[0x48, 0xB8], i as u64);
        t.extend_from_slice(&[0x48, 0x89, 0x01]); // mov [rcx], rax
        for k in 0..SLOTS as u32 {
            rcx_disp32(&mut t, &[0x48, 0x8B, 0x81], WIN_OFF + 8 * k); // mov rax, [rcx+..]
            t.extend_from_slice(&[0x48, 0x89, 0x41, 64 + 8 * k as u8]); // mov [rcx+..], rax
        }
        t.extend_from_slice(&[0xB8, 1, 0, 0, 0]); // mov eax, SYS_write
        t.extend_from_slice(&[0xBF, 1, 0, 0, 0]); // mov edi, 1
        t.extend_from_slice(&[0x48, 0x89, 0xCE]); // mov rsi, rcx
        t.push(0xBA); // mov edx, RECORD
        t.extend_from_slice(&(RECORD as u32).to_le_bytes());
        t.extend_from_slice(&[0x0F, 0x05]); // syscall
    }
    t.extend_from_slice(&[0xB8, 60, 0, 0, 0, 0x31, 0xFF, 0x0F, 0x05]); // exit(0)

    // The buffers, 16-aligned, each followed by int3 padding: running off
    // the end of one traps instead of falling into the next.
    for (c, &at) in cases.iter().zip(&calls) {
        t.resize(
            (HEADERS + t.len() + 16).next_multiple_of(16) - HEADERS,
            0xCC,
        );
        let rel = (t.len() as i64 - (at as i64 + 4)) as i32;
        t[at..at + 4].copy_from_slice(&rel.to_le_bytes());
        t.extend_from_slice(&c.code);
    }
    t.extend_from_slice(&[0xCC; 16]);

    let text_size = (HEADERS + t.len()) as u64;
    let data_off = text_size.next_multiple_of(4096);
    let mut e = Vec::with_capacity(data_off as usize + 4096);
    e.extend_from_slice(&[0x7F, b'E', b'L', b'F', 2, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    e.extend_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    e.extend_from_slice(&0x3Eu16.to_le_bytes()); // EM_X86_64
    e.extend_from_slice(&1u32.to_le_bytes());
    e.extend_from_slice(&(TEXT + HEADERS as u64).to_le_bytes()); // entry
    e.extend_from_slice(&64u64.to_le_bytes()); // phoff
    e.extend_from_slice(&0u64.to_le_bytes()); // shoff
    e.extend_from_slice(&0u32.to_le_bytes()); // flags
    for v in [64u16, 56, 3, 64, 0, 0] {
        e.extend_from_slice(&v.to_le_bytes());
    }
    let phdr = |e: &mut Vec<u8>, ty: u32, fl: u32, off: u64, va: u64, sz: u64| {
        e.extend_from_slice(&ty.to_le_bytes());
        e.extend_from_slice(&fl.to_le_bytes());
        for v in [off, va, va, sz, sz, 0x1000] {
            e.extend_from_slice(&v.to_le_bytes());
        }
    };
    phdr(&mut e, 1, 5, 0, TEXT, text_size); // PT_LOAD R+X
    phdr(&mut e, 1, 6, data_off, DATA, 4096); // PT_LOAD R+W
    phdr(&mut e, 0x6474_E551, 6, 0, 0, 0); // PT_GNU_STACK, not executable
    assert_eq!(e.len(), HEADERS);
    e.extend_from_slice(&t);
    e.resize(data_off as usize + 4096, 0);
    e
}

fn parse(out: &[u8]) -> Vec<Record> {
    let q = |r: &[u8], i: usize| u64::from_le_bytes(r[8 * i..8 * i + 8].try_into().unwrap());
    out.chunks_exact(RECORD)
        .map(|r| Record {
            index: q(r, 0),
            rax: q(r, 1),
            rsi: q(r, 2),
            rflags: q(r, 3) & ARITH_FLAGS,
            xmm0: [q(r, 4), q(r, 5)],
            xmm1: [q(r, 6), q(r, 7)],
            window: std::array::from_fn(|k| q(r, 8 + k)),
        })
        .collect()
}

/// A run of one ELF: the records it wrote, and how it ended.
struct Run {
    records: Vec<Record>,
    status: String,
    ok: bool,
    stderr: String,
}

fn run(cmd: &mut Command) -> Run {
    let out = cmd.output().expect("start the binary");
    let ok = out.status.success() && out.stdout.len().is_multiple_of(RECORD);
    Run {
        records: parse(&out.stdout),
        status: format!("{}", out.status),
        ok,
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

fn write_elf(dir: &Path, name: &str, cases: &[Case]) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    std::fs::write(&path, build_elf(cases)).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn random_case(rng: &mut Rng, code: Vec<u8>, origin: &'static str) -> Case {
    let mut bits = || match rng.below(4) {
        0 => rng.f64().to_bits(),
        1 => 0,
        _ => rng.next(),
    };
    let (rax, xmm0, xmm1) = (bits(), [bits(), bits()], [bits(), bits()]);
    let window = std::array::from_fn(|_| rng.f64());
    let a = rng.below(4) as u32;
    let b = if rng.below(2) == 0 {
        a
    } else {
        rng.next() as u32
    };
    Case {
        code,
        window,
        entry: rng.below(4) as u32,
        budget: 1 + rng.below(40),
        rax,
        xmm0,
        xmm1,
        flags_ab: (a, b),
        origin,
    }
}

/// `n` cases from checker-accepted code: about half emitter programs, the
/// rest accepted byte-level mutants, accepted prefixes of emitter programs
/// and accepted random byte strings (the last three are where a checker
/// bug would show).
fn cases(seed: u64, n: usize) -> Vec<Case> {
    let mut rng = Rng(seed);
    let mut out = Vec::with_capacity(n);
    while out.len() < n {
        let base = random_program(&mut rng);
        assert_eq!(check(&base, SLOTS), Ok(()), "emitter output rejected");
        let found = match rng.below(10) {
            // Mutants: a few in a hundred are accepted.
            0..=2 => (0..200)
                .map(|_| mutate(&base, &mut rng))
                .find(|m| *m != base && check(m, SLOTS).is_ok())
                .map(|m| (m, "mutant")),
            3 => (0..20)
                .map(|_| base[..rng.below(base.len() as u64) as usize].to_vec())
                .find(|m| check(m, SLOTS).is_ok())
                .map(|m| (m, "prefix")),
            4 => (0..20_000)
                .map(|_| {
                    let len = 1 + rng.below(24) as usize;
                    (0..len).map(|_| rng.next() as u8).collect::<Vec<u8>>()
                })
                .find(|m| check(m, SLOTS).is_ok())
                .map(|m| (m, "random")),
            _ => Some((base, "emitter")),
        };
        if let Some((code, origin)) = found {
            out.push(random_case(&mut rng, code, origin));
        }
    }
    out
}

fn same_f64(a: u64, b: u64) -> bool {
    a == b || (f64::from_bits(a).is_nan() && f64::from_bits(b).is_nan())
}

/// What our emulator predicts for `c`, as a record (low lanes only), or
/// why it could not.
fn emulated(c: &Case) -> Result<Record, &'static str> {
    let mut w = c.window;
    let mut budget = c.budget;
    let (a, b) = c.flags_ab;
    let diff = a.wrapping_sub(b);
    let mut regs = Regs {
        x0: Some(f64::from_bits(c.xmm0[0])),
        x1: Some(f64::from_bits(c.xmm1[0])),
        rax: Some(c.rax),
        flags: Some((
            diff == 0,
            (diff as u8).count_ones().is_multiple_of(2),
            a < b,
        )),
    };
    match emulate_from(&c.code, &mut w, c.entry, &mut budget, &mut regs) {
        Outcome::Ret(_) => {}
        Outcome::Undefined => return Err("emulator: undefined from known start"),
        Outcome::Fault(why) => return Err(why),
    }
    let (zf, pf, cf) = regs.flags.unwrap();
    Ok(Record {
        index: 0,
        rax: regs.rax.unwrap(),
        rsi: budget,
        rflags: (cf as u64) | (pf as u64) << 2 | (zf as u64) << 6,
        xmm0: [regs.x0.unwrap().to_bits(), 0],
        xmm1: [regs.x1.unwrap().to_bits(), 0],
        window: w.map(f64::to_bits),
    })
}

fn emulator_agrees(e: &Record, r: &Record) -> bool {
    e.rax == r.rax
        && e.rsi == r.rsi
        && e.rflags == r.rflags & 0x45
        && same_f64(e.xmm0[0], r.xmm0[0])
        && same_f64(e.xmm1[0], r.xmm1[0])
        && e.window
            .iter()
            .zip(&r.window)
            .all(|(a, b)| same_f64(*a, *b))
}

/// The loader's own result for `c`, when the program reads no leftover
/// register (otherwise the in-process start state is unknown): `eax` and
/// the window.
fn loaded(c: &Case) -> Option<(u32, [u64; SLOTS])> {
    let mut w = c.window;
    match emulate(&c.code, &mut w, c.entry, c.budget) {
        Outcome::Ret(Some(_)) => {}
        _ => return None,
    }
    let unit = Unit::new(&c.code, SLOTS).expect("checker accepted, loader declined");
    let mut w = c.window;
    let eax = unit.run(&mut w, c.entry, c.budget);
    Some((eax, w.map(f64::to_bits)))
}

#[derive(Default, Debug)]
struct Tally {
    cases: usize,
    /// Cases whose code did not come straight from the emitter.
    mutants: usize,
    model_compared: usize,
    loader_compared: usize,
    disagreements: Vec<String>,
}

fn describe(c: &Case) -> String {
    format!(
        "{} code {:02x?}\n  window {:?}\n  entry {} budget {} rax {:#x} xmm0 {:x?} xmm1 {:x?} flags cmp {:#x},{:#x}",
        c.origin, c.code, c.window, c.entry, c.budget, c.rax, c.xmm0, c.xmm1, c.flags_ab.0, c.flags_ab.1
    )
}

/// Compare one batch natively, with the emulator and the loader, and on the
/// model if `model` names an `x86-run`.
fn batch(dir: &Path, tag: &str, cases: &[Case], model: Option<&Path>, tally: &mut Tally) {
    let elf = write_elf(dir, &format!("oracle-{tag}"), cases);
    let native = run(&mut Command::new(&elf));
    let modelled = model.map(|m| run(Command::new(m).arg(&elf).env("LC_ALL", "C")));
    for (side, r) in
        std::iter::once(("native", &native)).chain(modelled.iter().map(|r| ("model", r)))
    {
        if !r.ok || r.records.len() != cases.len() {
            let k = r.records.len().min(cases.len() - 1);
            tally.disagreements.push(format!(
                "batch {tag}: {side} ended {} after {} of {} cases; next case:\n  {}\n  stderr: {}",
                r.status,
                r.records.len(),
                cases.len(),
                describe(&cases[k]),
                r.stderr.trim()
            ));
        }
    }
    for (i, c) in cases.iter().enumerate() {
        tally.cases += 1;
        tally.mutants += (c.origin != "emitter") as usize;
        let Some(n) = native.records.get(i) else {
            break;
        };
        assert_eq!(n.index, i as u64, "record order");
        let mut bad = Vec::new();
        match emulated(c) {
            Ok(e) if emulator_agrees(&e, n) => {}
            Ok(e) => bad.push(format!("emulator {e:x?}")),
            Err(why) => bad.push(format!("emulator: {why}")),
        }
        if let Some(m) = modelled.as_ref().and_then(|r| r.records.get(i)) {
            tally.model_compared += 1;
            if m != n {
                bad.push(format!("model {m:x?}"));
            }
        }
        if let Some((eax, w)) = loaded(c) {
            tally.loader_compared += 1;
            if eax != n.rax as u32 || w != n.window {
                bad.push(format!("loader eax {eax:#x} window {w:x?}"));
            }
        }
        if !bad.is_empty() {
            tally.disagreements.push(format!(
                "batch {tag} case {i}: {}\n  native {n:x?}\n  {}",
                describe(c),
                bad.join("\n  ")
            ));
        }
    }
}

fn env_or(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn scratch() -> PathBuf {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR")).join("x86-model-oracle");
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn report(t: &Tally) {
    eprintln!(
        "{} cases ({} accepted mutants, prefixes or random bytes): {} compared with the model, {} with the loader; {} disagreements",
        t.cases,
        t.mutants,
        t.model_compared,
        t.loader_compared,
        t.disagreements.len()
    );
    for d in t.disagreements.iter().take(20) {
        eprintln!("{d}\n");
    }
}

/// The wrapper ELF, run natively, agrees with the emulator and the loader.
/// Cheap; keeps the harness itself tested in the default `cargo test`.
#[test]
fn elf_harness_matches_emulator_natively() {
    let dir = scratch();
    let mut t = Tally::default();
    let all = cases(0x5851_F42D_4C95_7F2D, 300);
    for (b, chunk) in all.chunks(100).enumerate() {
        batch(&dir, &format!("native-{b}"), chunk, None, &mut t);
    }
    report(&t);
    assert!(t.disagreements.is_empty());
    assert_eq!(t.cases, 300);
    assert!(t.mutants > 80 && t.loader_compared > 150, "{t:?}");
}

/// The formal-model oracle. Needs `X86_RUN` = path to a built `x86-run`;
/// `ORACLE_CASES` (default 4000), `ORACLE_BATCH` (default 100),
/// `ORACLE_SEED` and `ORACLE_JOBS` (parallel model runs, default 2) tune it.
#[test]
#[ignore = "needs a built x86-run (X86_RUN); slow"]
fn formal_x86_model_agrees() {
    let model = PathBuf::from(std::env::var("X86_RUN").expect("set X86_RUN to the x86-run binary"));
    assert!(model.is_file(), "no x86-run at {}", model.display());
    let n = env_or("ORACLE_CASES", 4000) as usize;
    let per = env_or("ORACLE_BATCH", 100).max(1) as usize;
    let seed = env_or("ORACLE_SEED", 0x2545_F491_4F6C_DD1D);
    let jobs = env_or("ORACLE_JOBS", 2).max(1) as usize;
    let dir = scratch();
    let all = cases(seed, n);
    let chunks: Vec<&[Case]> = all.chunks(per).collect();
    let tallies: Vec<Tally> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..jobs)
            .map(|j| {
                let (chunks, dir, model) = (&chunks, &dir, &model);
                s.spawn(move || {
                    let mut t = Tally::default();
                    for (b, chunk) in chunks.iter().enumerate().skip(j).step_by(jobs) {
                        batch(dir, &format!("{seed:x}-{b}"), chunk, Some(model), &mut t);
                        eprintln!("batch {b}: {} disagreements so far", t.disagreements.len());
                    }
                    t
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let mut t = Tally::default();
    for x in tallies {
        t.cases += x.cases;
        t.mutants += x.mutants;
        t.model_compared += x.model_compared;
        t.loader_compared += x.loader_compared;
        t.disagreements.extend(x.disagreements);
    }
    report(&t);
    assert!(
        t.disagreements.is_empty(),
        "{} disagreements",
        t.disagreements.len()
    );
    assert_eq!(t.model_compared, n);
}
