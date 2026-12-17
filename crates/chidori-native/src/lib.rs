//! Template machine code for `chidori-js` numeric kernels (design phase 3a).
//!
//! Three parts, in order of trust:
//!
//! - [`asm`] — a SAFE emitter for a fixed set of x86-64 instruction
//!   templates. It only appends bytes to a `Vec<u8>`; a bug here cannot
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
#![deny(unsafe_code)]

pub mod a64;
pub mod asm;
pub mod check;
pub mod load;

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
