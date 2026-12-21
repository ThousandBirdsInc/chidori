//! The storage the emitters append to: a `Vec` in every build but the
//! model checker's, where it is a fixed array.
//!
//! The proofs in [`crate::tier`] run the emitters on symbolic operands
//! and then decode what they wrote. The model checker follows the
//! elements of a fixed array one by one, so the bytes at known offsets
//! stay known constants; the contents of a heap buffer it treats as one
//! opaque value as soon as any element is symbolic, and decoding then
//! explores every instruction at every offset. `Fixed` has the `Vec`
//! operations the emitters use, with the same meaning, up to its
//! capacity (exceeding it is an assertion failure, not a silent
//! truncation).

#[cfg(not(kani))]
pub type Store<T> = Vec<T>;

/// Element access by value. The emitters read and write their buffers
/// only through this: for `Fixed` it goes straight to the array, where
/// indexing through `Deref` would go through a slice pointer, and the
/// model checker turns an access through a pointer into the middle of a
/// struct into a byte-level one on the whole struct, losing track of
/// every element.
pub trait Slots<T: Copy> {
    fn at(&self, i: usize) -> T;
    fn set_at(&mut self, i: usize, x: T);
}

#[cfg(not(kani))]
impl<T: Copy> Slots<T> for Vec<T> {
    #[inline]
    fn at(&self, i: usize) -> T {
        self[i]
    }
    #[inline]
    fn set_at(&mut self, i: usize, x: T) {
        self[i] = x;
    }
}

#[cfg(kani)]
pub type Store<T> = Fixed<T>;

/// The capacity of a `Fixed`: more than any harness program needs.
#[cfg(kani)]
pub const FIXED: usize = 128;

#[cfg(kani)]
#[derive(Clone, Copy, Debug)]
pub struct Fixed<T> {
    items: [T; FIXED],
    len: usize,
}

#[cfg(kani)]
impl<T: Copy + Default> Default for Fixed<T> {
    fn default() -> Self {
        Fixed {
            items: [T::default(); FIXED],
            len: 0,
        }
    }
}

#[cfg(kani)]
impl<T: Copy + Default> Fixed<T> {
    pub fn new() -> Self {
        Self::default()
    }

    /// The whole backing array, by value.
    pub fn array(&self) -> [T; FIXED] {
        self.items
    }

    pub fn push(&mut self, x: T) {
        assert!(self.len < FIXED, "a harness program outgrew `FIXED`");
        self.items[self.len] = x;
        self.len += 1;
    }
}

#[cfg(kani)]
impl<T: Copy> Slots<T> for Fixed<T> {
    fn at(&self, i: usize) -> T {
        assert!(i < self.len, "index out of bounds");
        self.items[i]
    }
    fn set_at(&mut self, i: usize, x: T) {
        assert!(i < self.len, "index out of bounds");
        self.items[i] = x;
    }
}

#[cfg(kani)]
impl<T> core::ops::Deref for Fixed<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        &self.items[..self.len]
    }
}

#[cfg(kani)]
impl<T> core::ops::DerefMut for Fixed<T> {
    fn deref_mut(&mut self) -> &mut [T] {
        &mut self.items[..self.len]
    }
}

#[cfg(kani)]
impl<'a, T> IntoIterator for &'a Fixed<T> {
    type Item = &'a T;
    type IntoIter = core::slice::Iter<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.items[..self.len].iter()
    }
}

#[cfg(kani)]
impl<T> IntoIterator for Fixed<T> {
    type Item = T;
    type IntoIter = core::iter::Take<core::array::IntoIter<T, FIXED>>;
    fn into_iter(self) -> Self::IntoIter {
        self.items.into_iter().take(self.len)
    }
}
