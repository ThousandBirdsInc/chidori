//! Template machine code for `chidori-js` numeric kernels (design phase 3a).
//!
//! Three parts, in order of trust:
//!
//! - [`asm`] — a SAFE emitter for a fixed set of x86-64 instruction
//!   templates. It only appends bytes to a buffer; a bug here cannot
//!   break memory safety because nothing it produces runs unchecked.
//! - [`check`] — a SAFE checker. It decodes a byte buffer from offset 0 and
//!   accepts it only if every instruction is one of the known templates,
//!   every memory access is an 8-byte slot inside the register window,
//!   every jump lands on an instruction boundary inside the buffer, every
//!   backward jump first spends one unit of the poll budget, the budget
//!   is only ever spent just before a jump-if-zero to a return, and control
//!   cannot run off the end; then it rechecks each instruction it marked
//!   on its own. This is the trusted part, and it is small enough to read
//!   in one sitting.
//! - [`a64`] — the same emitter and checker for arm64.
//! - [`tier`] — the translation from kernel ops ([`chidori_kspec::NOp`])
//!   to templates, shared by both processors, with the proof that the
//!   emitted code computes the kernel interpreter's result.
//! - [`emu`] — value-level emulators of both template sets: the processor
//!   semantics that proof is stated against, cross-checked against the
//!   processor by the tests.
//! - [`store`] — the buffers the emitters append to (a `Vec`, or a fixed
//!   array under the model checker).
//! - [`load`] — the ONLY `unsafe` code: map pages, copy checked bytes, flip
//!   them to read+execute, call them. It refuses anything [`check`] has not
//!   accepted, so the safe API cannot run unchecked bytes.
//!
//! What the checker's rules buy, stated as the property the loader relies
//! on: accepted code reads and writes only `window[0..slots]`, touches only
//! `rax`, `rsi`, `xmm0`, `xmm1` and flags (all caller-saved), uses no stack
//! besides the final `ret`, and returns after at most
//! `(budget + 2) × code length` instructions. This is machine-checked for
//! code of any length (up to 2^62 bytes or words), by induction on the
//! steps of an execution: see `check::proofs` and `a64::proofs`.
//!
//! Safety is about any accepted bytes. Correctness is about the bytes
//! [`tier`] emits: for every program it translates, they return what the
//! kernel interpreter's reference semantics ([`chidori_kspec::run`])
//! returns and leave the same register window, on the processor semantics
//! of [`emu`]. Machine-checked per op for every operand, composed by an
//! argument written out in [`tier`], and checked end to end on whole
//! programs; the assumptions are listed there.
#![deny(unsafe_code)]

pub mod a64;
pub mod asm;
pub mod check;
pub mod emu;
pub mod load;
pub mod store;
pub mod tier;

// `Asm` and `check` are the pair for the processor this crate is built for;
// the other architecture's pair stays reachable by module path.
#[cfg(target_arch = "aarch64")]
pub use a64::{check, Asm};
#[cfg(not(target_arch = "aarch64"))]
pub use asm::Asm;
pub use asm::{Arith, Cc, Label};
#[cfg(not(target_arch = "aarch64"))]
pub use check::check;
pub use check::CheckError;
pub use load::Unit;
