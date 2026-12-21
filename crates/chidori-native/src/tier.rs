//! The translation from kernel ops ([`NOp`], whose meaning is
//! [`chidori_kspec::step`]) to templates, for both processors.
//!
//! Protocol (the same one the Cranelift tier uses): native code runs from
//! kernel pc 0, or from the back-edge target named by the entry selector,
//! and returns the index of the first op it does not implement (every
//! [`NOp::Other`] is a stub that returns its own pc; running past the last
//! op returns `code.len()`); the kernel interpreter continues from there.
//! After `budget` taken back-edges it returns `POLL | target` so safe code
//! can check the interrupt flag and re-enter at `target`. This is
//! [`chidori_kspec::run`], and the `proofs` module below proves that the
//! emitted code computes it.
//!
//! A translation bug here can produce a wrong number, never a memory
//! error: whatever bytes come out, the checker only lets through code that
//! stays inside the register window and returns within its poll budget.
//! That the numbers are right is the theorem below.
//!
//! # Why the emitted code computes the interpreter's result
//!
//! The specification is the interpreter (the idea of a verified compiler
//! whose source semantics is an interpreter that actually runs): the
//! arithmetic, comparisons and truthiness of [`chidori_kspec`] are the
//! functions the `chidori-js` kernel interpreter calls, and
//! [`chidori_kspec::step`] / [`chidori_kspec::run`] put them together into
//! one op over the register window and the tier's run protocol.
//!
//! **Theorem.** Let `code` be any program that [`emit`] translates, `w` any
//! window, `b >= 1` any budget, and `e` an entry selector the protocol
//! passes (0, or a `t` that this code returned as `POLL | t`). Run the
//! emitted bytes from offset 0 on the processor semantics of
//! [`crate::emu`] (x86-64 or arm64) with entry selector `e` and budget
//! `b`. It returns `p` exactly when `run(code, w, e, b)` is `Done(p)`, and
//! `POLL | t` exactly when it is `Poll(t)`; it leaves the same budget, and
//! every window slot holds the same `Number` (bit-identical, or both NaN).
//!
//! **Proof.** By induction over the ops `run` executes, with the invariant
//! "the processor is at the first byte of op `pc`'s code, with the
//! reference's window (slot by slot the same `Number`) and budget".
//!
//! 1. *Entry.* The code begins with `cmp_entry t; je start(t)` for each
//!    back-edge target `t != 0`, then op 0. So entry `e` reaches op `e`'s
//!    start if it is dispatched, and op 0's start otherwise, touching only
//!    the flags; `run` starts at the same pc. (The whole-program harnesses
//!    below check this for dispatched and undispatched entries.)
//! 2. *One op* (machine-checked, `proofs::{x86,a64}::*`: all sixteen
//!    [`NOp`] shapes on both processors, with every register and constant
//!    symbolic, and one harness per arithmetic op, comparison, polarity
//!    and jump target). From the op's start, with ANY window, ANY budget `>= 1`, ANY entry
//!    selector and every scratch register and flag UNDEFINED, the
//!    processor never reads an undefined register and never faults, and
//!    reaches the start of the op `step` continues at (spending one unit
//!    of budget exactly on a taken back-edge, and returning `POLL | t` when
//!    that unit was the last), or returns `pc` for [`NOp::Other`]; every
//!    window slot then holds what `step` leaves there. Because the
//!    scratch state starts undefined, an op's code depends on nothing an
//!    earlier op left in a register: the invariant is all that carries
//!    over.
//! 3. *Anywhere in any program.* The harnesses place the op at pc 1 of
//!    `[Other, op, Other, Mov]`, and try one jump target of each kind:
//!    0 (a back-edge without an entry dispatch), 1 (a back-edge to itself,
//!    with one) and 3 (forward, past the next op). The bytes reached from an
//!    op's start are its own templates, the out-of-line
//!    `spend; jz poll; jmp start(t)` stub of a conditional back-edge, and
//!    the `POLL | t` return; [`emit`] produces them the same way at every
//!    pc. They differ between positions only in jump displacements, the
//!    `pc` an [`NOp::Other`] returns, whether a target is `<= pc`, and
//!    whether it is dispatched on entry, all of which the three targets
//!    cover. No template's effect depends on
//!    its own address except a jump's, and every jump is emitted to a
//!    label whose displacement `link` sets to land on it (x86-64:
//!    `rel32 = target - (at + 4)`, which the processor adds to the end of
//!    the instruction; arm64: `imm = target - at` in words, range-checked).
//! 4. *Step.* At op `pc`, step 2 (placed by step 3) takes the processor to
//!    the start of the op `run` continues at, or to the same return. When
//!    a fused op is the last one its skip lands on the end of the
//!    program, whose code is `ret code.len()`, as `run` stops with
//!    `Done(code.len())` past the end (`whole::*::off_the_end`).
//! 5. *Values.* Step 2 is proved for an ARBITRARY function in place of the
//!    four arithmetic operations (`Uf`: Ackermann's reduction, one table
//!    shared by both sides), so it shows the code feeds the same operand
//!    bits to the same operation and stores the result in the same slot.
//!    The processor's arithmetic ([`crate::emu::Hardware`]) and the
//!    reference's ([`chidori_kspec::Ieee`]) are the same IEEE operations
//!    written with the same Rust operators, so the conclusion holds for
//!    them. Comparisons are not abstracted: the harnesses check the
//!    branch (or the materialized `1`/`0`) against
//!    [`chidori_kspec::cmp`] / [`chidori_kspec::truthy`] on every pair
//!    of doubles, NaNs and signed zeros included. The one IEEE fact used beyond that is `x * -1 == -x` up to NaN
//!    payload, for every `x` (`mul_by_minus_one_is_negation`), since `Neg`
//!    is emitted as a multiply. Across ops, operands are only known to be
//!    the same `Number`, not bit-identical: an IEEE operation or comparison
//!    maps same-`Number` operands to the same result (a NaN operand gives
//!    NaN, and otherwise the operands are bit-identical), so the
//!    invariant survives.
//!
//! The whole-program harnesses (`proofs::whole::{x86,a64}::*`) check the
//! theorem end to end on three program shapes, with any window and
//! constants, every budget up to 3 and every entry the protocol allows
//! (fixed registers, arithmetic ops and comparisons): a loop over a fused
//! op and its second half, closed by a conditional back-edge stub to a
//! dispatched entry, in both polarities; a loop closed by an
//! unconditional back-edge to pc 0 with a forward exit past an op the
//! tier leaves to the interpreter; and a comparison and a fused op
//! running off the end. (They are small because the harness code buffer
//! holds 128 bytes.)
//!
//! **What is assumed** (trusted, not proved here):
//!
//! - The processor semantics in [`crate::emu`]: for x86-64 `movsd` load
//!   and store, `addsd`/`subsd`/`mulsd`/`divsd`, `mov r64, imm64`, `movq
//!   xmm, r64`, `ucomisd` (ZF, PF, CF: 111 unordered, 100 equal, 001
//!   less, 000 greater), `sub rsi,
//!   1`, `cmp edx, imm32`, `mov eax, imm32`, `jcc` for B, AE, E, NE, BE,
//!   A, P, NP, `jmp rel32`, `ret`; for arm64 `ldr`/`str d0|d1`,
//!   `fadd`/`fsub`/`fmul`/`fdiv`, `movz`/`movk x9`, `fmov d, x9`, `fcmp`
//!   (NZCV: 0011 unordered, 0110 equal, 1000 less, 0010 greater), `subs x1, x1, #1`, `cmp w2, #imm`,
//!   `movz`/`movk w0`, `b.cond` with every condition, `b`, `ret`. They are
//!   cross-checked against the real processor (`tests/fuzz.rs`) and, for
//!   arm64, against LLVM's encodings and x86-64 run natively
//!   (`tests/a64.rs`); not proved.
//! - IEEE 754 binary64 arithmetic with round-to-nearest-even and no
//!   flush-to-zero (the MXCSR / FPCR state Linux starts a process with;
//!   nothing in the engine changes it), which is what Rust's `f64`
//!   operators compute and how CBMC models them.
//! - That the interpreter's register routing is [`chidori_kspec::step`]:
//!   the arithmetic and comparisons are shared code, but which register
//!   each op reads and writes is written twice. `chidori-js` pins the twin
//!   by running random programs of every implemented op through its
//!   kernel interpreter and through `run` (`native::tests`), and by its
//!   tier-identity tests; its `native::lower` is a field-for-field copy.
//! - The loader runs the bytes as emitted (its `unsafe`), and Kani/CBMC
//!   are sound.
//! - Under Kani, the emitters append to fixed arrays instead of `Vec`s
//!   ([`crate::store`]; the model checker cannot follow symbolic bytes
//!   through a heap buffer). The emitting code is the same; only the
//!   container differs, and its `push`, `at`, `set_at` and `len` mean
//!   what `Vec`'s do (a harness program that outgrew it would fail an
//!   assertion, not pass).
//!
//! NaN payloads are outside the theorem: ECMAScript leaves the bits of a
//! NaN implementation-defined, and Rust does not fix which NaN an
//! arithmetic operation returns, so the interpreter does not pin them
//! either. They are visible only through a byte view of a `Float64Array`
//! or `DataView`. One consequence: the interpreter's `-x` flips the sign
//! of a NaN, the tier's `x * -1` returns the NaN unchanged.
//!
//! Run the proofs with
//!
//! ```text
//! cargo kani -p chidori-native --harness tier::proofs \
//!     -Z unstable-options --cbmc-args --max-field-sensitivity-array-size 128
//! ```
//!
//! (the flag lets the model checker track the 128-byte code buffer byte
//! by byte); the harness list and times are in the `proofs` module.

