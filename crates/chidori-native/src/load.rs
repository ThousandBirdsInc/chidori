//! The loader: the only `unsafe` in the tier.
//!
//! [`Unit::new`] runs [`crate::check`] itself, so there is no safe way to
//! execute bytes the checker has not accepted. It supports x86-64 and
//! arm64 Linux and declines everywhere else.
//!
//! arm64 note: a processor may keep stale instructions cached for an
//! address. This loader never rewrites a mapping: each unit is written
//! once into fresh pages that have never been executable, and Linux
//! synchronises the instruction cache for a page when it first becomes
//! executable. The arm64 path compiles for its target and its emitter and
//! checker are tested against an emulator, but it has not been run on
//! arm64 hardware.

#[cfg(all(
    any(target_arch = "x86_64", target_arch = "aarch64"),
    target_os = "linux"
))]
#[allow(unsafe_code)]
mod imp {
    /// Checked machine code mapped read+execute.
    #[derive(Debug)]
    pub struct Unit {
        ptr: *mut libc::c_void,
        map_len: usize,
        slots: usize,
    }

    impl Unit {
        /// Check `code` against a window of `slots` registers and map it.
        /// `None` if the checker rejects it or the OS refuses the mapping.
        pub fn new(code: &[u8], slots: usize) -> Option<Unit> {
            crate::check(code, slots).ok()?;
            let map_len = code.len().next_multiple_of(4096);
            // SAFETY: a fresh private anonymous mapping; no existing memory
            // is affected. The result is checked against MAP_FAILED.
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    map_len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            if ptr == libc::MAP_FAILED {
                return None;
            }
            // SAFETY: `ptr` is a live writable mapping of `map_len >=
            // code.len()` bytes that nothing else references.
            unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), ptr.cast::<u8>(), code.len()) };
            // SAFETY: `ptr`/`map_len` are exactly the mapping made above.
            // After this the pages are never writable again (W^X).
            if unsafe { libc::mprotect(ptr, map_len, libc::PROT_READ | libc::PROT_EXEC) } != 0 {
                // SAFETY: unmapping the mapping made above, once.
                unsafe { libc::munmap(ptr, map_len) };
                return None;
            }
            Some(Unit {
                ptr,
                map_len,
                slots,
            })
        }

        /// Run from entry selector `entry` with `budget` backward jumps
        /// allowed. Returns whatever the code left in the result register; the caller
        /// must treat that as an untrusted number.
        pub fn run(&self, window: &mut [f64], entry: u32, budget: u64) -> u32 {
            assert!(window.len() >= self.slots, "window smaller than checked");
            assert!(budget >= 1, "zero budget would wrap");
            // SAFETY: `self.ptr` holds bytes `check` accepted for `slots`
            // registers: they read/write only `window[..slots]` (asserted
            // in bounds above, exclusively borrowed for the call), clobber
            // only caller-saved registers, use no stack beyond the return
            // address, and return within `budget` backward jumps.
            unsafe {
                let f: unsafe extern "C" fn(*mut f64, u64, u32) -> u32 =
                    std::mem::transmute(self.ptr);
                f(window.as_mut_ptr(), budget, entry)
            }
        }
    }

    impl Drop for Unit {
        fn drop(&mut self) {
            // SAFETY: the mapping made in `new`, unmapped exactly once; no
            // call into it can be live because `run` borrows `self`.
            unsafe { libc::munmap(self.ptr, self.map_len) };
        }
    }
}

#[cfg(not(all(
    any(target_arch = "x86_64", target_arch = "aarch64"),
    target_os = "linux"
)))]
mod imp {
    /// Unsupported target: never constructed.
    #[derive(Debug)]
    pub struct Unit(std::convert::Infallible);

    impl Unit {
        pub fn new(_code: &[u8], _slots: usize) -> Option<Unit> {
            None
        }

        pub fn run(&self, _window: &mut [f64], _entry: u32, _budget: u64) -> u32 {
            match self.0 {}
        }
    }
}

pub use imp::Unit;

#[cfg(all(test, target_arch = "x86_64", target_os = "linux"))]
mod tests {
    use super::Unit;
    use crate::asm::{Arith, Asm, Cc};

    #[test]
    fn runs_a_counting_loop_and_polls() {
        let mut a = Asm::new();
        let (top, out, poll) = (a.label(), a.label(), a.label());
        a.bind(top);
        a.load0(0);
        a.load1(2);
        a.cmp01();
        a.jcc(Cc::Ae, out);
        a.load1(1);
        a.arith(Arith::Add);
        a.store0(0);
        a.spend();
        a.jcc(Cc::E, poll);
        a.jmp(top);
        a.bind(out);
        a.ret_imm(7);
        a.bind(poll);
        a.ret_imm(0x8000_0000);
        let unit = Unit::new(&a.finish().unwrap(), 3).unwrap();

        let mut w = [0.0, 1.5, 9.0];
        assert_eq!(unit.run(&mut w, 0, 1000), 7);
        assert_eq!(w[0], 9.0);

        // Budget 4: four iterations, then the poll exit.
        let mut w = [0.0, 1.0, 1e9];
        assert_eq!(unit.run(&mut w, 0, 4), 0x8000_0000);
        assert_eq!(w[0], 4.0);

        // NaN bound: `w[0] >= NaN` is false, so only the budget stops it.
        let mut w = [0.0, 1.0, f64::NAN];
        assert_eq!(unit.run(&mut w, 0, 10), 0x8000_0000);
        assert_eq!(w[0], 10.0);
    }

    #[test]
    fn refuses_unchecked_bytes() {
        assert!(Unit::new(&[0x0F, 0x05, 0xC3], 4).is_none()); // syscall
        assert!(Unit::new(&[0xC3], 0).is_some());
    }

    #[test]
    #[should_panic(expected = "window smaller")]
    fn refuses_short_window() {
        let mut a = Asm::new();
        a.load0(3);
        a.ret_imm(0);
        let unit = Unit::new(&a.finish().unwrap(), 4).unwrap();
        unit.run(&mut [0.0; 2], 0, 1);
    }
}
