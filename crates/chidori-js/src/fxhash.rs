//! A fast, deterministic, non-cryptographic hasher for the engine's internal
//! hash tables (property maps, Map/Set backing stores).
//!
//! This is the Fx hash function (rustc's `FxHasher` algorithm — a rotate/xor/
//! multiply over 8-byte chunks), reimplemented in-tree so the engine adds no
//! dependency. It replaces `IndexMap`'s default `RandomState`/SipHash, which
//! the callgrind profiles showed costing ~49% of *all* executed instructions
//! on property-heavy code (docs/interpreter-optimization.md §15).
//!
//! Determinism: hashes are used only for bucket placement inside `IndexMap`;
//! iteration order is insertion order and lookup results are decided by `Eq`,
//! so the hash function is unobservable to JS and to the replay journal. This
//! hasher is nonetheless fully deterministic (no per-process random seed,
//! little-endian chunk reads on every platform) so bucket layout — and thus
//! allocation/probe patterns — are identical across runs by construction.
//!
//! Security trade (deliberate): SipHash's random seed defends a hash table
//! whose keys an adversary controls against collision flooding (HashDoS).
//! Property keys here come from the agent program itself, and the engine
//! already bounds runaway execution with the uncatchable op budget, so the
//! flooding attack buys an attacker nothing a plain `while(1)` loop doesn't.
//! Every production JS engine (V8, JSC, SpiderMonkey) makes the same call.

use std::hash::{BuildHasherDefault, Hasher};

use indexmap::IndexMap;

/// `IndexMap` keyed with [`FxHasher`] — drop-in for the engine's hot maps.
pub type FxIndexMap<K, V> = IndexMap<K, V, BuildHasherDefault<FxHasher>>;

const SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;

/// The rustc `FxHasher`: one rotate/xor/multiply per 8-byte chunk.
#[derive(Default)]
pub struct FxHasher {
    hash: u64,
}

impl FxHasher {
    #[inline]
    fn add_to_hash(&mut self, i: u64) {
        self.hash = (self.hash.rotate_left(5) ^ i).wrapping_mul(SEED);
    }
}

/// The little-endian value of 1 to 7 bytes, zero-extended. Two overlapping
/// fixed-width reads cover every length, where copying a variable number of
/// bytes into a buffer is a `memcpy` call: most property keys are shorter
/// than eight bytes, so that call was most of the cost of hashing one.
#[inline]
pub(crate) fn tail_le(rem: &[u8]) -> u64 {
    let n = rem.len();
    if n >= 4 {
        let lo = u32::from_le_bytes([rem[0], rem[1], rem[2], rem[3]]) as u64;
        let hi = u32::from_le_bytes([rem[n - 4], rem[n - 3], rem[n - 2], rem[n - 1]]) as u64;
        lo | hi << (8 * (n - 4))
    } else if n >= 2 {
        let lo = u16::from_le_bytes([rem[0], rem[1]]) as u64;
        let hi = u16::from_le_bytes([rem[n - 2], rem[n - 1]]) as u64;
        lo | hi << (8 * (n - 2))
    } else {
        rem[0] as u64
    }
}

/// The hash of a string's bytes as a property key (and wherever else a
/// [`crate::value::JsString`] is hashed): one value to feed the hasher
/// instead of a length and a run of chunks.
///
/// A string of at most [`KEY_WORDS_MAX`] bytes is two words — its bytes,
/// zero-padded — folded by [`key_words_hash`], so that a string stored
/// inline hashes straight from its buffer with no length-dependent reads.
/// The value depends on the bytes alone, never on how they are stored.
#[inline]
pub(crate) fn key_hash(bytes: &[u8]) -> u64 {
    let n = bytes.len();
    if n <= KEY_WORDS_MAX {
        let (w0, w1) = match bytes.split_first_chunk::<8>() {
            Some((head, rest)) => (
                u64::from_le_bytes(*head),
                if rest.is_empty() { 0 } else { tail_le(rest) },
            ),
            None => (if n == 0 { 0 } else { tail_le(bytes) }, 0),
        };
        return key_words_hash(w0, w1, n);
    }
    let mut h = n as u64;
    let mut chunks = bytes.chunks_exact(8);
    for c in &mut chunks {
        // unwrap: chunks_exact(8) yields exactly 8 bytes.
        h = (h.rotate_left(5) ^ u64::from_le_bytes(c.try_into().unwrap())).wrapping_mul(SEED);
    }
    let rem = chunks.remainder();
    if !rem.is_empty() {
        h = (h.rotate_left(5) ^ tail_le(rem)).wrapping_mul(SEED);
    }
    h
}

