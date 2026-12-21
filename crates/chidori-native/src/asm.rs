//! Safe emitter for the instruction templates [`crate::check`] accepts.
//!
//! Calling convention of emitted code (System V x86-64):
//! `rdi` = register window (`*mut f64`), `rsi` = back-edge poll budget,
//! `edx` = entry selector; result in `eax`. Scratch: `rax`, `xmm0`, `xmm1`.

use crate::store::{Slots, Store};

/// A jump target inside one [`Asm`] buffer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Label(pub(crate) u32);

/// The four arithmetic templates (`xmm0 = xmm0 <op> xmm1`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arith {
    Add,
    Sub,
    Mul,
    Div,
}

/// Condition codes used after `ucomisd` (unsigned-style flags) or `sub`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cc {
    /// CF=1
    B = 0x2,
    /// CF=0
    Ae = 0x3,
    /// ZF=1
    E = 0x4,
    /// ZF=0
    Ne = 0x5,
    /// CF=1 or ZF=1
    Be = 0x6,
    /// CF=0 and ZF=0
    A = 0x7,
    /// PF=1 (unordered)
    P = 0xA,
    /// PF=0
    Np = 0xB,
}

/// Byte buffer plus label bookkeeping. All methods append one template.
#[derive(Default, Debug)]
pub struct Asm {
    buf: Store<u8>,
    labels: Store<Option<u32>>,
    fixups: Store<(usize, Label)>,
}

impl Asm {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append bytes one by one ([`Store`] has no block copy).
    fn put(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.buf.push(b);
        }
    }

    pub fn label(&mut self) -> Label {
        self.labels.push(None);
        Label(self.labels.len() as u32 - 1)
    }

    /// Bind `l` to the current position (the start of the next template).
    pub fn bind(&mut self, l: Label) {
        self.labels
            .set_at(l.0 as usize, Some(self.buf.len() as u32));
    }

    /// Byte offset `l` is bound to, if it is bound.
    pub fn offset(&self, l: Label) -> Option<usize> {
        self.labels.at(l.0 as usize).map(|o| o as usize)
    }

    fn disp(&mut self, slot: u32) {
        self.put(&(slot * 8).to_le_bytes());
    }

    /// `movsd xmm0, [rdi + slot*8]`
    pub fn load0(&mut self, slot: u32) {
        self.put(&[0xF2, 0x0F, 0x10, 0x87]);
        self.disp(slot);
    }

    /// `movsd xmm1, [rdi + slot*8]`
    pub fn load1(&mut self, slot: u32) {
        self.put(&[0xF2, 0x0F, 0x10, 0x8F]);
        self.disp(slot);
    }

    /// `movsd [rdi + slot*8], xmm0`
    pub fn store0(&mut self, slot: u32) {
        self.put(&[0xF2, 0x0F, 0x11, 0x87]);
        self.disp(slot);
    }

    /// `xmm0 = xmm0 <op> xmm1`
    pub fn arith(&mut self, op: Arith) {
        let b = match op {
            Arith::Add => 0x58,
            Arith::Sub => 0x5C,
            Arith::Mul => 0x59,
            Arith::Div => 0x5E,
        };
        self.put(&[0xF2, 0x0F, b, 0xC1]);
    }

    fn imm_rax(&mut self, k: f64) {
        self.put(&[0x48, 0xB8]);
        self.put(&k.to_bits().to_le_bytes());
    }

    /// `xmm0 = k` (`mov rax, imm64; movq xmm0, rax`)
    pub fn const0(&mut self, k: f64) {
        self.imm_rax(k);
        self.put(&[0x66, 0x48, 0x0F, 0x6E, 0xC0]);
    }

    /// `xmm1 = k`
    pub fn const1(&mut self, k: f64) {
        self.imm_rax(k);
        self.put(&[0x66, 0x48, 0x0F, 0x6E, 0xC8]);
    }

    /// `ucomisd xmm0, xmm1` — flags describe `xmm0 ? xmm1`.
    pub fn cmp01(&mut self) {
        self.put(&[0x66, 0x0F, 0x2E, 0xC1]);
    }

    /// `ucomisd xmm1, xmm0` — flags describe `xmm1 ? xmm0`.
    pub fn cmp10(&mut self) {
        self.put(&[0x66, 0x0F, 0x2E, 0xC8]);
    }

    fn rel32(&mut self, l: Label) {
        self.fixups.push((self.buf.len(), l));
        self.put(&[0; 4]);
    }

    /// `jcc rel32`
    pub fn jcc(&mut self, cc: Cc, l: Label) {
        self.put(&[0x0F, 0x80 | cc as u8]);
        self.rel32(l);
    }

    /// `jmp rel32`
    pub fn jmp(&mut self, l: Label) {
        self.buf.push(0xE9);
        self.rel32(l);
    }

    /// `sub rsi, 1` — spend one unit of poll budget (sets ZF at zero).
    pub fn spend(&mut self) {
        self.put(&[0x48, 0x83, 0xEE, 0x01]);
    }

    /// `mov eax, imm32; ret`
    pub fn ret_imm(&mut self, v: u32) {
        self.buf.push(0xB8);
        self.put(&v.to_le_bytes());
        self.buf.push(0xC3);
    }

    /// `cmp edx, imm32` — entry selector test.
    pub fn cmp_entry(&mut self, v: u32) {
        self.put(&[0x81, 0xFA]);
        self.put(&v.to_le_bytes());
    }

    /// Resolve labels. `None` if a used label was never bound.
    pub fn finish(mut self) -> Option<Store<u8>> {
        self.link().then_some(self.buf)
    }

    /// Resolve labels in place; `false` if a used label was never bound.
    /// [`Asm::finish`] in two steps, for the proofs in `crate::tier`: the
    /// model checker loses track of the bytes of a buffer returned inside
    /// an `Option`.
    pub fn link(&mut self) -> bool {
        for k in 0..self.fixups.len() {
            let (at, l) = self.fixups.at(k);
            let Some(target) = self.labels.at(l.0 as usize) else {
                return false;
            };
            let Ok(rel) = i32::try_from(target as i64 - (at as i64 + 4)) else {
                return false;
            };
            for (i, b) in rel.to_le_bytes().into_iter().enumerate() {
                self.buf.set_at(at + i, b);
            }
        }
        true
    }

    /// The code, after [`Asm::link`].
    pub fn into_code(self) -> Store<u8> {
        self.buf
    }
}