use crate::asm::{Arith, Cc, Label};
use crate::store::{Slots, Store};
use chidori_kspec::{reg, Bin, Cmp, NOp, KWIN};

/// Set in the return value when the code stopped at a back-edge poll.
pub const POLL: u32 = 0x8000_0000;

/// The template emitter interface, implemented by the x86-64
/// [`crate::asm::Asm`] and the arm64 [`crate::a64::Asm`]; every method
/// appends one template with the same meaning on both.
pub trait Emitter {
    /// An empty buffer with room for about `ops` kernel ops.
    fn new() -> Self;
    fn label(&mut self) -> Label;
    fn bind(&mut self, l: Label);
    fn load0(&mut self, slot: u32);
    fn load1(&mut self, slot: u32);
    fn store0(&mut self, slot: u32);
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
    /// Byte offset of a bound label.
    fn offset(&self, l: Label) -> Option<usize>;
    fn link(&mut self) -> bool;
    fn into_code(self) -> Store<u8>;
}

macro_rules! emitter_for {
    ($t:ty) => {
        impl Emitter for $t {
            fn new() -> Self {
                <$t>::new()
            }
            fn label(&mut self) -> Label {
                <$t>::label(self)
            }
            fn bind(&mut self, l: Label) {
                <$t>::bind(self, l)
            }
            fn load0(&mut self, slot: u32) {
                <$t>::load0(self, slot)
            }
            fn load1(&mut self, slot: u32) {
                <$t>::load1(self, slot)
            }
            fn store0(&mut self, slot: u32) {
                <$t>::store0(self, slot)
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
            fn offset(&self, l: Label) -> Option<usize> {
                <$t>::offset(self, l)
            }
            fn link(&mut self) -> bool {
                <$t>::link(self)
            }
            fn into_code(self) -> Store<u8> {
                <$t>::into_code(self)
            }
        }
    };
}
emitter_for!(crate::asm::Asm);
emitter_for!(crate::a64::Asm);

fn slot(r: u16) -> u32 {
    reg(r) as u32
}

fn arith(op: Bin) -> Arith {
    match op {
        Bin::Add => Arith::Add,
        Bin::Sub => Arith::Sub,
        Bin::Mul => Arith::Mul,
        Bin::Div => Arith::Div,
    }
}

struct Emit<A> {
    a: A,
    /// one label per kernel pc, plus one past the end
    labels: Store<Label>,
    /// out-of-line `spend; jz poll; jmp target` for conditional back-edges
    stubs: Store<(Label, u16)>,
    /// poll exits, one per distinct back-edge target
    polls: Store<(u16, Label)>,
}

impl<A: Emitter> Emit<A> {
    fn poll(&mut self, t: u16) -> Label {
        for k in 0..self.polls.len() {
            let (pt, l) = self.polls.at(k);
            if pt == t {
                return l;
            }
        }
        let l = self.a.label();
        self.polls.push((t, l));
        l
    }

    /// Unconditional jump from `pc` to kernel pc `t`.
    fn jump(&mut self, pc: usize, t: u16) {
        if t as usize <= pc {
            let poll = self.poll(t);
            self.a.spend();
            self.a.jcc(Cc::E, poll);
        }
        self.a.jmp(self.labels.at(t as usize));
    }

    /// Where a conditional branch from `pc` to `t` should jump.
    fn dest(&mut self, pc: usize, t: u16) -> Label {
        if t as usize <= pc {
            let l = self.a.label();
            self.stubs.push((l, t));
            l
        } else {
            self.labels.at(t as usize)
        }
    }

    /// `xmm0 = a`, `xmm1 = b` are loaded; branch to `t` when
    /// `cmp(a, b) == if_true`, with IEEE unordered semantics (every
    /// comparison with NaN is false except `!=`).
    fn cond(&mut self, pc: usize, cmp: Cmp, if_true: bool, t: u16) {
        let d = self.dest(pc, t);
        self.cond_to(cmp, if_true, d);
    }

    /// As [`Emit::cond`], to an explicit label.
    fn cond_to(&mut self, cmp: Cmp, if_true: bool, d: Label) {
        let a = &mut self.a;
        match cmp {
            Cmp::Lt | Cmp::Le => a.cmp10(),
            _ => a.cmp01(),
        }
        match (cmp, if_true) {
            (Cmp::Lt | Cmp::Gt, true) => a.jcc(Cc::A, d),
            (Cmp::Lt | Cmp::Gt, false) => a.jcc(Cc::Be, d),
            (Cmp::Le | Cmp::Ge, true) => a.jcc(Cc::Ae, d),
            (Cmp::Le | Cmp::Ge, false) => a.jcc(Cc::B, d),
            (Cmp::Eq, true) | (Cmp::Ne, false) => {
                let skip = a.label();
                a.jcc(Cc::P, skip);
                a.jcc(Cc::E, d);
                a.bind(skip);
            }
            (Cmp::Eq, false) | (Cmp::Ne, true) => {
                a.jcc(Cc::Ne, d);
                a.jcc(Cc::P, d);
            }
        }
    }

    fn bin_rr(&mut self, op: Bin, dst: u16, x: u16, y: u16) {
        self.a.load0(slot(x));
        self.a.load1(slot(y));
        self.a.arith(arith(op));
        self.a.store0(slot(dst));
    }

    fn bin_rk(&mut self, op: Bin, dst: u16, x: u16, k: f64) {
        self.a.load0(slot(x));
        self.a.const1(k);
        self.a.arith(arith(op));
        self.a.store0(slot(dst));
    }

    fn mov(&mut self, dst: u16, src: u16) {
        self.a.load0(slot(src));
        self.a.store0(slot(dst));
    }

    /// The templates for the op at `pc`. `false` for [`NOp::Other`],
    /// which becomes a return of `pc`.
    fn op(&mut self, pc: usize, op: NOp) -> bool {
        let n = self.labels.len() - 1;
        // A fused op continues past its landing pad.
        let skip = |e: &mut Self| e.a.jmp(e.labels.at((pc + 2).min(n)));
        match op {
            NOp::Mov { dst, src } => self.mov(dst, src),
            NOp::Mov2 { d1, s1, d2, s2 } => {
                self.mov(d1, s1);
                self.mov(d2, s2);
                skip(self);
            }
            NOp::Const { dst, k } => {
                self.a.const0(k);
                self.a.store0(slot(dst));
            }
            NOp::Bin { op, dst, a, b } => self.bin_rr(op, dst, a, b),
            NOp::BinK { op, dst, a, k } => self.bin_rk(op, dst, a, k),
            NOp::AddKBr { dst, a, k, target } => {
                self.bin_rk(Bin::Add, dst, a, k);
                self.jump(pc, target);
            }
            NOp::BinAdd {
                op,
                dst,
                a,
                b,
                d2,
                a2,
                b2,
            } => {
                self.bin_rr(op, dst, a, b);
                self.bin_rr(Bin::Add, d2, a2, b2);
                skip(self);
            }
            NOp::BinKAdd {
                op,
                dst,
                a,
                k,
                d2,
                a2,
                b2,
            } => {
                self.bin_rk(op, dst, a, k);
                self.bin_rr(Bin::Add, d2, a2, b2);
                skip(self);
            }
            // `-x` as `x * -1`: exact for every input, signed zeros and
            // infinities included; a NaN stays a NaN.
            NOp::Neg { dst, src } => self.bin_rk(Bin::Mul, dst, src, -1.0),
            // Truthiness is `x != 0 && !NaN`: after comparing with zero,
            // "equal or unordered" is exactly ZF.
            NOp::BrFalsy { src, target } => {
                self.a.load0(slot(src));
                self.a.const1(0.0);
                self.a.cmp01();
                let d = self.dest(pc, target);
                self.a.jcc(Cc::E, d);
            }
            NOp::BrTruthy { src, target } => {
                self.a.load0(slot(src));
                self.a.const1(0.0);
                self.a.cmp01();
                let d = self.dest(pc, target);
                self.a.jcc(Cc::Ne, d);
            }
            // A comparison materialized as 1.0 / 0.0.
            NOp::CmpSet { cmp, dst, a, b } => {
                let (yes, end) = (self.a.label(), self.a.label());
                self.a.load0(slot(a));
                self.a.load1(slot(b));
                self.cond_to(cmp, true, yes);
                self.a.const0(0.0);
                self.a.store0(slot(dst));
                self.a.jmp(end);
                self.a.bind(yes);
                self.a.const0(1.0);
                self.a.store0(slot(dst));
                self.a.bind(end);
            }
            NOp::Br { target } => self.jump(pc, target),
            NOp::BrCmp {
                cmp,
                a,
                b,
                if_true,
                target,
            } => {
                self.a.load0(slot(a));
                self.a.load1(slot(b));
                self.cond(pc, cmp, if_true, target);
            }
            NOp::BrCmpK {
                cmp,
                a,
                k,
                if_true,
                target,
            } => {
                self.a.load0(slot(a));
                self.a.const1(k);
                self.cond(pc, cmp, if_true, target);
            }
            // Everything else hands control back to the kernel interpreter
            // at this op.
            NOp::Other => {
                self.a.ret_imm(pc as u32);
                return false;
            }
        }
        true
    }
}

/// The jump target of an op, if it has one.
fn target(op: &NOp) -> Option<u16> {
    match *op {
        NOp::Br { target }
        | NOp::AddKBr { target, .. }
        | NOp::BrCmp { target, .. }
        | NOp::BrCmpK { target, .. }
        | NOp::BrFalsy { target, .. }
        | NOp::BrTruthy { target, .. } => Some(target),
        _ => None,
    }
}

/// The emitted program: its bytes, and the byte offset at which the code
/// of each op starts (`code.len() + 1` offsets, the last one the return of
/// `code.len()`).
#[derive(Default)]
pub struct Emitted {
    pub bytes: Store<u8>,
    pub starts: Store<usize>,
}

/// Translate `code`. `None` when nothing in it is worth running natively,
/// a jump target is out of range, or a value does not fit its field.
pub fn emit<A: Emitter>(code: &[NOp]) -> Option<Emitted> {
    let mut out = Emitted::default();
    emit_into::<A>(code, &mut out).then_some(out)
}

/// [`emit`] into `out`; `false` for `None`. (The proofs below call this:
/// the model checker loses track of the bytes of a program returned
/// inside an `Option`.)
pub fn emit_into<A: Emitter>(code: &[NOp], out: &mut Emitted) -> bool {
    let n = code.len();
    if n == 0 || n > u16::MAX as usize {
        return false;
    }
    let mut a = A::new();
    let mut labels = Store::new();
    for _ in 0..=n {
        labels.push(a.label());
    }
    let mut e = Emit {
        a,
        labels,
        stubs: Store::new(),
        polls: Store::new(),
    };
    // Entry dispatch: re-entry after a poll lands on a back-edge target.
    let mut entries: Store<u16> = Store::new();
    for (pc, op) in code.iter().enumerate() {
        let Some(t) = target(op) else {
            continue;
        };
        if t as usize >= n {
            return false;
        }
        let mut seen = false;
        for k in 0..entries.len() {
            seen |= entries.at(k) == t;
        }
        if t as usize <= pc && t != 0 && !seen {
            entries.push(t);
        }
    }
    for k in 0..entries.len() {
        let t = entries.at(k);
        e.a.cmp_entry(t as u32);
        e.a.jcc(Cc::E, e.labels.at(t as usize));
    }
    let mut native_ops = 0usize;
    for (pc, &op) in code.iter().enumerate() {
        e.a.bind(e.labels.at(pc));
        native_ops += e.op(pc, op) as usize;
    }
    if native_ops == 0 {
        return false;
    }
    // Falling past the last op reports pc == len, exactly where the
    // interpreter loop would be.
    e.a.bind(e.labels.at(n));
    e.a.ret_imm(n as u32);
    let stubs = std::mem::take(&mut e.stubs);
    for k in 0..stubs.len() {
        let (l, t) = stubs.at(k);
        let poll = e.poll(t);
        e.a.bind(l);
        e.a.spend();
        e.a.jcc(Cc::E, poll);
        e.a.jmp(e.labels.at(t as usize));
    }
    let polls = std::mem::take(&mut e.polls);
    for k in 0..polls.len() {
        let (t, l) = polls.at(k);
        e.a.bind(l);
        e.a.ret_imm(POLL | t as u32);
    }
    for k in 0..e.labels.len() {
        let Some(o) = e.a.offset(e.labels.at(k)) else {
            return false;
        };
        out.starts.push(o);
    }
    let linked = e.a.link();
    out.bytes = e.a.into_code();
    linked
}

/// Translate `code` for this processor and load it over a [`KWIN`]-slot
/// window.
pub fn compile(code: &[NOp]) -> Option<crate::Unit> {
    crate::Unit::new(&emit::<crate::Asm>(code)?.bytes, KWIN)
}

/// Machine-checked correctness of the translation: the emitted code
/// computes [`chidori_kspec::step`] op by op and [`chidori_kspec::run`] as
/// a whole, on the processor semantics of [`crate::emu`]. The theorem,
/// the composition argument and the assumptions are in the module
/// documentation above. Run with
///
/// ```text
/// cargo kani -p chidori-native --harness tier::proofs \
///     -Z unstable-options --cbmc-args --max-field-sensitivity-array-size 128
/// ```
///
/// or one harness at a time with `--exact --harness <name>`. As verified
/// (Kani 0.68, CBMC 6.11; one harness per process, two to four at a time
/// on four shared cores; verification time per harness):
///
/// | harnesses (per processor) | x86-64 | arm64 |
/// |---|---|---|
/// | `mov`, `konst`, `neg`, `mov2`, `other` | 22-120 s | 37-139 s |
/// | `bin_rr::*`, `bin_rk::*` (4 ops each) | 53-62 s | 54-75 s |
/// | `bin_add::*`, `bin_k_add::*` (4 ops each) | 99-114 s | 85-119 s |
/// | `cmp_set::*` (6 comparisons) | 121-140 s | 123-167 s |
/// | `br`, `add_k_br`, `br_falsy`, `br_truthy` (3 targets each) | 28-130 s | 35-147 s |
/// | `br_cmp_*::{rr,rk}::*` (72: comparison, polarity, target) | 56-149 s | 64-183 s |
/// | `whole::*::off_the_end` | 113 s | 98 s |
/// | `whole::*::exit_loop::budget_{1,2,3}` | 134-310 s | 150-338 s |
/// | `whole::*::loop_if_{true,false}_entry_{0,1}::budget_{1,2,3}` | 60-301 s | 45-253 s |
///
/// 255 harnesses in all (111 per-op and 16 whole-program per processor,
/// and `mul_by_minus_one_is_negation`, 0.2 s), about 7.5 hours of
/// verification time. Removing the
/// `jp` of `Eq`'s branch (so that NaN would compare equal) makes
/// `x86::br_cmp_eq::rr::if_true::forward` fail in 71 s.
///
/// Making these tractable shaped the code they check (each change keeps
/// the meaning; the reasons are next to the code): emitter storage in
/// fixed arrays ([`crate::store`]); arm64 operand fields kept apart from
/// opcodes until [`crate::a64::Asm::into_code`]; emulator faults recorded
/// rather than returned, and flags packed in a byte ([`crate::emu`]);
/// [`NOp`]'s `repr(u8)` and field order; one harness per code layout; a
/// path-splitting driver (`split`); and a fixed entry and budget per
/// whole-program harness.
#[cfg(kani)]
mod proofs {
    use super::{emit_into, Emitted, Emitter, POLL};
    use crate::emu::{self, Hardware, Machine, Outcome};
    use crate::store::Slots;
    use chidori_kspec::{neg, same, step_with, Bin, Cmp, Flow, Fpu, NOp, Window, KWIN};

    /// The op under test sits at this pc of [`frame`], so that it has
    /// back-edge targets (0 and itself) and a forward one (3) past its
    /// successor.
    const PC: usize = 1;
    const N: usize = 4;

    /// The program around the op: ops the tier leaves to the interpreter,
    /// and a native op at the end so that the program translates even
    /// when the op under test is [`NOp::Other`].
    fn frame(op: NOp) -> [NOp; N] {
        [NOp::Other, op, NOp::Other, NOp::Mov { dst: 0, src: 0 }]
    }

    /// An ARBITRARY function from (operation, operand bits) to result
    /// bits, built lazily (Ackermann's reduction): each call returns a
    /// fresh value, equal to the result of any earlier call with the same
    /// operation and operand bits. The emulated processor and the
    /// reference op share one, so a harness that passes proves the
    /// machine code feeds the same operands to the same operation and
    /// puts the result in the same place as the reference, whatever the
    /// operation computes; in particular for IEEE arithmetic, which both
    /// sides compute with the same Rust operators. (Comparing two
    /// symbolic IEEE multipliers or dividers bit by bit is far beyond the
    /// SAT solver; this abstraction is what makes the proof tractable.)
    ///
    /// One fact about IEEE is kept: `x * -1` is `-x` (up to NaN payload),
    /// proved separately by `mul_by_minus_one_is_negation`, because the
    /// tier implements `Neg` that way.
    ///
    /// `CAP` bounds the calls a harness makes (both sides together); it is
    /// kept small because the model checker unrolls the consistency loop
    /// to it at every call it cannot rule out.
    struct Uf<const CAP: usize> {
        calls: [(Bin, u64, u64, u64); CAP],
        n: usize,
    }

    impl<const CAP: usize> Uf<CAP> {
        fn new() -> Self {
            Uf {
                calls: [(Bin::Add, 0, 0, 0); CAP],
                n: 0,
            }
        }
    }

    impl<const CAP: usize> Fpu for Uf<CAP> {
        fn bin(&mut self, op: Bin, a: f64, b: f64) -> f64 {
            let (a, b) = (a.to_bits(), b.to_bits());
            let r: u64 = kani::any();
            // A loop of fixed length: one over `calls[..n]` would be
            // unrolled to the global bound wherever `n` is not constant.
            for i in 0..CAP {
                let (o, x, y, z) = self.calls[i];
                if i < self.n && o == op && x == a && y == b {
                    kani::assume(r == z);
                }
            }
            if op == Bin::Mul && b == (-1.0f64).to_bits() {
                kani::assume(same(f64::from_bits(r), neg(f64::from_bits(a))));
            }
            assert!(self.n < CAP, "more calls than the table holds");
            self.calls[self.n] = (op, a, b, r);
            self.n += 1;
            f64::from_bits(r)
        }
    }

    /// The one IEEE fact [`Uf`] keeps, for every `x`: subnormals, signed
    /// zeros, infinities and NaN included.
    #[kani::proof]
    fn mul_by_minus_one_is_negation() {
        let x: f64 = kani::any();
        assert!(same(Hardware.bin(Bin::Mul, x, -1.0), neg(x)));
        kani::cover!(x.is_subnormal() && x < 0.0, "a negative subnormal");
        kani::cover!(x.is_nan(), "a NaN");
    }

    /// Calls one op makes: two per side for a fused op.
    const OP_CALLS: usize = 4;
    /// Calls a whole-program harness makes: two per loop iteration and side.
    const RUN_CALLS: usize = 12;

    /// [`emu::drive`], except that a taken conditional jump continues in
    /// a call instead of in the loop. It runs the same instructions in the
    /// same order with the same step count, so it returns what `drive`
    /// returns; but along every path the model checker follows, the
    /// program counter is a known constant, and decoding at a known offset
    /// is cheap where decoding at a symbolic one is not.
    #[allow(clippy::too_many_arguments)]
    fn split<M: Machine, F: Fpu>(
        m: &mut M,
        f: &mut F,
        code: &[u8],
        w: &mut [f64],
        budget: &mut u64,
        stop: &[usize],
        steps: u64,
        first: bool,
    ) -> Outcome {
        let mut first = first;
        for left in (0..steps).rev() {
            if !first && stop.contains(&m.pc()) {
                return Outcome::Stop(m.pc());
            }
            first = false;
            let s = m.step(f, code, w, budget);
            if let Some(o) = m.fault() {
                return o;
            }
            if let Some(o) = s.end {
                return o;
            }
            if let (Some(target), true) = (s.branch, s.taken) {
                m.set_pc(target);
                return split(m, f, code, w, budget, stop, left, false);
            }
        }
        Outcome::OutOfSteps
    }

    /// Where each op's code starts, in an array of its own. (The proofs
    /// read the emitted program out of [`Emitted`] by value, element by
    /// element; see [`crate::store`].)
    fn starts(e: &Emitted) -> [usize; N + 1] {
        assert!(e.starts.len() == N + 1);
        let mut s = [0; N + 1];
        for (i, x) in s.iter_mut().enumerate() {
            *x = e.starts.at(i);
        }
        s
    }

    /// A processor at a byte offset with an entry selector, scratch state
    /// undefined: [`emu::X86::new`] or [`emu::A64::new`].
    type New<M> = fn(usize, u32) -> M;

    fn reg() -> u16 {
        kani::any()
    }

    /// The jump targets the harnesses try, one of each kind of code a
    /// jump makes: a back-edge to 0 (a poll stub, no entry dispatch), a
    /// back-edge to the op itself (a poll stub and an entry dispatch for
    /// it), and a forward jump over the next op (neither). Positions are
    /// concrete: a symbolic choice between code layouts makes the model
    /// checker merge buffers of different lengths, which it cannot afford.
    /// Other targets of the same kind differ only in the displacement.
    const TARGETS: [u16; 3] = [0, PC as u16, 3];

    /// The per-op lemma. From the first byte of the op's code, with ANY
    /// window, ANY budget >= 1, ANY entry selector, and every scratch
    /// register and flag undefined, the emulated processor runs without
    /// reading an undefined register or faulting and, within 24
    /// instructions:
    ///
    /// - for [`Flow::Next`]`(p)` reaches the first byte of op `p`'s code,
    ///   budget untouched;
    /// - for a forward [`Flow::Jump`]`(t)` reaches op `t`'s code, budget
    ///   untouched;
    /// - for a back-edge [`Flow::Jump`]`(t)` (`t <= PC`) spends one unit of
    ///   budget and reaches op `t`'s code, or, when that unit was the last,
    ///   returns `POLL | t`;
    /// - for [`Flow::Stop`] returns `PC`;
    ///
    /// with every window slot holding what [`chidori_kspec::step`] leaves
    /// there (the same number; NaN payloads are not compared), for the
    /// arithmetic of any [`Uf`].
    fn op_lemma<A: Emitter, M: Machine>(op: NOp, new: New<M>) {
        let code = frame(op);
        let mut e = Emitted::default();
        assert!(emit_into::<A>(&code, &mut e), "the program translates");
        let mut f = Uf::<OP_CALLS>::new();
        let w0: Window = kani::any();
        let b0: u64 = kani::any();
        kani::assume(b0 >= 1);
        let (mut w, mut budget) = (w0, b0);
        let (code, len, starts) = (e.bytes.array(), e.bytes.len(), starts(&e));
        let mut m = new(starts[PC], kani::any());
        let out = split(
            &mut m,
            &mut f,
            &code[..len],
            &mut w,
            &mut budget,
            &starts,
            24,
            true,
        );
        let mut ws = w0;
        let (want, left) = match step_with(&mut f, op, PC, &mut ws) {
            Flow::Next(p) => (Outcome::Stop(starts[p.min(N)]), b0),
            Flow::Jump(t) if t > PC => (Outcome::Stop(starts[t]), b0),
            Flow::Jump(t) if b0 == 1 => (Outcome::Ret(Some(POLL | t as u32)), 0),
            Flow::Jump(t) => (Outcome::Stop(starts[t]), b0 - 1),
            Flow::Stop => (Outcome::Ret(Some(PC as u32)), b0),
        };
        assert!(out == want, "control reaches the op step says");
        assert!(budget == left, "budget spent exactly on a taken back-edge");
        for i in 0..KWIN {
            assert!(same(w[i], ws[i]), "window slot as step leaves it");
        }
        // Not vacuous: the assumptions leave runs that get here.
        kani::cover!(true, "the lemma's conclusion is reached");
    }

    /// One harness per op shape and per choice of what changes the
    /// code's layout or opcodes (jump target, comparison, polarity,
    /// arithmetic op), each a single run of the lemma: one formula for
    /// several runs costs far more than the runs one by one, and may not
    /// fit in memory. Everything else (registers, constants, the window,
    /// the budget, the entry selector) is symbolic.
    macro_rules! harness {
        ($name:ident, $op:expr) => {
            #[kani::proof]
            #[kani::unwind(34)]
            fn $name() {
                lemma($op);
            }
        };
    }

    /// `$op` with `$t` each jump target in [`TARGETS`].
    macro_rules! targets {
        ($name:ident, |$t:ident| $op:expr) => {
            mod $name {
                use super::*;

                #[kani::proof]
                #[kani::unwind(34)]
                fn to_0() {
                    let $t: u16 = TARGETS[0];
                    lemma($op);
                }

                #[kani::proof]
                #[kani::unwind(34)]
                fn to_self() {
                    let $t: u16 = TARGETS[1];
                    lemma($op);
                }

                #[kani::proof]
                #[kani::unwind(34)]
                fn forward() {
                    let $t: u16 = TARGETS[2];
                    lemma($op);
                }
            }
        };
    }

    /// `$op` with `$b` each arithmetic op.
    macro_rules! bins {
        ($name:ident, |$b:ident| $op:expr) => {
            mod $name {
                use super::*;

                #[kani::proof]
                #[kani::unwind(34)]
                fn add() {
                    let $b = Bin::Add;
                    lemma($op);
                }

                #[kani::proof]
                #[kani::unwind(34)]
                fn sub() {
                    let $b = Bin::Sub;
                    lemma($op);
                }

                #[kani::proof]
                #[kani::unwind(34)]
                fn mul() {
                    let $b = Bin::Mul;
                    lemma($op);
                }

                #[kani::proof]
                #[kani::unwind(34)]
                fn div() {
                    let $b = Bin::Div;
                    lemma($op);
                }
            }
        };
    }

    /// `$op` with `$c` each comparison.
    macro_rules! cmps {
        ($name:ident, |$c:ident| $op:expr) => {
            mod $name {
                use super::*;

                harness!(eq, {
                    let $c = Cmp::Eq;
                    $op
                });
                harness!(ne, {
                    let $c = Cmp::Ne;
                    $op
                });
                harness!(lt, {
                    let $c = Cmp::Lt;
                    $op
                });
                harness!(gt, {
                    let $c = Cmp::Gt;
                    $op
                });
                harness!(le, {
                    let $c = Cmp::Le;
                    $op
                });
                harness!(ge, {
                    let $c = Cmp::Ge;
                    $op
                });
            }
        };
    }

    macro_rules! op_harnesses {
        ($arch:ident, $asm:ty, $run:expr) => {
            mod $arch {
                use super::*;

                fn lemma(op: NOp) {
                    op_lemma::<$asm, _>(op, $run)
                }

                harness!(
                    mov,
                    NOp::Mov {
                        dst: reg(),
                        src: reg(),
                    }
                );
                harness!(
                    konst,
                    NOp::Const {
                        dst: reg(),
                        k: kani::any(),
                    }
                );
                bins!(bin_rr, |op| NOp::Bin {
                    op,
                    dst: reg(),
                    a: reg(),
                    b: reg(),
                });
                bins!(bin_rk, |op| NOp::BinK {
                    op,
                    dst: reg(),
                    a: reg(),
                    k: kani::any(),
                });
                harness!(
                    neg,
                    NOp::Neg {
                        dst: reg(),
                        src: reg(),
                    }
                );
                harness!(
                    mov2,
                    NOp::Mov2 {
                        d1: reg(),
                        s1: reg(),
                        d2: reg(),
                        s2: reg(),
                    }
                );
                bins!(bin_add, |op| NOp::BinAdd {
                    op,
                    dst: reg(),
                    a: reg(),
                    b: reg(),
                    d2: reg(),
                    a2: reg(),
                    b2: reg(),
                });
                bins!(bin_k_add, |op| NOp::BinKAdd {
                    op,
                    dst: reg(),
                    a: reg(),
                    k: kani::any(),
                    d2: reg(),
                    a2: reg(),
                    b2: reg(),
                });
                harness!(other, NOp::Other);
                cmps!(cmp_set, |cmp| NOp::CmpSet {
                    cmp,
                    dst: reg(),
                    a: reg(),
                    b: reg(),
                });
                targets!(br, |t| NOp::Br { target: t });
                targets!(add_k_br, |t| NOp::AddKBr {
                    dst: reg(),
                    a: reg(),
                    k: kani::any(),
                    target: t,
                });
                targets!(br_falsy, |t| NOp::BrFalsy {
                    src: reg(),
                    target: t,
                });
                targets!(br_truthy, |t| NOp::BrTruthy {
                    src: reg(),
                    target: t,
                });
                br_cmp_harnesses!(br_cmp_eq, Cmp::Eq);
                br_cmp_harnesses!(br_cmp_ne, Cmp::Ne);
                br_cmp_harnesses!(br_cmp_lt, Cmp::Lt);
                br_cmp_harnesses!(br_cmp_gt, Cmp::Gt);
                br_cmp_harnesses!(br_cmp_le, Cmp::Le);
                br_cmp_harnesses!(br_cmp_ge, Cmp::Ge);
            }
        };
    }

    /// `BrCmp` (`rr`) and `BrCmpK` (`rk`) with one comparison, both
    /// polarities, every target.
    macro_rules! br_cmp_harnesses {
        ($name:ident, $cmp:expr) => {
            mod $name {
                use super::*;

                mod rr {
                    use super::*;

                    targets!(if_true, |t| NOp::BrCmp {
                        cmp: $cmp,
                        a: reg(),
                        b: reg(),
                        if_true: true,
                        target: t,
                    });
                    targets!(if_false, |t| NOp::BrCmp {
                        cmp: $cmp,
                        a: reg(),
                        b: reg(),
                        if_true: false,
                        target: t,
                    });
                }

                mod rk {
                    use super::*;

                    targets!(if_true, |t| NOp::BrCmpK {
                        cmp: $cmp,
                        a: reg(),
                        k: kani::any(),
                        if_true: true,
                        target: t,
                    });
                    targets!(if_false, |t| NOp::BrCmpK {
                        cmp: $cmp,
                        a: reg(),
                        k: kani::any(),
                        if_true: false,
                        target: t,
                    });
                }
            }
        };
    }

    op_harnesses!(x86, crate::asm::Asm, emu::X86::new);
    op_harnesses!(a64, crate::a64::Asm, emu::A64::new);

    /// Whole programs, end to end: from offset 0 with entry selector
    /// `entry` (0, or a back-edge target that the run returned in a
    /// `POLL`), ANY window and budget `b0`, the emulated processor returns
    /// exactly what [`chidori_kspec::run`] says (`Done(p)` as `p`,
    /// `Poll(t)` as `POLL | t`), spends the same budget and leaves the
    /// same window. This checks, on concrete layouts, what the
    /// composition argument shows in general: the entry dispatch, op
    /// segments meeting at their starts, out-of-line back-edge stubs, poll
    /// exits, the fall-off-the-end return and the `.min(n)` clamp of a
    /// fused op's skip. The harnesses fix the entry and the budget (one
    /// harness per value): with both symbolic, every loop iteration
    /// doubles the paths, and the formula outgrows memory.
    ///
    /// The reference runs for at most `steps` ops (the harness fails if
    /// that is too few). Keep it tight: `run_with` loops, so after the
    /// first data-dependent branch its pc is symbolic, and the model
    /// checker then considers every kind of op at every further step.
    fn whole_program<A: Emitter, M: Machine>(
        code: &[NOp],
        entry: usize,
        b0: u64,
        steps: usize,
        new: New<M>,
    ) {
        let mut e = Emitted::default();
        assert!(emit_into::<A>(code, &mut e), "the program translates");
        let w0: Window = kani::any();
        let mut f = Uf::<RUN_CALLS>::new();
        let (mut w, mut budget) = (w0, b0);
        let mut m = new(0, entry as u32);
        let (bytes, len) = (e.bytes.array(), e.bytes.len());
        let out = split(
            &mut m,
            &mut f,
            &bytes[..len],
            &mut w,
            &mut budget,
            &[],
            90,
            true,
        );
        let (mut ws, mut bs) = (w0, b0);
        let want = match chidori_kspec::run_with(&mut f, code, &mut ws, entry, &mut bs, steps) {
            chidori_kspec::Exit::Done(p) => p as u32,
            chidori_kspec::Exit::Poll(t) => POLL | t as u32,
            chidori_kspec::Exit::OutOfSteps => panic!("the reference ran out of steps"),
        };
        assert!(out == Outcome::Ret(Some(want)), "returns what run says");
        assert!(budget == bs, "spends the budget run spends");
        for i in 0..KWIN {
            assert!(same(w[i], ws[i]), "window slot as run leaves it");
        }
        kani::cover!(true, "the conclusion is reached");
    }

    // The program shapes use fixed registers (with some aliasing),
    // arithmetic ops and comparisons: these harnesses are about
    // composition, which the per-op lemma already covers for every
    // register and op.

    /// A loop: a fused op with its second half as a landing pad, and a
    /// conditional back-edge (an out-of-line stub) to a dispatched entry.
    /// (Small enough for the 128-byte code buffer on both processors.)
    fn counted_loop(if_true: bool) -> [NOp; 4] {
        [
            NOp::Other,
            NOp::Mov2 {
                d1: 1,
                s1: 0,
                d2: 3,
                s2: 1,
            },
            NOp::Mov { dst: 1, src: 0 },
            NOp::BrCmp {
                cmp: Cmp::Lt,
                a: 3,
                b: 2,
                if_true,
                target: 1,
            },
        ]
    }

    /// An unconditional back-edge to pc 0 (never dispatched) behind a
    /// forward exit, and an op the tier leaves to the interpreter.
    fn exit_loop() -> [NOp; 3] {
        [
            NOp::BrTruthy { src: 1, target: 2 },
            NOp::Other,
            NOp::AddKBr {
                dst: 1,
                a: 1,
                k: kani::any(),
                target: 0,
            },
        ]
    }

    /// Ops that run off the end: a comparison, then a fused op in the
    /// last slot, whose skip is clamped to the end.
    fn off_the_end() -> [NOp; 2] {
        [
            NOp::CmpSet {
                cmp: Cmp::Eq,
                dst: 2,
                a: 0,
                b: 1,
            },
            NOp::Mov2 {
                d1: 0,
                s1: 2,
                d2: 1,
                s2: 0,
            },
        ]
    }

    /// `whole_program` with budget 1, 2 and 3: a poll on the first
    /// back-edge, on the second, and two full iterations before it. Each
    /// loop of the program shapes is two ops long, so the reference needs
    /// at most `2 * budget + 2` steps.
    macro_rules! budgets {
        ($name:ident, $asm:ty, $run:expr, $code:expr, $entry:expr) => {
            mod $name {
                use super::*;

                #[kani::proof]
                #[kani::unwind(92)]
                fn budget_1() {
                    whole_program::<$asm, _>(&$code, $entry, 1, 4, $run);
                }

                #[kani::proof]
                #[kani::unwind(92)]
                fn budget_2() {
                    whole_program::<$asm, _>(&$code, $entry, 2, 6, $run);
                }

                #[kani::proof]
                #[kani::unwind(92)]
                fn budget_3() {
                    whole_program::<$asm, _>(&$code, $entry, 3, 8, $run);
                }
            }
        };
    }

    macro_rules! program_harnesses {
        ($arch:ident, $asm:ty, $run:expr) => {
            mod $arch {
                use super::*;

                budgets!(loop_if_true_entry_0, $asm, $run, counted_loop(true), 0);
                budgets!(loop_if_true_entry_1, $asm, $run, counted_loop(true), 1);
                budgets!(loop_if_false_entry_0, $asm, $run, counted_loop(false), 0);
                budgets!(loop_if_false_entry_1, $asm, $run, counted_loop(false), 1);
                budgets!(exit_loop, $asm, $run, exit_loop(), 0);

                /// No back-edge, so any budget.
                #[kani::proof]
                #[kani::unwind(92)]
                fn off_the_end() {
                    let b: u64 = kani::any();
                    kani::assume(b >= 1);
                    whole_program::<$asm, _>(&super::off_the_end(), 0, b, 3, $run);
                }
            }
        };
    }

    mod whole {
        use super::*;
        program_harnesses!(x86, crate::asm::Asm, emu::X86::new);
        program_harnesses!(a64, crate::a64::Asm, emu::A64::new);
    }
}
