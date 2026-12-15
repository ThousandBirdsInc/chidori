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
//!   backward jump first spends one unit of the poll budget, and control
//!   cannot run off the end. This is the trusted part, and it is small
//!   enough to read in one sitting.
//! - [`load`] — the ONLY `unsafe` code: map pages, copy checked bytes, flip
//!   them to read+execute, call them. It refuses anything [`check`] has not
//!   accepted, so the safe API cannot run unchecked bytes.
//!
//! What the checker's rules buy, stated as the property the loader relies
//! on: accepted code reads and writes only `window[0..slots]`, touches only
//! `rax`, `rsi`, `xmm0`, `xmm1` and flags (all caller-saved), uses no stack
//! besides the final `ret`, and returns after at most
//! `budget × code length` instructions.
#![deny(unsafe_code)]

pub mod asm;
pub mod check;
pub mod load;

pub use asm::{Arith, Asm, Cc, Label};
pub use check::{check, CheckError};
pub use load::Unit;