/// Longest string [`key_hash`] treats as two words.
pub(crate) const KEY_WORDS_MAX: usize = 14;

/// [`key_hash`] of a string of `len <= KEY_WORDS_MAX` bytes, given as its
/// first eight bytes and the rest, each little-endian and zero-padded.
#[inline]
pub(crate) fn key_words_hash(w0: u64, w1: u64, len: usize) -> u64 {
    (w0.wrapping_mul(SEED).rotate_left(5) ^ w1).wrapping_mul(SEED) ^ len as u64
}

impl Hasher for FxHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut chunks = bytes.chunks_exact(8);
        for c in &mut chunks {
            // unwrap: chunks_exact(8) yields exactly 8 bytes.
            self.add_to_hash(u64::from_le_bytes(c.try_into().unwrap()));
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            // Fold the remainder length in so "ab" and "ab\0" differ.
            self.add_to_hash(tail_le(rem) ^ (rem.len() as u64));
        }
    }
    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add_to_hash(i as u64);
    }
    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.add_to_hash(i as u64);
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add_to_hash(i as u64);
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add_to_hash(i);
    }
    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add_to_hash(i as u64);
    }
    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::hash::BuildHasher;

    fn hash_of(bytes: &[u8]) -> u64 {
        let mut h = FxHasher::default();
        h.write(bytes);
        h.finish()
    }

    #[test]
    fn deterministic_across_builders() {
        // No random state: two independent builders agree (unlike RandomState).
        let b1: BuildHasherDefault<FxHasher> = Default::default();
        let b2: BuildHasherDefault<FxHasher> = Default::default();
        assert_eq!(b1.hash_one("prototype"), b2.hash_one("prototype"));
    }

    #[test]
    fn tail_matches_a_zero_padded_copy() {
        let bytes: Vec<u8> = (1..=7u8).map(|i| i.wrapping_mul(37) | 0x80).collect();
        for n in 1..=7 {
            let mut buf = [0u8; 8];
            buf[..n].copy_from_slice(&bytes[..n]);
            assert_eq!(tail_le(&bytes[..n]), u64::from_le_bytes(buf), "length {n}");
        }
    }

    #[test]
    fn key_hash_is_content_only() {
        // The two-word form must agree with the general description for
        // every short length, and lengths either side of the cut differ.
        let bytes: Vec<u8> = (1..=40u8).map(|i| i.wrapping_mul(53) | 1).collect();
        for n in 0..=KEY_WORDS_MAX {
            let mut buf = [0u8; 16];
            buf[..n].copy_from_slice(&bytes[..n]);
            let w0 = u64::from_le_bytes(buf[..8].try_into().unwrap());
            let w1 = u64::from_le_bytes(buf[8..].try_into().unwrap());
            assert_eq!(
                key_hash(&bytes[..n]),
                key_words_hash(w0, w1, n),
                "length {n}"
            );
        }
        let all: std::collections::HashSet<u64> = (0..=40).map(|n| key_hash(&bytes[..n])).collect();
        assert_eq!(all.len(), 41);
        assert_ne!(key_hash(b"ab"), key_hash(b"ab\0"));
    }

    #[test]
    fn distinguishes_padding() {
        assert_ne!(hash_of(b"ab"), hash_of(b"ab\0"));
        assert_ne!(hash_of(b""), hash_of(b"\0"));
    }

    #[test]
    fn fx_index_map_basics() {
        let mut m: FxIndexMap<&str, i32> = FxIndexMap::default();
        m.insert("a", 1);
        m.insert("b", 2);
        assert_eq!(m.get("a"), Some(&1));
        // Insertion order is preserved regardless of hasher.
        assert_eq!(m.keys().copied().collect::<Vec<_>>(), vec!["a", "b"]);
    }
}
