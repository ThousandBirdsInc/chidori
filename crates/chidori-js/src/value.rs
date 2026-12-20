//! Core value and object model for the chidori-js engine.
//!
//! Objects live on a traced heap (see [`crate::gc`]): a [`JsObject`] is a
//! plain copyable handle, and an object is reclaimed by the VM's mark-sweep
//! collector once nothing reachable refers to it. Determinism is preserved
//! because there are no program-observable finalizers (`WeakRef`/
//! `FinalizationRegistry` are denied for durable agents).
//!
//! Iteration order is deterministic and address-independent by construction:
//! ordinary property maps are insertion-ordered (`IndexMap`), and own-key
//! enumeration applies the spec ordering (integer indices ascending, then string
//! keys in insertion order, then symbols).

use indexmap::IndexMap;
use num_bigint::BigInt;
use std::cell::RefCell;
use std::fmt;
use std::rc::Rc;

/// A JS string: a sequence of UTF-16 code units (the spec's string model),
/// stored as WTF-8 bytes so lone surrogates and astral `.length`/indexing are
/// representable. The overwhelmingly common case — a string with no unpaired
/// surrogate — takes the `Utf8` arm, which is byte-identical to the old
/// `Rc<str>` model: cheap clone, `as_str()` borrows directly, zero overhead.
/// Only strings that actually contain an unpaired surrogate pay for the `Wtf8`
/// arm. See [`crate::wtf8`].
pub struct JsString(Repr);

impl Clone for JsString {
    /// An inline string is copied whole and a plain heap string bumps its
    /// count, each behind one compare of the form's tag; the two rare
    /// forms go out of line. (The derived impl switched on the form
    /// through a jump table first, and copied the inline bytes field by
    /// field.)
    #[cfg_attr(not(debug_assertions), inline(always))]
    fn clone(&self) -> JsString {
        match &self.0 {
            Repr::Inline { meta, buf } => JsString(Repr::Inline {
                meta: *meta,
                buf: *buf,
            }),
            Repr::Utf8(h) => JsString(Repr::Utf8(Rc::clone(h))),
            _ => self.clone_rare(),
        }
    }
}

// A string holds no object handle (its only interior mutability is the
// rope's flatten cache), so a native closure may capture one freely. See
// `crate::gc::NoGc` for what the bound is for.
impl std::panic::UnwindSafe for JsString {}
impl std::panic::RefUnwindSafe for JsString {}

// The explicit tag values are what gives [`Value`]'s compact layout plain
// tags. `Value` keeps its own tag in this byte's unused values; with the
// string forms numbered from 9 the nine other variants take 0..=8, in
// declaration order, so a variant's tag byte IS its discriminant (strings:
// "9 or more"). Left to itself the compiler numbers the string forms 0..=3
// and the rest 4..=12, and every test of a `Value`'s kind first has to
// undo that offset. The fields are laid out as before (tag byte, then the
// inline bytes or the pointer at its alignment): 16 bytes either way.
#[derive(Clone)]
#[repr(u8)]
enum Repr {
    /// Short well-formed UTF-8 stored inline — no allocation, no refcount,
    /// clone is a 24-byte copy. This is the overwhelming majority of strings
    /// an agent program churns through: property keys, number→string
    /// conversions, JSON keys and small values, glue-code fragments. The cap
    /// is chosen so the enum stays the same 24 bytes the `Utf8` arm forces.
    /// Interned/constant strings deliberately do NOT take this arm (see
    /// [`JsString::from_rc_str`]): they keep the shared `Rc` so the
    /// pointer-equality fast paths in `eq` keep confirming in one compare.
    /// `meta` packs the byte length (low bits) with an is-ASCII flag
    /// ([`INLINE_ASCII`], computed once at construction) so the per-code-unit
    /// hot paths (`code_unit_at`, `len_utf16`) stay O(1) without a rescan.
    Inline { meta: u8, buf: [u8; INLINE_CAP] } = 9,
    /// No unpaired surrogate: the bytes are valid UTF-8 (== the legacy model).
    /// The `Cell` caches the UTF-16 code-unit count ([`UNITS_UNKNOWN`] until
    /// first computed by `len_utf16`), so repeated `.length` reads are O(1)
    /// and — because `units == byte len` iff the string is pure ASCII —
    /// `code_unit_at` can index bytes directly on the overwhelmingly common
    /// ASCII case instead of walking the prefix per access.
    Utf8(Rc<Utf8Heap>) = 10,
    /// Contains ≥1 unpaired surrogate. `bytes` is well-formed WTF-8; `lossy`
    /// is the U+FFFD-replaced UTF-8 view that backs `as_str()` (and the host
    /// boundary); `units` is the exact UTF-16 code-unit count.
    Wtf8(Rc<Wtf8Buf>) = 11,
    /// Lazy concatenation of two WELL-FORMED strings (`Utf8`/`Rope` children
    /// only — a `Wtf8` operand takes the eager code-unit path so surrogate
    /// re-pairing stays correct). Makes the `s += chunk` build loop O(total)
    /// instead of O(total²): each `+` is one rope node; the bytes are copied
    /// exactly once, when something first observes them (`as_str`), into the
    /// one-shot `flat` cache. `bytes`/`units` are stored so `.length` and the
    /// engine's string-size guard stay O(1) without flattening.
    Rope(Rc<Rope>) = 12,
}

/// A heap string's bytes and its cached UTF-16 length, behind one thin
/// pointer so the string representation (and with it every value) stays
/// two words.
struct Utf8Heap {
    s: Rc<str>,
    units: std::cell::Cell<u32>,
}

struct Wtf8Buf {
    bytes: Box<[u8]>,
    lossy: Box<str>,
    units: u32,
}

struct Rope {
    left: JsString,
    right: JsString,
    /// Total UTF-8 byte length of the tree (children are well-formed).
    bytes: usize,
    /// Total UTF-16 code-unit length (`.length`), precomputed.
    units: usize,
    /// The flattened form, built once on first byte-level observation.
    flat: std::cell::OnceCell<Rc<str>>,
}

/// Minimum combined size before `concat` builds a rope node instead of
/// copying. Below this, an eager copy is cheaper than the node + eventual
/// flatten bookkeeping, and short-string behavior stays exactly as before.
pub(crate) const ROPE_MIN_BYTES: usize = 64;

/// Sentinel for a `Repr::Utf8` whose code-unit count has not been computed
/// yet. Safe: [`MAX_STRING_LEN`] (2^28 units) keeps every real count far
/// below `u32::MAX`.
const UNITS_UNKNOWN: u32 = u32::MAX;

/// Byte capacity of [`Repr::Inline`]: the largest inline buffer that keeps
/// the `Repr` enum at the 24 bytes the `Utf8` arm (16-byte fat `Rc<str>` +
/// 4-byte cell + tag) already forces.
const INLINE_CAP: usize = 14;

/// Bit in `Repr::Inline::meta` marking a pure-ASCII buffer (unit count ==
/// byte count, and byte index == unit index). The low bits hold the length.
const INLINE_ASCII: u8 = 0x80;

/// A short ASCII string in the inline representation, built at compile
/// time (what [`inline_repr`] builds at run time).
const fn inline_ascii(s: &str) -> JsString {
    let bytes = s.as_bytes();
    assert!(bytes.len() <= INLINE_CAP);
    let mut buf = [0u8; INLINE_CAP];
    let mut i = 0;
    while i < bytes.len() {
        assert!(bytes[i].is_ascii());
        buf[i] = bytes[i];
        i += 1;
    }
    JsString(Repr::Inline {
        meta: bytes.len() as u8 | INLINE_ASCII,
        buf,
    })
}

// The eight `typeof` names, for [`Value::typeof_value`].
const TYPEOF_UNDEFINED: JsString = inline_ascii("undefined");
const TYPEOF_OBJECT: JsString = inline_ascii("object");
const TYPEOF_BOOLEAN: JsString = inline_ascii("boolean");
const TYPEOF_NUMBER: JsString = inline_ascii("number");
const TYPEOF_STRING: JsString = inline_ascii("string");
const TYPEOF_SYMBOL: JsString = inline_ascii("symbol");
const TYPEOF_FUNCTION: JsString = inline_ascii("function");
const TYPEOF_BIGINT: JsString = inline_ascii("bigint");

/// Decode an inline `meta` byte into the byte length.
fn inline_len(meta: u8) -> usize {
    (meta & !INLINE_ASCII) as usize
}

/// A fresh `Utf8` arm with its unit count not yet computed. O(1) — callers on
/// hot paths (bytecode constant loads) must not pay a scan here.
fn utf8_repr(s: Rc<str>) -> Repr {
    Repr::Utf8(Rc::new(Utf8Heap {
        s,
        units: std::cell::Cell::new(UNITS_UNKNOWN),
    }))
}

/// The representation for freshly-built well-formed text: inline when it
/// fits, heap `Rc` otherwise.
fn well_formed_repr(s: &str) -> Repr {
    match inline_repr(s) {
        Some(r) => r,
        None => utf8_repr(Rc::from(s)),
    }
}

/// The inline representation of `s`, if it fits.
fn inline_repr(s: &str) -> Option<Repr> {
    if s.len() <= INLINE_CAP {
        let mut buf = [0u8; INLINE_CAP];
        buf[..s.len()].copy_from_slice(s.as_bytes());
        let ascii = if s.is_ascii() { INLINE_ASCII } else { 0 };
        Some(Repr::Inline {
            meta: s.len() as u8 | ascii,
            buf,
        })
    } else {
        None
    }
}

/// The inline representation of WELL-FORMED UTF-16 `units`, encoded with no
/// intermediate `String`; `None` when the UTF-8 encoding is longer than
/// [`INLINE_CAP`] bytes.
fn inline_from_units(units: &[u16]) -> Option<Repr> {
    let mut buf = [0u8; INLINE_CAP];
    let mut len = 0;
    for c in char::decode_utf16(units.iter().copied()) {
        let c = c.unwrap_or(char::REPLACEMENT_CHARACTER);
        let end = len + c.len_utf8();
        if end > INLINE_CAP {
            return None;
        }
        c.encode_utf8(&mut buf[len..end]);
        len = end;
    }
    let ascii = if buf[..len].is_ascii() {
        INLINE_ASCII
    } else {
        0
    };
    Some(Repr::Inline {
        meta: len as u8 | ascii,
        buf,
    })
}

/// Zero-allocation assembly of a short well-formed string from well-formed
/// PIECES — a flat string's bytes, ASCII digits — straight into the inline
/// representation. Nothing is re-validated piece by piece (the pieces are
/// well-formed by construction, so a `&str` round-trip per piece would only
/// re-run the UTF-8 check the inline arm cannot skip without `unsafe`); a
/// result past `INLINE_CAP` spills to one heap buffer that is validated ONCE
/// at the end. The `string + number` / `number + string` glue idiom
/// (`"item" + i`, `"[" + rec.id + "] "`) used to pay a `String` allocation
/// and free plus that re-validation per `+` for a result that was inline
/// anyway.
pub(crate) struct WfBuilder {
    buf: [u8; INLINE_CAP],
    len: usize,
    spill: Vec<u8>,
}

impl WfBuilder {
    #[inline]
    pub(crate) fn new() -> Self {
        WfBuilder {
            buf: [0u8; INLINE_CAP],
            len: 0,
            spill: Vec::new(),
        }
    }

    /// Append well-formed UTF-8 bytes (a flat string's bytes, ASCII text).
    #[inline]
    pub(crate) fn push(&mut self, bytes: &[u8]) {
        if self.spill.is_empty() {
            if self.len + bytes.len() <= INLINE_CAP {
                self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
                self.len += bytes.len();
                return;
            }
            self.spill.reserve(self.len + bytes.len() + 16);
            self.spill.extend_from_slice(&self.buf[..self.len]);
        }
        self.spill.extend_from_slice(bytes);
    }

    /// Append a Number's `ToString` (the integer fast path formats straight
    /// into the builder; everything else goes through `number_to_string`).
    #[inline]
    pub(crate) fn push_number(&mut self, n: f64) {
        if n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_992.0 {
            let mut i = n as i64; // -0.0 casts to 0: prints "0" like the spec
            if i < 0 {
                self.push(b"-");
                i = -i;
            }
            let mut digits = [0u8; 16]; // 2^53 has 16 digits
            let mut p = digits.len();
            loop {
                p -= 1;
                digits[p] = b'0' + (i % 10) as u8;
                i /= 10;
                if i == 0 {
                    break;
                }
            }
            self.push(&digits[p..]);
        } else {
            self.push(crate::vm::number_to_string(n).as_bytes());
        }
    }

    pub(crate) fn finish(self) -> JsString {
        if self.spill.is_empty() {
            let ascii = if self.buf[..self.len].is_ascii() {
                INLINE_ASCII
            } else {
                0
            };
            return JsString(Repr::Inline {
                meta: self.len as u8 | ascii,
                buf: self.buf,
            });
        }
        // One validation for the whole result. The pieces are well-formed by
        // contract; a violation (a caller passing WTF-8 bytes) degrades to the
        // lossy view rather than panicking inside the engine.
        let s = match String::from_utf8(self.spill) {
            Ok(s) => s,
            Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
        };
        JsString(utf8_repr(Rc::from(s.as_str())))
    }
}

/// Assemble an inline repr directly from well-formed UTF-8 bytes (both
/// halves come out of existing `JsString`s, so no validation is needed —
/// only the ASCII scan for the meta bit).
fn inline_from_wf_bytes(a: &[u8], b: &[u8]) -> Repr {
    let mut buf = [0u8; INLINE_CAP];
    buf[..a.len()].copy_from_slice(a);
    buf[a.len()..a.len() + b.len()].copy_from_slice(b);
    let len = a.len() + b.len();
    let ascii = if buf[..len].is_ascii() {
        INLINE_ASCII
    } else {
        0
    };
    Repr::Inline {
        meta: len as u8 | ascii,
        buf,
    }
}

/// The `&str` view of an inline buffer. Inline strings are only ever built
/// from `&str` slices (or bytes copied out of existing well-formed
/// `JsString`s), so the check cannot fail. The default build re-validates —
/// on ≤[`INLINE_CAP`] bytes that is a handful of instructions, which
/// `#![forbid(unsafe_code)]` makes the right trade — but under the `jit`
/// feature (where the crate already carries audited `unsafe`) the
/// re-validation is skipped: `as_str` on inline strings is hot enough that
/// the checks showed up at ~3% of JSON round-trips. Byte-level consumers
/// (equality, hashing, JSON quoting, concat assembly) go through
/// `wtf8_bytes` instead and skip it entirely.
fn inline_str(buf: &[u8; INLINE_CAP], meta: u8) -> &str {
    let bytes = &buf[..inline_len(meta)];
    #[cfg(feature = "jit")]
    {
        // SAFETY: every `Repr::Inline` constructor copies its bytes from a
        // `&str` or from existing well-formed `JsString` storage, and
        // `meta`'s length was set from that same slice.
        #[expect(unsafe_code, reason = "inline strings are valid UTF-8 by construction")]
        return unsafe { std::str::from_utf8_unchecked(bytes) };
    }
    #[cfg(not(feature = "jit"))]
    {
        std::str::from_utf8(bytes).expect("inline string holds valid UTF-8")
    }
}

impl Rope {
    /// Append the whole tree's bytes to `out` without recursion (a build loop
    /// makes left-leaning chains as deep as the number of appends).
    fn append_to(&self, out: &mut String) {
        let mut stack: Vec<&JsString> = vec![&self.right, &self.left];
        while let Some(part) = stack.pop() {
            match &part.0 {
                Repr::Inline { meta, buf } => out.push_str(inline_str(buf, *meta)),
                Repr::Utf8(h) => {
                    let s = &h.s;
                    out.push_str(s)
                }
                Repr::Rope(r) => match r.flat.get() {
                    Some(f) => out.push_str(f),
                    None => {
                        stack.push(&r.right);
                        stack.push(&r.left);
                    }
                },
                // Ropes are built from well-formed parts only.
                Repr::Wtf8(_) => unreachable!("rope over non-well-formed string"),
            }
        }
    }
}

impl Drop for Rope {
    /// Dismantle iteratively: dropping a chain of N appends must not recurse
    /// N deep through nested `Rc<Rope>` drops.
    fn drop(&mut self) {
        let take = |slot: &mut JsString| {
            std::mem::replace(
                slot,
                JsString(Repr::Inline {
                    meta: INLINE_ASCII,
                    buf: [0; INLINE_CAP],
                }),
            )
        };
        let mut stack = vec![take(&mut self.left), take(&mut self.right)];
        while let Some(part) = stack.pop() {
            if let Repr::Rope(r) = part.0 {
                // Only dismantle a uniquely-owned node; a shared one is kept
                // alive by its other owner and must not be gutted.
                if let Some(rope) = Rc::into_inner(r) {
                    let mut rope = rope;
                    stack.push(take(&mut rope.left));
                    stack.push(take(&mut rope.right));
                    // `rope` drops here with empty children: no recursion.
                }
            }
        }
    }
}

/// Code-unit index one past the code point starting at `i`: `i + 2` when
/// `units[i]` begins a surrogate pair, else `i + 1`. Used to step a code-unit
/// buffer by code point (the String iterator / `codePointAt`).
pub fn next_code_point_boundary(units: &[u16], i: usize) -> usize {
    if (0xD800..=0xDBFF).contains(&units[i])
        && i + 1 < units.len()
        && (0xDC00..=0xDFFF).contains(&units[i + 1])
    {
        i + 2
    } else {
        i + 1
    }
}

/// Iterator over a `JsString`'s UTF-16 code units (`s.code_units()`).
pub enum CodeUnits<'a> {
    Utf8(std::str::EncodeUtf16<'a>),
    Wtf8(crate::wtf8::Wtf8Units<'a>),
}
impl Iterator for CodeUnits<'_> {
    type Item = u16;
    #[inline]
    fn next(&mut self) -> Option<u16> {
        match self {
            CodeUnits::Utf8(it) => it.next(),
            CodeUnits::Wtf8(it) => it.next(),
        }
    }
}

impl JsString {
    /// Build from valid UTF-8 (the source of nearly every string: literals,
    /// number/JSON conversions, host input). Short text stays inline —
    /// allocation-free; longer text takes the `Utf8` arm.
    pub fn new(s: impl AsRef<str>) -> Self {
        JsString(well_formed_repr(s.as_ref()))
    }
    /// The decimal digits of `i`, assembled straight into the inline
    /// representation: at most ten ASCII digits, so there is nothing to
    /// allocate and nothing to validate.
    pub fn from_index(i: u32) -> Self {
        let mut digits = [0u8; 10];
        let mut at = digits.len();
        let mut n = i;
        loop {
            at -= 1;
            digits[at] = b'0' + (n % 10) as u8;
            n /= 10;
            if n == 0 {
                break;
            }
        }
        let len = digits.len() - at;
        let mut buf = [0u8; INLINE_CAP];
        buf[..len].copy_from_slice(&digits[at..]);
        JsString(Repr::Inline {
            meta: len as u8 | INLINE_ASCII,
            buf,
        })
    }
    /// Adopt an existing `Rc<str>` without reallocating — used for bytecode
    /// string-constant loads, which are a hot path.
    pub fn from_rc_str(s: Rc<str>) -> Self {
        JsString(utf8_repr(s))
    }
    /// Build from a UTF-16 code-unit sequence, re-pairing adjacent surrogates.
    /// Takes the `Utf8` arm when the result is well-formed.
    pub fn from_code_units(units: &[u16]) -> Self {
        if crate::wtf8::is_well_formed(units) {
            // A short result (`s[i]`, `charAt`, a few units) is encoded
            // straight into the inline representation: no `String` to
            // allocate and free on the way.
            if units.len() <= INLINE_CAP {
                if let Some(r) = inline_from_units(units) {
                    return JsString(r);
                }
            }
            // Well-formed ⇒ `from_utf16` cannot fail. The unit count is the
            // input length — record it rather than rediscovering it later
            // (inline strings recount on demand: ≤14 bytes).
            let s = String::from_utf16_lossy(units);
            if let Some(r) = inline_repr(&s) {
                return JsString(r);
            }
            JsString(Repr::Utf8(Rc::new(Utf8Heap {
                s: Rc::from(s.as_str()),
                units: std::cell::Cell::new(units.len() as u32),
            })))
        } else {
            let bytes = crate::wtf8::encode_wtf8(units);
            let lossy = crate::wtf8::to_string_lossy(&bytes);
            JsString(Repr::Wtf8(Rc::new(Wtf8Buf {
                bytes: bytes.into_boxed_slice(),
                lossy: lossy.into_boxed_str(),
                units: units.len() as u32,
            })))
        }
    }
    /// A `&str` view. For well-formed strings this is the exact contents and a
    /// free borrow; for strings holding unpaired surrogates it is the
    /// U+FFFD-replaced (lossy) view — which is precisely what every UTF-8-only
    /// consumer (the host JSON boundary) wants. Internal operations that must
    /// preserve surrogates use the code-unit API instead.
    pub fn as_str(&self) -> &str {
        match &self.0 {
            Repr::Inline { meta, buf } => inline_str(buf, *meta),
            Repr::Utf8(h) => &h.s,
            Repr::Wtf8(w) => &w.lossy,
            Repr::Rope(r) => r.flat.get_or_init(|| {
                let mut out = String::with_capacity(r.bytes);
                r.append_to(&mut out);
                Rc::from(out.as_str())
            }),
        }
    }
    /// Total byte length WITHOUT flattening a rope — the basis for the
    /// engine's string-size guard on every concatenation.
    pub fn byte_len(&self) -> usize {
        match &self.0 {
            Repr::Inline { meta, .. } => inline_len(*meta),
            Repr::Utf8(h) => {
                let s = &h.s;
                s.len()
            }
            Repr::Wtf8(w) => w.bytes.len(),
            Repr::Rope(r) => r.bytes,
        }
    }
    /// Canonical well-formed WTF-8 bytes — the basis for equality and hashing.
    /// Content comparison with a Rust string, without validating an inline
    /// string as UTF-8 first (which `as_str` must do).
    #[inline]
    pub fn is_str(&self, s: &str) -> bool {
        match &self.0 {
            Repr::Inline { meta, buf } => &buf[..inline_len(*meta)] == s.as_bytes(),
            Repr::Utf8(u) => u.s.as_bytes() == s.as_bytes(),
            _ => self.as_str() == s,
        }
    }
    pub fn wtf8_bytes(&self) -> &[u8] {
        match &self.0 {
            Repr::Inline { meta, buf } => &buf[..inline_len(*meta)],
            Repr::Utf8(h) => {
                let s = &h.s;
                s.as_bytes()
            }
            Repr::Wtf8(w) => &w.bytes,
            // A rope is well-formed UTF-8; observing its bytes flattens once.
            Repr::Rope(_) => self.as_str().as_bytes(),
        }
    }
    /// Length in UTF-16 code units (the JS `.length`). O(n) once for the
    /// `Utf8` arm, then served from the per-handle cache — an `s.length`
    /// read in a loop condition must not rescan the string per iteration.
    pub fn len_utf16(&self) -> usize {
        match &self.0 {
            // ≤14 bytes: recounting beats carrying a cache. Pure-ASCII (the
            // common case) short-circuits to the byte length.
            Repr::Inline { meta, buf } => {
                if *meta & INLINE_ASCII != 0 {
                    inline_len(*meta)
                } else {
                    inline_str(buf, *meta).chars().map(|c| c.len_utf16()).sum()
                }
            }
            Repr::Utf8(h) => {
                let (s, units) = (&h.s, &h.units);
                let cached = units.get();
                if cached != UNITS_UNKNOWN {
                    return cached as usize;
                }
                let n: usize = s.chars().map(|c| c.len_utf16()).sum();
                units.set(n as u32);
                n
            }
            Repr::Wtf8(w) => w.units as usize,
            Repr::Rope(r) => r.units,
        }
    }
    /// The UTF-16 code unit at index `i`, or `None` if out of range. O(1) for
    /// pure-ASCII strings (unit count == byte count ⇔ every unit is one
    /// ASCII byte); O(i) otherwise. The `charCodeAt`-class builtins loop over
    /// this, so the ASCII case must not walk the prefix per call.
    pub fn code_unit_at(&self, i: usize) -> Option<u16> {
        match &self.0 {
            Repr::Inline { meta, buf } if *meta & INLINE_ASCII != 0 => {
                buf[..inline_len(*meta)].get(i).map(|&b| b as u16)
            }
            Repr::Utf8(h) if h.units.get() as usize == h.s.len() => {
                let s = &h.s;
                s.as_bytes().get(i).map(|&b| b as u16)
            }
            Repr::Rope(r) if r.units == r.bytes => {
                self.as_str().as_bytes().get(i).map(|&b| b as u16)
            }
            _ => self.code_units().nth(i),
        }
    }
    /// Iterate the UTF-16 code units.
    pub fn code_units(&self) -> CodeUnits<'_> {
        match &self.0 {
            Repr::Inline { meta, buf } => CodeUnits::Utf8(inline_str(buf, *meta).encode_utf16()),
            Repr::Utf8(h) => {
                let s = &h.s;
                CodeUnits::Utf8(s.encode_utf16())
            }
            Repr::Wtf8(w) => CodeUnits::Wtf8(crate::wtf8::decode_units(&w.bytes)),
            Repr::Rope(_) => CodeUnits::Utf8(self.as_str().encode_utf16()),
        }
    }
    /// The string's bytes when every code unit is one ASCII byte (so byte
    /// offsets ARE code-unit offsets), `None` otherwise.
    pub fn ascii_bytes(&self) -> Option<&[u8]> {
        match &self.0 {
            Repr::Inline { meta, buf } if *meta & INLINE_ASCII != 0 => {
                Some(&buf[..inline_len(*meta)])
            }
            Repr::Inline { .. } | Repr::Wtf8(_) => None,
            // Well-formed UTF-8 has as many code units as bytes exactly
            // when it is pure ASCII.
            Repr::Utf8(_) | Repr::Rope(_) => {
                let bytes = self.wtf8_bytes();
                (self.len_utf16() == bytes.len()).then_some(bytes)
            }
        }
    }
    /// Collect the UTF-16 code units (the regexp / split boundary).
    pub fn to_utf16_vec(&self) -> Vec<u16> {
        // An inline ASCII string's units are its bytes: no need to validate
        // the buffer as UTF-8 just to decode it again.
        if let Repr::Inline { meta, buf } = &self.0 {
            if *meta & INLINE_ASCII != 0 {
                return buf[..inline_len(*meta)]
                    .iter()
                    .map(|&b| u16::from(b))
                    .collect();
            }
        }
        self.code_units().collect()
    }
    /// Split into code points — combining surrogate pairs — each as a
    /// `JsString` of its 1–2 code units. This is the String iterator's
    /// granularity (`for..of`, spread, `[...s]`): code-point-wise, but a lone
    /// surrogate is preserved as a single one-unit string (not U+FFFD).
    pub fn code_point_strings(&self) -> Vec<JsString> {
        let units = self.to_utf16_vec();
        let mut out = Vec::new();
        let mut i = 0;
        while i < units.len() {
            let end = next_code_point_boundary(&units, i);
            out.push(JsString::from_code_units(&units[i..end]));
            i = end;
        }
        out
    }
    /// `true` if the string contains no unpaired surrogate.
    pub fn is_well_formed(&self) -> bool {
        !matches!(self.0, Repr::Wtf8(_))
    }
    /// Replace every unpaired surrogate with U+FFFD (`String.prototype.toWellFormed`).
    pub fn to_well_formed(&self) -> JsString {
        match &self.0 {
            Repr::Wtf8(w) => JsString::new(&*w.lossy),
            _ => self.clone(),
        }
    }
    /// The borrowed UTF-8 view IF this is a plain (non-rope, well-formed)
    /// string — O(1), never flattens a rope. `None` for ropes and WTF-8.
    pub fn as_flat_utf8(&self) -> Option<&str> {
        match &self.0 {
            Repr::Inline { meta, buf } => Some(inline_str(buf, *meta)),
            Repr::Utf8(h) => {
                let s = &h.s;
                Some(s)
            }
            _ => None,
        }
    }

    /// The bytes of a flat WELL-FORMED string (inline or heap UTF-8) without
    /// the `&str` round-trip — for [`WfBuilder`] pieces, where the inline
    /// arm's UTF-8 re-validation would be pure overhead. `None` for WTF-8
    /// and ropes.
    #[inline]
    pub(crate) fn flat_wf_bytes(&self) -> Option<&[u8]> {
        match &self.0 {
            Repr::Inline { meta, buf } => Some(&buf[..inline_len(*meta)]),
            Repr::Utf8(h) => {
                let s = &h.s;
                Some(s.as_bytes())
            }
            _ => None,
        }
    }

    /// The flat UTF-8 view of a well-formed string, FLATTENING a rope on
    /// first use (the copy is cached in the rope node, so repeated calls —
    /// a kernel's per-access reads — are O(1)). `None` for WTF-8 strings.
    pub fn flatten_utf8(&self) -> Option<&str> {
        match &self.0 {
            Repr::Inline { meta, buf } => Some(inline_str(buf, *meta)),
            Repr::Utf8(h) => {
                let s = &h.s;
                Some(s)
            }
            Repr::Rope(_) => Some(self.as_str()),
            Repr::Wtf8(_) => None,
        }
    }

    /// Concatenate, preserving code units. Two well-formed strings concatenate
    /// as plain UTF-8; otherwise we route through code units so a high+low
    /// surrogate straddling the boundary re-pairs into one astral code point.
    pub fn concat(&self, other: &JsString) -> JsString {
        match (&self.0, &other.0) {
            // Both sides well-formed: O(1) rope node once the result is big
            // enough to matter; eager copy below the threshold (small-string
            // behavior unchanged, no node overhead). This turns the
            // `s += chunk` build loop from O(total²) into O(total).
            (
                Repr::Inline { .. } | Repr::Utf8(..) | Repr::Rope(_),
                Repr::Inline { .. } | Repr::Utf8(..) | Repr::Rope(_),
            ) => {
                let (lb, rb) = (self.byte_len(), other.byte_len());
                if lb == 0 {
                    return other.clone();
                }
                if rb == 0 {
                    return self.clone();
                }
                if lb + rb <= INLINE_CAP {
                    // Small + small: assemble inline from the raw well-formed
                    // bytes — no heap, no UTF-8 revalidation.
                    return JsString(inline_from_wf_bytes(self.wtf8_bytes(), other.wtf8_bytes()));
                }
                if lb + rb >= ROPE_MIN_BYTES {
                    // `len_utf16` is O(1) for a rope child (stored), so the
                    // accumulator side of a build loop never rescans.
                    return JsString(Repr::Rope(Rc::new(Rope {
                        bytes: lb + rb,
                        units: self.len_utf16() + other.len_utf16(),
                        left: self.clone(),
                        right: other.clone(),
                        flat: std::cell::OnceCell::new(),
                    })));
                }
                let mut s = String::with_capacity(lb + rb);
                s.push_str(self.as_str());
                s.push_str(other.as_str());
                JsString(utf8_repr(Rc::from(s.as_str())))
            }
            _ => {
                let mut units = self.to_utf16_vec();
                units.extend(other.code_units());
                JsString::from_code_units(&units)
            }
        }
    }
}

impl PartialEq for JsString {
    /// The inline-vs-inline case — short property names, which is nearly
    /// every key compare of a shape walk — is decided here, in the caller;
    /// everything else goes out of line.
    #[cfg_attr(not(debug_assertions), inline(always))]
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Repr::Inline { meta: a, buf: ab }, Repr::Inline { meta: b, buf: bb }) => {
                inline_eq(*a, ab, *b, bb)
            }
            _ => self.eq_general(other),
        }
    }
}

/// Whether two inline strings are equal: the 14 buffer bytes compared as
/// two overlapping words (bytes 0..8 and 6..14) with no branch between
/// them, and the `meta` bytes. Buffers are zero past their length (see
/// [`JsString::eq_general`]), so this is content equality. Comparing the
/// arrays with `==` splits them 8 + 6 and assembles the six-byte tail from
/// two loads, a shift and a mask on each side.
#[inline(always)]
fn inline_eq(a: u8, ab: &[u8; INLINE_CAP], b: u8, bb: &[u8; INLINE_CAP]) -> bool {
    #[inline(always)]
    fn words(buf: &[u8; INLINE_CAP]) -> (u64, u64) {
        match (buf.split_first_chunk::<8>(), buf.split_last_chunk::<8>()) {
            (Some((lo, _)), Some((_, hi))) => (u64::from_le_bytes(*lo), u64::from_le_bytes(*hi)),
            // `INLINE_CAP` is at least 8.
            _ => (0, 0),
        }
    }
    let (a0, a1) = words(ab);
    let (b0, b1) = words(bb);
    (a == b) & (((a0 ^ b0) | (a1 ^ b1)) == 0)
}

impl JsString {
    /// Whether two strings both stored inline are equal; `None` when
    /// either is stored another way (and `==` has more to do).
    #[cfg_attr(not(debug_assertions), inline(always))]
    pub(crate) fn eq_if_inline(&self, other: &Self) -> Option<bool> {
        match (&self.0, &other.0) {
            (Repr::Inline { meta: a, buf: ab }, Repr::Inline { meta: b, buf: bb }) => {
                Some(inline_eq(*a, ab, *b, bb))
            }
            _ => None,
        }
    }

    /// [`Clone`] for the forms it does not handle inline.
    #[inline(never)]
    fn clone_rare(&self) -> JsString {
        JsString(self.0.clone())
    }

    #[inline(never)]
    fn eq_general(&self, other: &Self) -> bool {
        // Pointer-equality fast path: strings are shared by `Rc`, and the hot
        // comparisons (property-map probes against bytecode-constant keys)
        // usually compare a clone of the very same allocation. Content equality
        // is unchanged — `ptr_eq` can only confirm, never deny.
        match (&self.0, &other.0) {
            // Two inline strings compare EXACTLY as fixed-size buffers: every
            // `Repr::Inline` constructor starts from a zeroed buffer, so the
            // bytes past `len` are always zero and whole-buffer equality is
            // content equality (equal bytes force equal `meta` too — the
            // length and ASCII bit both derive from the bytes). The
            // constant-size compare inlines to a few wide loads where the
            // general slice path calls `memcmp` — this pair dominates the
            // property-key and for-in-key compares of glue code.
            (Repr::Inline { meta: a, buf: ab }, Repr::Inline { meta: b, buf: bb }) => {
                inline_eq(*a, ab, *b, bb)
            }
            (Repr::Utf8(a), Repr::Utf8(b)) if Rc::ptr_eq(&a.s, &b.s) => true,
            (Repr::Wtf8(a), Repr::Wtf8(b)) if Rc::ptr_eq(a, b) => true,
            (Repr::Rope(a), Repr::Rope(b)) if Rc::ptr_eq(a, b) => true,
            // Length mismatch decides without touching bytes — and without
            // flattening a rope operand.
            _ if self.byte_len() != other.byte_len() => false,
            _ => self.wtf8_bytes() == other.wtf8_bytes(),
        }
    }
}
impl Eq for JsString {}
impl std::hash::Hash for JsString {
    /// One word per string ([`crate::fxhash::key_hash`] of its bytes). The
    /// inline case — most computed property keys — is two loads from the
    /// buffer, done in the caller; the heap cases go out of line.
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        state.write_u64(self.key_hash());
    }
}

impl JsString {
    /// A word that is equal for two strings that are [`Self::same_stored`]:
    /// the bytes of an inline string, the address of a plain heap string's
    /// bytes. `None` for the two rare forms.
    #[inline(always)]
    pub(crate) fn stored_word(&self) -> Option<u64> {
        match &self.0 {
            Repr::Inline { meta, buf } => {
                let (lo, hi) = match (buf.split_first_chunk::<8>(), buf.split_last_chunk::<8>()) {
                    (Some((lo, _)), Some((_, hi))) => {
                        (u64::from_le_bytes(*lo), u64::from_le_bytes(*hi))
                    }
                    // `INLINE_CAP` is at least 8.
                    _ => (0, 0),
                };
                Some(lo ^ hi.rotate_left(29) ^ u64::from(*meta))
            }
            Repr::Utf8(h) => Some(Rc::as_ptr(&h.s).cast::<u8>() as usize as u64),
            _ => None,
        }
    }

    /// Whether two strings are the same without reading heap bytes: equal
    /// inline strings, or two handles on one heap string. Equal strings
    /// that are stored apart are NOT the same here; it is the test of a
    /// cache that holds one of the two.
    #[inline(always)]
    pub(crate) fn same_stored(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Repr::Inline { meta: a, buf: ab }, Repr::Inline { meta: b, buf: bb }) => {
                inline_eq(*a, ab, *b, bb)
            }
            (Repr::Utf8(a), Repr::Utf8(b)) => Rc::ptr_eq(&a.s, &b.s),
            _ => false,
        }
    }

    /// The hash of the string's bytes: equal for equal strings, however
    /// each is stored.
    #[inline]
    pub(crate) fn key_hash(&self) -> u64 {
        match &self.0 {
            Repr::Inline { meta, buf } => {
                // The buffer is zero past the length, so its two halves are
                // already the padded words.
                let [a0, a1, a2, a3, a4, a5, a6, a7, b0, b1, b2, b3, b4, b5] = *buf;
                crate::fxhash::key_words_hash(
                    u64::from_le_bytes([a0, a1, a2, a3, a4, a5, a6, a7]),
                    u64::from_le_bytes([b0, b1, b2, b3, b4, b5, 0, 0]),
                    inline_len(*meta),
                )
            }
            _ => self.key_hash_heap(),
        }
    }

    #[inline(never)]
    fn key_hash_heap(&self) -> u64 {
        crate::fxhash::key_hash(self.wtf8_bytes())
    }
}

const _: () = assert!(INLINE_CAP == crate::fxhash::KEY_WORDS_MAX);
impl fmt::Debug for JsString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.as_str())
    }
}
impl From<&str> for JsString {
    fn from(s: &str) -> Self {
        JsString::new(s)
    }
}
impl From<String> for JsString {
    fn from(s: String) -> Self {
        JsString(well_formed_repr(s.as_str()))
    }
}

/// Symbol identity is by pointer (each `Symbol()` is unique). Well-known symbols
/// are allocated once in the realm and shared.
#[derive(Clone)]
pub struct JsSymbol(pub Rc<SymbolData>);

pub struct SymbolData {
    pub description: Option<Rc<str>>,
    /// Stable identifier for deterministic ordering / debugging.
    pub id: u64,
}

impl JsSymbol {
    pub fn description(&self) -> Option<&str> {
        self.0.description.as_deref()
    }
}
impl PartialEq for JsSymbol {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for JsSymbol {}
impl std::hash::Hash for JsSymbol {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (Rc::as_ptr(&self.0) as usize).hash(state)
    }
}
impl fmt::Debug for JsSymbol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Symbol({:?})", self.0.description)
    }
}

/// A handle to a JS object on a VM's traced heap. The handle is a plain
/// reference to the object's heap slot: copying it is free and does no
/// counting, and `==` is slot identity. A slot is reclaimed by the tracing
/// collector ([`crate::gc`]) once nothing reachable from the VM's roots
/// refers to it, so a handle kept anywhere the collector cannot see — a
/// native closure capture, host state — must be held through
/// [`crate::gc::Rooted`].
#[derive(Clone, Copy)]
pub struct JsObject(pub(crate) &'static crate::gc::GcBox);

impl JsObject {
    /// Allocate an object that belongs to no VM heap yet. It is never
    /// collected until a VM adopts it with [`crate::vm::Vm::track_object`];
    /// engine code allocates through [`crate::vm::Vm::alloc`] instead.
    pub fn new(data: ObjectData) -> Self {
        crate::gc::alloc_unowned(data)
    }
    pub fn ordinary(proto: Option<JsObject>) -> Self {
        JsObject::new(ObjectData::new(proto, Internal::Ordinary))
    }
    #[inline]
    pub fn borrow(&self) -> std::cell::Ref<'_, ObjectData> {
        debug_assert!(self.0.is_live(), "use of a collected object");
        self.0.cell.borrow()
    }
    #[inline]
    pub fn borrow_mut(&self) -> std::cell::RefMut<'_, ObjectData> {
        debug_assert!(self.0.is_live(), "use of a collected object");
        self.0.cell.borrow_mut()
    }
    /// Slot identity (same heap object). Basis of the inline caches'
    /// holder verification.
    #[inline]
    /// True once the collector (or `Vm::dispose`) has reclaimed this
    /// object's slot. A diagnostic probe: the slot may later be reused, after
    /// which a stale handle reads as live again.
    pub fn is_collected(&self) -> bool {
        !self.0.is_live()
    }
    pub fn ptr_eq(&self, other: &JsObject) -> bool {
        std::ptr::eq(self.0, other.0)
    }
    #[inline]
    pub fn ptr_id(&self) -> usize {
        std::ptr::from_ref(self.0) as usize
    }
    #[inline]
    pub fn same(&self, other: &JsObject) -> bool {
        std::ptr::eq(self.0, other.0)
    }
}
impl PartialEq for JsObject {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.0, other.0)
    }
}
impl Eq for JsObject {}
impl fmt::Debug for JsObject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "JsObject@{:x}", self.ptr_id())
    }
}

// One definition, two layouts. With the `jit` feature the primitive
// representation (RFC 2195: tag byte + union of C-laid-out variant structs)
// pins what compiled code reads: the tag at byte 0 (`Value::JIT_NUMBER_TAG`)
// and a `Number`'s f64 payload at its natural alignment
// (`Value::JIT_NUMBER_PAYLOAD_OFFSET`); that costs a separate tag word, so a
// value is 32 bytes. Without it the compiler is free to keep the tag in the
// string representation's spare tag values, and a value is 24 bytes: every
// register move, property slot and array element is a quarter smaller.
macro_rules! value_enum {
    ($( $(#[$doc:meta])* $name:ident $( ( $ty:ty ) )? = $n:literal ),* $(,)?) => {
        /// A JS value. `Clone` is cheap for all variants (scalars, handle
        /// copies, or `Rc` bumps); see the hand-written impl below.
        #[cfg(feature = "jit")]
        #[repr(u8)]
        pub enum Value { $( $(#[$doc])* $name $( ( $ty ) )? = $n ),* }
        /// A JS value. `Clone` is cheap for all variants (scalars, handle
        /// copies, or `Rc` bumps); see the hand-written impl below.
        #[cfg(not(feature = "jit"))]
        pub enum Value { $( $(#[$doc])* $name $( ( $ty ) )? ),* }
    };
}
// The order below is the compact (non-`jit`) layout's tag values, 0..=8,
// with the string forms after them at 9..=12 (see `Repr`). It is chosen so
// that the questions asked on every register read and write are one
// unsigned compare of the tag byte each:
//   - tag < 3: a handle, a number or a boolean. Cloning is a 16-byte copy
//     ([`Value::clone`]).
//   - tag < 7: owns no reference count ([`Value::may_be_counted`], tested
//     on every register write, is the complement).
// The `jit` layout's tags are the explicit numbers and do not depend on the
// order.
value_enum! {
    Object(JsObject) = 6,
    Number(f64) = 3,
    Bool(bool) = 2,
    Null = 1,
    Undefined = 0,
    /// Array hole (elision): the slot in a dense `Internal::Array` for a missing
    /// index, e.g. index 1 of `[0, , 2]`. `HasProperty` is false at a hole and
    /// the iteration/own-key machinery skips it; reading it yields `undefined`
    /// (via the prototype chain). It never escapes into user-observable values.
    Hole = 9,
    /// Temporal Dead Zone marker: the value stored in a `let`/`const`/`class`
    /// cell after hoisting but before its initializer runs. Reading it (via
    /// `LoadCell`/`LoadUpvalue`) throws a `ReferenceError`; it never escapes into
    /// user-observable positions.
    Uninitialized = 8,
    Symbol(JsSymbol) = 5,
    /// The BigInt primitive (arbitrary precision).
    BigInt(Rc<BigInt>) = 7,
    String(JsString) = 4,
}

/// A value an interpreter op moved out of a register and will let go of
/// when the op ends. Dropping it releases a string/symbol/bigint and does
/// nothing for anything else — the same rule as [`Value::put`] — so the
/// usual case (a number, a boolean, an object handle) costs a tag test
/// rather than an out-of-line drop call.
pub struct Taken(std::mem::ManuallyDrop<Value>);

impl Taken {
    #[cfg_attr(not(debug_assertions), inline(always))]
    pub fn new(v: Value) -> Taken {
        Taken(std::mem::ManuallyDrop::new(v))
    }
}

impl std::ops::Deref for Taken {
    type Target = Value;
    #[cfg_attr(not(debug_assertions), inline(always))]
    fn deref(&self) -> &Value {
        &self.0
    }
}

impl Drop for Taken {
    #[cfg_attr(not(debug_assertions), inline(always))]
    fn drop(&mut self) {
        if self.0.may_be_counted() {
            let v = std::mem::replace(&mut self.0, std::mem::ManuallyDrop::new(Value::Undefined));
            Value::discard(std::mem::ManuallyDrop::into_inner(v));
        }
    }
}

/// Reads the number `std::mem::discriminant` hashes: for the compact layout
/// the variant's position in the declaration, which is also its tag byte.
#[cfg(not(feature = "jit"))]
struct DiscriminantProbe(u64);

#[cfg(not(feature = "jit"))]
impl std::hash::Hasher for DiscriminantProbe {
    #[inline(always)]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline(always)]
    fn write(&mut self, _bytes: &[u8]) {}
    #[inline(always)]
    fn write_isize(&mut self, i: isize) {
        self.0 = i as u64;
    }
    #[inline(always)]
    fn write_u8(&mut self, i: u8) {
        self.0 = u64::from(i);
    }
}

impl Clone for Value {
    /// Objects, numbers and booleans are one 16-byte copy behind one
    /// compare of the tag; `null` is one more compare and a short string
    /// (stored inline) two more, ending in the same copy; only the rest
    /// take the call. (Answering `undefined` and the two markers here as
    /// well, in one arm with `null`, makes every clone decode the tag
    /// first: three instructions more on each, measured.)
    ///
    /// A `match` alone cannot say that: its arms for the three payload
    /// variants compile to the same copy, but stay three arms of a switch
    /// (a table jump, after decoding the tag). Testing [`Value::kind_hint`]
    /// first hands the optimizer a range instead: inside `hint < 3` the
    /// inner `match` has only identical arms left and folds away. The hint
    /// only chooses which `match` runs; each one is complete by itself, so
    /// the result is right whatever the hint says.
    #[cfg(not(feature = "jit"))]
    #[cfg_attr(not(debug_assertions), inline(always))]
    fn clone(&self) -> Value {
        let hint = self.kind_hint();
        if hint < 3 {
            match self {
                Value::Object(o) => Value::Object(*o),
                Value::Number(n) => Value::Number(*n),
                Value::Bool(b) => Value::Bool(*b),
                _ => self.clone_counted(),
            }
        } else if hint < 4 {
            match self {
                Value::Null => Value::Null,
                _ => self.clone_counted(),
            }
        } else if hint >= 9 {
            // A string stored inline owns nothing either: the same copy.
            match self {
                Value::String(JsString(Repr::Inline { meta, buf })) => {
                    Value::String(JsString(Repr::Inline {
                        meta: *meta,
                        buf: *buf,
                    }))
                }
                _ => self.clone_counted(),
            }
        } else {
            self.clone_counted()
        }
    }

    /// Objects, numbers and the other immediates are plain copies, tested
    /// for inline; only the reference-counted variants take the call.
    #[cfg(feature = "jit")]
    #[cfg_attr(not(debug_assertions), inline(always))]
    fn clone(&self) -> Value {
        match self {
            Value::Object(o) => Value::Object(*o),
            Value::Number(n) => Value::Number(*n),
            Value::Undefined => Value::Undefined,
            Value::Null => Value::Null,
            Value::Bool(b) => Value::Bool(*b),
            _ => self.clone_counted(),
        }
    }
}

impl Value {
    /// The variant's position in the declaration, as an integer the
    /// optimizer can compare against a range (a `match` or `matches!` gives
    /// it a switch instead). Read through the one safe window onto it: what
    /// `std::mem::discriminant` feeds a hasher. Only ever a hint; see
    /// [`Value::clone`].
    #[cfg(not(feature = "jit"))]
    #[inline(always)]
    fn kind_hint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut probe = DiscriminantProbe(u64::MAX);
        std::mem::discriminant(self).hash(&mut probe);
        probe.finish()
    }

    /// `ToBoolean`. Objects, booleans and numbers are answered behind one
    /// range test of [`Value::kind_hint`], the empty values behind a
    /// second; a single `match` over every variant is a table jump instead.
    /// As in [`Value::clone`], the hint only chooses which `match` runs.
    #[cfg(not(feature = "jit"))]
    #[cfg_attr(not(debug_assertions), inline(always))]
    pub fn truthy(&self) -> bool {
        let hint = self.kind_hint();
        if hint < 3 {
            match self {
                Value::Object(_) => true,
                Value::Bool(b) => *b,
                Value::Number(n) => *n != 0.0 && !n.is_nan(),
                _ => self.truthy_general(),
            }
        } else if hint < 7 {
            match self {
                Value::Null | Value::Undefined | Value::Hole | Value::Uninitialized => false,
                _ => self.truthy_general(),
            }
        } else {
            self.truthy_general()
        }
    }

    /// `ToBoolean`.
    #[cfg(feature = "jit")]
    #[inline]
    pub fn truthy(&self) -> bool {
        self.truthy_general()
    }

    /// `ToBoolean` for every kind of value.
    #[cfg_attr(not(feature = "jit"), inline(never))]
    fn truthy_general(&self) -> bool {
        match self {
            Value::Undefined | Value::Uninitialized | Value::Hole | Value::Null => false,
            Value::Bool(b) => *b,
            Value::Number(n) => *n != 0.0 && !n.is_nan(),
            Value::String(s) => s.byte_len() != 0,
            Value::Symbol(_) => true,
            Value::BigInt(n) => !num_traits::Zero::is_zero(n.as_ref()),
            Value::Object(_) => true,
        }
    }

    #[inline(never)]
    fn clone_counted(&self) -> Value {
        // What gets here from the compact layout's `clone` is a heap
        // string or `undefined`, nearly always.
        if let Value::String(s) = self {
            return Value::String(s.clone());
        }
        if let Value::Undefined = self {
            return Value::Undefined;
        }
        match self {
            Value::String(s) => Value::String(s.clone()),
            Value::Symbol(s) => Value::Symbol(s.clone()),
            Value::BigInt(b) => Value::BigInt(b.clone()),
            Value::Uninitialized => Value::Uninitialized,
            Value::Hole => Value::Hole,
            Value::Object(o) => Value::Object(*o),
            Value::Number(n) => Value::Number(*n),
            Value::Undefined => Value::Undefined,
            Value::Null => Value::Null,
            Value::Bool(b) => Value::Bool(*b),
        }
    }

    /// `Some(self === k)` when this is a string stored inline and so is
    /// `k`; `None` otherwise. Each side is one compare of a tag byte.
    #[cfg_attr(not(debug_assertions), inline(always))]
    pub(crate) fn inline_string_eq(&self, k: &JsString) -> Option<bool> {
        match (self, &k.0) {
            (
                Value::String(JsString(Repr::Inline { meta: a, buf: ab })),
                Repr::Inline { meta: b, buf: bb },
            ) => Some(inline_eq(*a, ab, *b, bb)),
            _ => None,
        }
    }

    /// Whether dropping this value does anything (it owns a reference
    /// count). Everything else may be overwritten or forgotten freely:
    /// that includes a string stored inline, which is most of the strings
    /// a program's registers hold (property names, `typeof` results, short
    /// pieces of text).
    pub fn is_counted(&self) -> bool {
        match self {
            Value::String(s) => !matches!(s.0, Repr::Inline { .. }),
            Value::Symbol(_) | Value::BigInt(_) => true,
            _ => false,
        }
    }

    /// A clone that never calls out of line: objects, numbers, booleans,
    /// `null`, `undefined` and the two common string forms (inline, and a
    /// plain heap string's count bump); `None` for the rest, whose callers
    /// take their general path.
    #[cfg_attr(not(debug_assertions), inline(always))]
    pub(crate) fn clone_inline(&self) -> Option<Value> {
        // As in [`Value::clone`], the hint only chooses which `match` runs.
        #[cfg(not(feature = "jit"))]
        {
            let hint = self.kind_hint();
            if hint < 3 {
                match self {
                    Value::Object(o) => return Some(Value::Object(*o)),
                    Value::Number(n) => return Some(Value::Number(*n)),
                    Value::Bool(b) => return Some(Value::Bool(*b)),
                    _ => {}
                }
            } else if hint < 7 {
                match self {
                    Value::Null => return Some(Value::Null),
                    Value::Undefined => return Some(Value::Undefined),
                    Value::Hole => return Some(Value::Hole),
                    Value::Uninitialized => return Some(Value::Uninitialized),
                    _ => {}
                }
            }
        }
        match self {
            Value::String(JsString(Repr::Inline { meta, buf })) => {
                Some(Value::String(JsString(Repr::Inline {
                    meta: *meta,
                    buf: *buf,
                })))
            }
            Value::String(JsString(Repr::Utf8(h))) => {
                Some(Value::String(JsString(Repr::Utf8(Rc::clone(h)))))
            }
            Value::Object(o) => Some(Value::Object(*o)),
            Value::Number(n) => Some(Value::Number(*n)),
            Value::Bool(b) => Some(Value::Bool(*b)),
            Value::Null => Some(Value::Null),
            Value::Undefined => Some(Value::Undefined),
            Value::Hole => Some(Value::Hole),
            Value::Uninitialized => Some(Value::Uninitialized),
            Value::Symbol(_) | Value::BigInt(_) | Value::String(_) => None,
        }
    }

    /// Whether this is one of the kinds that can own a reference count: a
    /// string, a symbol or a bigint. One compare of the tag against a
    /// constant, in place, which is what a register write can afford;
    /// [`Value::is_counted`] is the exact answer (it also looks at how a
    /// string is stored, and for that the tag has to be loaded first: one
    /// more instruction on every write when it is asked inline). Values
    /// that pass this test go to [`Value::discard`].
    #[cfg_attr(not(debug_assertions), inline(always))]
    pub fn may_be_counted(&self) -> bool {
        matches!(self, Value::String(_) | Value::Symbol(_) | Value::BigInt(_))
    }

    /// Drop a value that [`Value::may_be_counted`]. Out of line, and one
    /// compare before the drop glue: a string stored inline, the usual
    /// case here, owns nothing and returns at once (the glue decodes the
    /// tag and walks the counted kinds before it gets to that answer).
    #[inline(never)]
    pub fn discard(v: Value) {
        if matches!(v, Value::String(JsString(Repr::Inline { .. }))) {
            std::mem::forget(v);
        } else {
            drop(v);
        }
    }

    /// `*slot = Value::Undefined` for a slot that
    /// [`Value::may_be_counted`]; as [`Value::discard`], with the value
    /// left where it is.
    #[inline(never)]
    pub fn clear(slot: &mut Value) {
        if matches!(slot, Value::String(JsString(Repr::Inline { .. }))) {
            std::mem::forget(std::mem::replace(slot, Value::Undefined));
        } else {
            *slot = Value::Undefined;
        }
    }

    /// `Value::put(slot, src.clone())`, with the copy made straight into
    /// `slot`. A copy of `null` or `undefined` is a store of the tag byte
    /// alone; made through [`Value::clone`], it would be built in a
    /// temporary (for `undefined`, by the out-of-line call) that the
    /// register write then reads back as one 16-byte load, which has to
    /// wait for the narrow store before it to reach the cache.
    #[cfg(not(feature = "jit"))]
    #[cfg_attr(not(debug_assertions), inline(always))]
    pub fn put_clone(slot: &mut Value, src: &Value) {
        let hint = src.kind_hint();
        if hint < 3 {
            let v = match src {
                Value::Object(o) => Value::Object(*o),
                Value::Number(n) => Value::Number(*n),
                Value::Bool(b) => Value::Bool(*b),
                _ => src.clone_counted(),
            };
            Value::put(slot, v);
        } else if let Value::Null = src {
            Value::put(slot, Value::Null);
        } else if let Value::Undefined = src {
            Value::put(slot, Value::Undefined);
        } else {
            Value::put(slot, src.clone());
        }
    }

    /// [`Value::put`] of a clone (the `jit` layout has no tag hint to
    /// branch on).
    #[cfg(feature = "jit")]
    #[inline]
    pub fn put_clone(slot: &mut Value, src: &Value) {
        Value::put(slot, src.clone());
    }

    /// `*slot = v` without the out-of-line drop call when the old value
    /// owns nothing.
    #[cfg_attr(not(debug_assertions), inline(always))]
    pub fn put(slot: &mut Value, v: Value) {
        // Tested in place, before the exchange: the usual case then never
        // copies the old value out at all.
        if slot.may_be_counted() {
            Value::discard(std::mem::replace(slot, v));
        } else {
            std::mem::forget(std::mem::replace(slot, v));
        }
    }

    /// The `jit` tier's raw dense-element contract (see `crate::jit`): the
    /// `#[repr(u8)]` tag value of [`Value::Number`], read by compiled code
    /// to test a dense slot before loading its payload. Must match the
    /// explicit discriminant above; `crate::jit::dense_layout_ok` verifies
    /// the whole contract against a live value before any compiled code
    /// relies on it.
    #[cfg(feature = "jit")]
    pub(crate) const JIT_NUMBER_TAG: u8 = 3;
    /// Byte offset of a [`Value::Number`]'s f64 payload under `#[repr(u8)]`
    /// (the variant struct is `{ tag: u8, payload: f64 }` with C layout, so
    /// the payload sits at the f64's natural alignment).
    #[cfg(feature = "jit")]
    pub(crate) const JIT_NUMBER_PAYLOAD_OFFSET: usize = 8;
}

impl fmt::Debug for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Undefined => write!(f, "undefined"),
            Value::Null => write!(f, "null"),
            Value::Bool(b) => write!(f, "{b}"),
            Value::Number(n) => write!(f, "{n}"),
            Value::String(s) => write!(f, "{s:?}"),
            Value::Symbol(s) => write!(f, "{s:?}"),
            Value::Object(o) => write!(f, "{o:?}"),
            Value::BigInt(n) => write!(f, "{n}n"),
            Value::Uninitialized | Value::Hole => write!(f, "<uninitialized>"),
        }
    }
}

impl Value {
    pub fn str(s: impl AsRef<str>) -> Value {
        Value::String(JsString::new(s))
    }
    pub fn number(n: f64) -> Value {
        Value::Number(n)
    }
    pub fn int(n: i64) -> Value {
        Value::Number(n as f64)
    }
    pub fn bigint(n: BigInt) -> Value {
        Value::BigInt(Rc::new(n))
    }
    pub fn is_undefined(&self) -> bool {
        matches!(self, Value::Undefined)
    }
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }
    pub fn is_nullish(&self) -> bool {
        matches!(self, Value::Undefined | Value::Null)
    }
    pub fn as_object(&self) -> Option<&JsObject> {
        match self {
            Value::Object(o) => Some(o),
            _ => None,
        }
    }
    pub fn as_number(&self) -> Option<f64> {
        match self {
            Value::Number(n) => Some(*n),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(s) => Some(s.as_str()),
            _ => None,
        }
    }
    /// The `typeof` operator's result as a string value, equal to
    /// [`Value::type_of`]'s name. The eight names are short enough to be
    /// stored inline, so each is a constant sixteen bytes: nothing is
    /// looked up, compared or counted. An object (where the answer needs a
    /// look at it) is tested for first; see [`Value::clone`] on the hint.
    #[cfg(not(feature = "jit"))]
    #[cfg_attr(not(debug_assertions), inline(always))]
    pub fn typeof_value(&self) -> Value {
        if self.kind_hint() < 1 {
            if let Value::Object(o) = self {
                return Value::String(if o.borrow().is_callable() {
                    TYPEOF_FUNCTION
                } else {
                    TYPEOF_OBJECT
                });
            }
        }
        self.typeof_value_general()
    }

    /// The `typeof` operator's result as a string value.
    #[cfg(feature = "jit")]
    #[inline]
    pub fn typeof_value(&self) -> Value {
        self.typeof_value_general()
    }

    /// [`Value::typeof_value`] for every kind of value.
    #[cfg_attr(not(feature = "jit"), inline(never))]
    fn typeof_value_general(&self) -> Value {
        Value::String(match self {
            Value::Undefined | Value::Uninitialized | Value::Hole => TYPEOF_UNDEFINED,
            Value::Null => TYPEOF_OBJECT,
            Value::Bool(_) => TYPEOF_BOOLEAN,
            Value::Number(_) => TYPEOF_NUMBER,
            Value::String(_) => TYPEOF_STRING,
            Value::Symbol(_) => TYPEOF_SYMBOL,
            Value::BigInt(_) => TYPEOF_BIGINT,
            Value::Object(o) => {
                if o.borrow().is_callable() {
                    TYPEOF_FUNCTION
                } else {
                    TYPEOF_OBJECT
                }
            }
        })
    }

    /// `typeof` operator.
    pub fn type_of(&self) -> &'static str {
        match self {
            Value::Undefined => "undefined",
            Value::Uninitialized | Value::Hole => "undefined",
            Value::Null => "object",
            Value::Bool(_) => "boolean",
            Value::Number(_) => "number",
            Value::String(_) => "string",
            Value::Symbol(_) => "symbol",
            Value::BigInt(_) => "bigint",
            Value::Object(o) => {
                if o.borrow().is_callable() {
                    "function"
                } else {
                    "object"
                }
            }
        }
    }
}

/// A spec Private Name: the runtime identity of a `#name` class element.
/// A fresh one is allocated per name per class *evaluation* (not per class
/// source text), so two evaluations of the same `class` literal mint
/// distinct names — the basis of brand checks.
#[derive(Clone)]
pub struct PrivateName {
    /// VM-unique identity (allocated from `Vm::next_private_id`).
    pub id: u64,
    /// Source-visible spelling (`#x`) for error messages.
    pub description: JsString,
}

/// One entry in an object's `[[PrivateElements]]` list.
#[derive(Clone)]
pub enum PrivateElement {
    Field(Value),
    Method(Value),
    Accessor {
        get: Option<Value>,
        set: Option<Value>,
    },
}

/// A PrivateEnvironment record: maps the compiler's per-class-body storage
/// keys (`#x@<class id>`) to the runtime [`PrivateName`]s minted when the
/// class definition evaluated. Chained towards the outer class bodies;
/// closures created inside a class body capture the chain.
pub struct PrivateEnv {
    pub parent: Option<Rc<PrivateEnv>>,
    /// Compile-time storage key -> runtime name. Small per class; linear scan.
    pub names: Vec<(JsString, PrivateName)>,
}

impl PrivateEnv {
    /// Resolve a compile-time storage key through the chain (innermost first).
    pub fn resolve(env: &Option<Rc<PrivateEnv>>, key: &str) -> Option<PrivateName> {
        let mut cur = env.as_ref();
        while let Some(e) = cur {
            if let Some((_, n)) = e.names.iter().find(|(k, _)| k.as_str() == key) {
                return Some(n.clone());
            }
            cur = e.parent.as_ref();
        }
        None
    }
}

/// A property key: string or symbol. Integer-index keys are stored as their
/// string form; enumeration re-derives integer ordering.
#[derive(Clone, PartialEq, Eq)]
pub enum PropertyKey {
    Str(JsString),
    Sym(JsSymbol),
}

/// Manual (not derived) so [`StrKeyRef`] — the alloc-free `&str` probe — can
/// reproduce the exact same stream for string keys.
impl std::hash::Hash for PropertyKey {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        match self {
            PropertyKey::Str(s) => {
                state.write_u8(0);
                s.hash(state);
            }
            PropertyKey::Sym(s) => {
                state.write_u8(1);
                s.hash(state);
            }
        }
    }
}

/// A borrowed string key for probing a property map WITHOUT allocating a
/// `PropertyKey` (whose `JsString` is heap-backed). Hashes exactly like
/// `PropertyKey::Str` of a well-formed string, so
/// `props.contains_key(&StrKeyRef(s))` is equivalent to building the key.
pub struct StrKeyRef<'a>(pub &'a str);

impl std::hash::Hash for StrKeyRef<'_> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        // `PropertyKey::Str` hashes tag 0 + the hash of the string's
        // canonical WTF-8 bytes; a well-formed &str's bytes ARE its WTF-8
        // bytes.
        state.write_u8(0);
        state.write_u64(crate::fxhash::key_hash(self.0.as_bytes()));
    }
}

impl indexmap::Equivalent<PropertyKey> for StrKeyRef<'_> {
    fn equivalent(&self, key: &PropertyKey) -> bool {
        matches!(key, PropertyKey::Str(s) if s.wtf8_bytes() == self.0.as_bytes())
    }
}

/// A borrowed [`JsString`] as a property-map probe: hashes and compares as
/// `PropertyKey::Str` of the same string, without the copy of the string —
/// a reference-count round trip when it is a heap one — that building the
/// key costs. For lookups whose key is a string VALUE (`o[k]`,
/// `hasOwnProperty(k)`).
pub struct StrKey<'a>(pub &'a JsString);

impl std::hash::Hash for StrKey<'_> {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        state.write_u8(0);
        self.0.hash(state);
    }
}

impl indexmap::Equivalent<PropertyKey> for StrKey<'_> {
    #[inline]
    fn equivalent(&self, key: &PropertyKey) -> bool {
        matches!(key, PropertyKey::Str(s) if s == self.0)
    }
}

impl PropertyKey {
    pub fn str(s: impl AsRef<str>) -> PropertyKey {
        PropertyKey::Str(JsString::new(s))
    }
    pub fn from_index(i: u32) -> PropertyKey {
        // Stack-format the digits so the key costs one allocation (the
        // `Rc<str>`), not two — this runs per element in `own_keys` and the
        // array builtins' generic paths.
        PropertyKey::Str(JsString::from_index(i))
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            PropertyKey::Str(s) => Some(s.as_str()),
            PropertyKey::Sym(_) => None,
        }
    }
    /// Whether this is the string key `s`: `as_str() == Some(s)` without
    /// validating an inline string as UTF-8 first.
    #[inline]
    pub fn is_str(&self, s: &str) -> bool {
        match self {
            PropertyKey::Str(k) => k.is_str(s),
            PropertyKey::Sym(_) => false,
        }
    }
    /// Returns the array-index interpretation of this key if it is a canonical
    /// integer index in `[0, 2^32-1)`.
    pub fn array_index(&self) -> Option<u32> {
        let PropertyKey::Str(s) = self else {
            return None;
        };
        // A canonical index starts with an ASCII digit; reject named keys on
        // the raw byte view before materializing the validated `&str` (the
        // prototype walks in `protos_allow_*_index_create` probe every own
        // key of `Array.prototype`-class objects through here).
        canonical_index_bytes(s.wtf8_bytes())
    }
}

impl fmt::Debug for PropertyKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PropertyKey::Str(s) => write!(f, "{s:?}"),
            PropertyKey::Sym(s) => write!(f, "{s:?}"),
        }
    }
}

/// Upper bound on eager dense-array allocation. Beyond this, length operations
/// throw `RangeError` rather than allocating (we use dense storage, not
/// sparse). Sized to match V8's fast-array ceiling (32M elements — beyond it
/// V8 switches to dictionary mode, which we don't have): real programs like
/// `new Array(2e6)` or `a[2_000_000] = x` must succeed, while a hostile
/// `new Array(2**32 - 1)` still fails loudly (~768 MiB at 24-byte slots is
/// the worst case a script can demand per allocation).
pub const MAX_DENSE_ARRAY: usize = 1 << 25; // 33.5M elements

/// Upper bound on a single eager string allocation (`repeat`, `padStart`/
/// `padEnd`, concatenation, …). Beyond this, those operations throw
/// `RangeError` *before* allocating, so a hostile/conformance input
/// (`"a".repeat(2**33)`, a doubling loop) cannot OOM the process. Sized near
/// V8's own string ceiling (2^29 - 24 units) so legitimate large strings —
/// multi-hundred-MB JSON payloads, log accumulations — succeed; the unit
/// count also must stay far below `u32::MAX` (see `UNITS_UNKNOWN`).
pub const MAX_STRING_LEN: usize = 1 << 28; // 268M code units

/// Canonical numeric index per spec `CanonicalNumericIndexString` restricted to
/// array indices (used for ordering and array fast-paths).
/// [`canonical_index`] over raw key bytes: a canonical index is all ASCII
/// digits, so it is decided without validating the key as UTF-8.
pub fn canonical_index_bytes(b: &[u8]) -> Option<u32> {
    match b {
        [] => None,
        [b'0'] => Some(0),
        [b'0', ..] => None,
        _ if b.len() > 10 => None,
        _ => {
            let mut n: u64 = 0;
            for &c in b {
                if !c.is_ascii_digit() {
                    return None;
                }
                n = n * 10 + u64::from(c - b'0');
            }
            (n < u64::from(u32::MAX)).then_some(n as u32)
        }
    }
}

pub fn canonical_index(s: &str) -> Option<u32> {
    if s == "0" {
        return Some(0);
    }
    if s.is_empty() || s.as_bytes()[0] == b'0' {
        return None; // no leading zeros
    }
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    match s.parse::<u32>() {
        Ok(n) if (n as u64) < (u32::MAX as u64) => Some(n),
        _ => None,
    }
}

/// Format an array index into `buf`, returning the digit string. Alloc-free
/// backing for the property-map probes below.
fn fmt_index(idx: u32, buf: &mut [u8; 10]) -> &str {
    let mut i = buf.len();
    let mut n = idx;
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    std::str::from_utf8(&buf[i..]).expect("ASCII digits")
}

/// True when no object on the PROTOTYPE chain starting at `proto` could
/// observably intercept the CREATION of the array-index properties
/// `idx..idx+count` on the receiver (an append or in-bounds hole fill, whose
/// own property is absent — so the spec's OrdinarySet consults the chain):
/// every prototype must be a plain `Ordinary` or dense-`Array` object with
/// no reified `props` entry at those indices. A dense proto ELEMENT is a
/// plain writable data property — OrdinarySet then creates the property on
/// the receiver anyway, so skipping it is unobservable; only a reified entry
/// (which may be an accessor or non-writable) can intercept or veto the
/// write. The hot dense-array write fast paths call this before creating;
/// anything else declines to the generic path.
#[inline]
pub fn protos_allow_index_create(proto: Option<JsObject>, idx: u32, count: u32) -> bool {
    // The usual chain has no index-keyed own property on any level: that
    // is answered by the flags alone, in line. A level with index keys (or
    // an exotic one) takes the probing walk.
    let mut cur = proto;
    while let Some(p) = cur {
        let b = p.borrow();
        if !matches!(b.internal, Internal::Ordinary | Internal::Array(_)) || b.has_idx_keys() {
            drop(b);
            return protos_allow_index_create_probing(proto, idx, count);
        }
        cur = b.proto;
    }
    true
}

/// [`protos_allow_index_create`] for a chain with an exotic level or one
/// that carries index keys.
#[inline(never)]
fn protos_allow_index_create_probing(proto: Option<JsObject>, idx: u32, count: u32) -> bool {
    // The index is stack-formatted LAZILY, on the first level that actually
    // carries index keys: the overwhelmingly common chain (`Array.prototype`
    // → `Object.prototype`, neither with a reified index) answers from the
    // `has_idx_keys` flags alone, and formatting the digits (plus the UTF-8
    // check that turns them into a `&str`) was ~3% of a hole-filling
    // `a[i] = v` loop's instructions for a probe that never ran.
    let mut buf = [0u8; 10];
    let mut first: Option<&str> = None;
    let mut cur = proto;
    while let Some(p) = cur {
        let b = p.borrow();
        match &b.internal {
            Internal::Ordinary | Internal::Array(_) => {}
            // Exotic protos (Proxy traps, TypedArray index absorption,
            // String character slots, mapped Arguments, …) own their [[Set]].
            _ => return false,
        }
        // `has_idx_keys` is exact: a level with no index-keyed own props
        // cannot contain the specific probes below.
        if b.has_idx_keys() {
            let first = match first {
                Some(f) => f,
                None => {
                    let f = fmt_index(idx, &mut buf);
                    first = Some(f);
                    f
                }
            };
            if b.own_contains_key(&StrKeyRef(first)) {
                return false;
            }
            for j in 1..count {
                let mut buf = [0u8; 10];
                if b.own_contains_key(&StrKeyRef(fmt_index(idx + j, &mut buf))) {
                    return false;
                }
            }
        }
        let next = b.proto;
        drop(b);
        cur = next;
    }
    true
}

/// The activation-scoped variant of [`protos_allow_index_create`] for the
/// kernel `StoreElem` fast path: true when no object on `start`'s prototype
/// chain could observably intercept the creation of ANY array-index property
/// on `start` — every prototype a plain `Ordinary`/dense-`Array` object with
/// no reified index-keyed `props` entry at all. Checked ONCE per kernel
/// activation (nothing inside a kernel region can run user code or
/// restructure a property map, so the verdict holds for the whole
/// activation); the per-key probes stay in the per-write helper above.
pub fn protos_allow_any_index_create(start: &JsObject) -> bool {
    let mut cur = start.borrow().proto;
    while let Some(p) = cur {
        let b = p.borrow();
        match &b.internal {
            Internal::Ordinary | Internal::Array(_) => {}
            _ => return false,
        }
        if b.has_idx_keys() {
            return false;
        }
        let next = b.proto;
        drop(b);
        cur = next;
    }
    true
}

#[derive(Clone)]
pub struct Property {
    pub kind: PropertyKind,
    /// Meaningful for data properties only; `false` on accessors.
    pub writable: bool,
    pub enumerable: bool,
    pub configurable: bool,
}

#[derive(Clone)]
pub enum PropertyKind {
    Data {
        value: Value,
    },
    /// Boxed so a property record stays small: accessors are rare next to
    /// data properties, and every record pays for the larger variant.
    Accessor(Box<AccessorPair>),
}

/// The value held by the `prototype` data property of an ordinary function
/// whose prototype object has not been made yet (see
/// `Vm::materialize_prototype`). `Uninitialized` (the TDZ marker) is never
/// otherwise stored in a property, and it is never handed to script: every
/// reader that could see a function's `prototype` slot makes the object
/// first, and the inline caches never answer from that slot unchecked.
pub const PENDING_PROTOTYPE: Value = Value::Uninitialized;

/// Whether a data property's value is [`PENDING_PROTOTYPE`].
#[inline(always)]
pub fn is_pending_prototype(v: &Value) -> bool {
    matches!(v, Value::Uninitialized)
}

/// An accessor property's functions. Each is a callable object or absent,
/// so it is held as an object reference and not as a general value.
#[derive(Clone, Copy, Default)]
pub struct AccessorPair {
    pub get: Option<JsObject>,
    pub set: Option<JsObject>,
}

impl PropertyKind {
    #[inline]
    pub fn accessor(get: Option<JsObject>, set: Option<JsObject>) -> PropertyKind {
        PropertyKind::Accessor(Box::new(AccessorPair { get, set }))
    }
}

/// The function object in an accessor position: `None` for `undefined` (or
/// anything else that is not an object — callers validate callability).
#[inline]
pub fn accessor_fn(v: &Value) -> Option<JsObject> {
    match v {
        Value::Object(o) => Some(*o),
        _ => None,
    }
}

impl Property {
    /// Default data property (writable, enumerable, configurable) — used for
    /// ordinary assignment.
    pub fn data(value: Value) -> Property {
        Property {
            kind: PropertyKind::Data { value },
            writable: true,
            enumerable: true,
            configurable: true,
        }
    }
    /// Non-enumerable method/builtin property (writable, configurable).
    pub fn builtin(value: Value) -> Property {
        Property {
            kind: PropertyKind::Data { value },
            writable: true,
            enumerable: false,
            configurable: true,
        }
    }
    /// Frozen data property: non-writable, non-enumerable, non-configurable
    /// (e.g. `Math.PI`, `Number.MAX_VALUE`).
    pub fn frozen(value: Value) -> Property {
        Property {
            kind: PropertyKind::Data { value },
            writable: false,
            enumerable: false,
            configurable: false,
        }
    }
    /// The data value; `None` for an accessor or a pending prototype.
    pub fn value(&self) -> Option<&Value> {
        match &self.kind {
            PropertyKind::Data { value, .. } if !is_pending_prototype(value) => Some(value),
            _ => None,
        }
    }
    /// The attributes as shape bits (`crate::shape::ATTR_*`).
    #[inline]
    pub fn flags(&self) -> u8 {
        attr_bits(self.writable, self.enumerable, self.configurable)
    }
    #[inline]
    pub fn from_parts(kind: PropertyKind, flags: u8) -> Property {
        Property {
            kind,
            writable: flags & crate::shape::ATTR_WRITABLE != 0,
            enumerable: flags & crate::shape::ATTR_ENUMERABLE != 0,
            configurable: flags & crate::shape::ATTR_CONFIGURABLE != 0,
        }
    }
    #[inline]
    pub fn as_ref(&self) -> PropRef<'_> {
        PropRef {
            kind: &self.kind,
            writable: self.writable,
            enumerable: self.enumerable,
            configurable: self.configurable,
        }
    }
    #[inline]
    fn as_mut(&mut self) -> PropMut<'_> {
        PropMut {
            kind: &mut self.kind,
            writable: self.writable,
            enumerable: self.enumerable,
            configurable: self.configurable,
        }
    }
}

/// Attribute booleans as shape bits (`crate::shape::ATTR_*`).
#[inline]
pub fn attr_bits(writable: bool, enumerable: bool, configurable: bool) -> u8 {
    ((writable as u8) * crate::shape::ATTR_WRITABLE)
        | ((enumerable as u8) * crate::shape::ATTR_ENUMERABLE)
        | ((configurable as u8) * crate::shape::ATTR_CONFIGURABLE)
}

/// A borrowed view of one own property: what the `own_*` readers hand out.
/// A shaped object stores only the [`PropertyKind`] per slot (its
/// attributes are the shape's), so there is no stored [`Property`] to
/// borrow; the fields mirror `Property`'s so reading code is the same.
#[derive(Clone, Copy)]
pub struct PropRef<'a> {
    pub kind: &'a PropertyKind,
    pub writable: bool,
    pub enumerable: bool,
    pub configurable: bool,
}

impl<'a> PropRef<'a> {
    #[inline]
    fn shaped(kind: &'a PropertyKind, flags: u8) -> Self {
        PropRef {
            kind,
            writable: flags & crate::shape::ATTR_WRITABLE != 0,
            enumerable: flags & crate::shape::ATTR_ENUMERABLE != 0,
            configurable: flags & crate::shape::ATTR_CONFIGURABLE != 0,
        }
    }
    #[inline]
    /// The data value; `None` for an accessor or a pending prototype.
    pub fn value(&self) -> Option<&'a Value> {
        match self.kind {
            PropertyKind::Data { value, .. } if !is_pending_prototype(value) => Some(value),
            _ => None,
        }
    }
    /// An owned copy of the property.
    #[inline]
    pub fn to_property(&self) -> Property {
        Property {
            kind: self.kind.clone(),
            writable: self.writable,
            enumerable: self.enumerable,
            configurable: self.configurable,
        }
    }
}

/// The mutable counterpart of [`PropRef`]: the kind (and so the value) can
/// be changed in place; the attributes are a copy. Changing an attribute
/// goes through [`ObjectData::own_insert`], which moves a shaped object to
/// the matching shape.
pub struct PropMut<'a> {
    pub kind: &'a mut PropertyKind,
    pub writable: bool,
    pub enumerable: bool,
    pub configurable: bool,
}

impl<'a> PropMut<'a> {
    #[inline]
    fn shaped(kind: &'a mut PropertyKind, flags: u8) -> Self {
        PropMut {
            kind,
            writable: flags & crate::shape::ATTR_WRITABLE != 0,
            enumerable: flags & crate::shape::ATTR_ENUMERABLE != 0,
            configurable: flags & crate::shape::ATTR_CONFIGURABLE != 0,
        }
    }
}

/// Ordinary own-property storage (see docs/js-object-shapes-design.md §3.1).
///
/// `Shaped` is the append-only common case: the [`Shape`] holds the shared,
/// insertion-ordered key list with each key's attributes, and `slots[i]`
/// holds the [`PropertyKind`] (a value, or an accessor pair) for the key at
/// chain depth `i` — 16 bytes a property. An attribute change moves the
/// object to another shape and an accessor is just another slot content, so
/// neither demotes; the only edges that demote are a `delete` that is not
/// one of an object's first few of a key near the end (see
/// [`SHAPED_DELETES`]) and integer-key spam (see [`Shape::can_append`]). `Dict`
/// is a private map of full [`Property`] records,
/// verbatim: the battle-tested path every demoted object falls back to
/// (objects never re-promote), and the birth mode for exotics/intrinsics.
///
/// Mode is unobservable: enumeration order is insertion order in both.
pub(crate) enum PropStorage {
    Shaped {
        shape: Rc<crate::shape::Shape>,
        slots: Vec<PropertyKind>,
    },
    Dict(Box<crate::fxhash::FxIndexMap<PropertyKey, Property>>),
}

thread_local! {
    /// Bumped whenever an object that an inline cache watches (see
    /// `ObjectData::ic_watched`) gains or loses a key or is given another
    /// prototype. Prototype-chain caches that lean on such an object record
    /// the epoch they were filled at and miss once it moves. Purely a cache-validity signal: it
    /// is never observable and never serialized.
    static DICT_EPOCH: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The current dictionary-watch epoch (see [`DICT_EPOCH`]).
#[inline]
pub fn dict_epoch() -> u64 {
    DICT_EPOCH.with(|e| e.get())
}

#[cold]
pub(crate) fn bump_dict_epoch() {
    DICT_EPOCH.with(|e| e.set(e.get().wrapping_add(1)));
}

impl Default for PropStorage {
    /// Empty storage under the thread's shared root shape: every object is
    /// born shaped and only a demoting edge (delete, index-key spam, very
    /// wide objects) moves it to a private dictionary.
    fn default() -> Self {
        PropStorage::Shaped {
            shape: crate::shape::Shape::thread_root(),
            slots: Vec::new(),
        }
    }
}

/// Property buffers of dead objects, kept for the objects allocated next.
///
/// A collection leaves most dead objects in their heap slots, and they are
/// torn down a batch at a time as the allocator reaches those slots
/// (`Vm::collect`, `Vm::alloc`). So buffers come free at the rate objects
/// are made, and one batch's worth per capacity is enough to pass them on:
/// the general allocator is asked only when a capacity runs dry, and given
/// a buffer back only when one is full.
struct SpareSlots {
    by_cap: [Vec<Vec<PropertyKind>>; SPARE_SLOTS_MAX + 1],
}

/// The capacities of the property buffers that are passed on.
const SPARE_SLOTS_MIN: usize = 2;
const SPARE_SLOTS_MAX: usize = 32;
/// How many buffers of one capacity are held. Many batches deep: the
/// objects torn down in one stretch of allocation are often of other
/// shapes than the ones being made, and their buffers are wanted only
/// later, when those shapes are made again. With room for one batch the
/// rest went back to the general allocator, and the objects made later
/// asked it for new ones.
const SPARE_SLOTS_DEPTH: usize = 4096;

thread_local! {
    static SPARE_SLOTS: RefCell<SpareSlots> = const {
        RefCell::new(SpareSlots {
            by_cap: [const { Vec::new() }; SPARE_SLOTS_MAX + 1],
        })
    };
}

/// An empty property buffer of exactly `cap` slots: a dead object's when
/// one is at hand, a new allocation otherwise.
#[inline]
pub(crate) fn spare_slots(cap: usize) -> Vec<PropertyKind> {
    if (SPARE_SLOTS_MIN..=SPARE_SLOTS_MAX).contains(&cap) {
        let got = SPARE_SLOTS.try_with(|p| p.try_borrow_mut().ok()?.by_cap[cap].pop());
        if let Ok(Some(buf)) = got {
            return buf;
        }
    }
    Vec::with_capacity(cap)
}

/// Keep the (emptied) property buffer of a dead object, if there is room
/// for one of its capacity; it is freed otherwise.
#[inline]
fn keep_spare_slots(buf: Vec<PropertyKind>) {
    debug_assert!(buf.is_empty());
    let cap = buf.capacity();
    // The thread's store may already be gone (thread teardown).
    let _ = SPARE_SLOTS.try_with(|p| {
        if let Ok(mut p) = p.try_borrow_mut() {
            let held = &mut p.by_cap[cap];
            // Grown as buffers come in, not reserved at full depth up front:
            // a request that large makes the general allocator consolidate
            // its free lists.
            if held.len() < SPARE_SLOTS_DEPTH {
                held.push(buf);
            }
        }
    });
}

/// A delete keeps the object shaped only when at most this many keys follow
/// the deleted one (they are re-appended to the shape before it).
const SHAPED_DELETE_TAIL: u32 = 4;

/// Deletes an object may make and stay shaped. One that deletes more is
/// being used as a map — keys come and go — and moves to a dictionary on
/// the next, as every delete used to: each key set such an object passes
/// through would otherwise mint a shape.
const SHAPED_DELETES: u8 = 4;

/// Chain length up to which shaped iteration steps positions in place
/// (`key_at` per step: O(len²) parent hops total, ZERO allocation) rather
/// than pre-collecting the key list. Stringify/own-keys enumerate every
/// object per pass, so the per-object `Vec` was a measurable slice of
/// `json_stringify`; the 2–8 key records that dominate stay alloc-free and
/// genuinely wide objects pay one collect instead of O(len²) hops.
const ITER_WALK_MAX: usize = 16;

/// Iterator over own properties in insertion order, across both storage
/// modes (see [`ObjectData::own_iter`]).
pub enum OwnIter<'a> {
    Dict(indexmap::map::Iter<'a, PropertyKey, Property>),
    /// Positional stepping over a short shaped chain (alloc-free).
    Shaped {
        shape: &'a crate::shape::Shape,
        slots: &'a [PropertyKind],
        pos: u32,
    },
    /// Pre-collected keys for a wide shaped chain.
    ShapedWide {
        keys: std::vec::IntoIter<(&'a PropertyKey, u8)>,
        slots: std::slice::Iter<'a, PropertyKind>,
    },
}

impl<'a> Iterator for OwnIter<'a> {
    type Item = (&'a PropertyKey, PropRef<'a>);
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            OwnIter::Dict(it) => it.next().map(|(k, p)| (k, p.as_ref())),
            OwnIter::Shaped { shape, slots, pos } => {
                let i = *pos as usize;
                let kind = slots.get(i)?;
                *pos += 1;
                let (k, flags) = shape.entry_at(i as u32).expect("slot in range");
                Some((k, PropRef::shaped(kind, flags)))
            }
            OwnIter::ShapedWide { keys, slots } => {
                let (k, flags) = keys.next()?;
                Some((k, PropRef::shaped(slots.next()?, flags)))
            }
        }
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            OwnIter::Dict(it) => it.size_hint(),
            OwnIter::Shaped { slots, pos, .. } => {
                let n = slots.len().saturating_sub(*pos as usize);
                (n, Some(n))
            }
            OwnIter::ShapedWide { keys, .. } => keys.size_hint(),
        }
    }
}

impl ExactSizeIterator for OwnIter<'_> {}

/// Iterator over own property keys in insertion order, across both storage
/// modes (see [`ObjectData::own_keys_iter`]).
pub enum OwnKeys<'a> {
    Dict(indexmap::map::Keys<'a, PropertyKey, Property>),
    /// Positional stepping over a short shaped chain (alloc-free).
    Shaped {
        shape: &'a crate::shape::Shape,
        pos: u32,
        len: u32,
    },
    /// Pre-collected keys for a wide shaped chain.
    ShapedWide(std::vec::IntoIter<&'a PropertyKey>),
}

impl<'a> Iterator for OwnKeys<'a> {
    type Item = &'a PropertyKey;
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            OwnKeys::Dict(it) => it.next(),
            OwnKeys::Shaped { shape, pos, len } => {
                if pos < len {
                    let k = shape.key_at(*pos).expect("slot in range");
                    *pos += 1;
                    Some(k)
                } else {
                    None
                }
            }
            OwnKeys::ShapedWide(it) => it.next(),
        }
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            OwnKeys::Dict(it) => it.size_hint(),
            OwnKeys::Shaped { pos, len, .. } => {
                let n = (*len - *pos) as usize;
                (n, Some(n))
            }
            OwnKeys::ShapedWide(it) => it.size_hint(),
        }
    }
}

impl ExactSizeIterator for OwnKeys<'_> {}

/// Owning iterator over property values (see
/// [`ObjectData::take_props_values`]).
pub enum PropsIntoValues {
    Dict(indexmap::map::IntoValues<PropertyKey, Property>),
    Slots(std::vec::IntoIter<PropertyKind>),
}

impl Iterator for PropsIntoValues {
    type Item = PropertyKind;
    #[inline]
    fn next(&mut self) -> Option<PropertyKind> {
        match self {
            PropsIntoValues::Dict(it) => it.next().map(|p| p.kind),
            PropsIntoValues::Slots(it) => it.next(),
        }
    }
}

// Field order is fixed: see `gc::GcBox` for why the property storage and
// the kind come first.
#[repr(C)]
pub struct ObjectData {
    /// The ordinary own-property storage. Private to this module: every other
    /// part of the engine goes through the `own_*` accessor API below, so the
    /// backing representation can vary (shaped vs dictionary) without the
    /// 300+ call sites knowing.
    props: PropStorage,
    pub extensible: bool,
    /// Exactly "some own property key is an array index" — maintained by the
    /// own_* mutators so the prototype-chain guards in
    /// `protos_allow_*_index_create` answer per level in O(1) instead of
    /// probing every own key of `Array.prototype`-class objects. Kept EXACT
    /// (insert sets it, a delete under the flag recounts, bulk installs
    /// scan); drift could only ever be toward `true`, which merely declines
    /// a fast path — never toward an unsound `false`.
    has_idx_keys: bool,
    /// Set once an inline cache leans on this object as a level of a
    /// prototype chain without re-checking it on every use (see
    /// [`dict_epoch`]): a DICTIONARY-mode object a cached lookup walked
    /// through (a shaped one is pinned by its shape there), or an object of
    /// either mode on the chain of a cached property-adding write. A watched
    /// object bumps the epoch whenever it gains or loses a key and whenever
    /// its prototype is replaced ([`ObjectData::set_proto`]), which is what
    /// invalidates those caches.
    ic_watched: bool,
    /// Where the shaped storage's slots are: the buffer (`SLOTS_BUF`),
    /// `slot0` for an object's ONE property (`SLOTS_ONE`, see there), or a
    /// closure's starting slots shared with the other closures over its
    /// function (`SLOTS_SHARED`, see [`ObjectData::new_fn_shared`]).
    slots_at: u8,
    /// How many properties were deleted while the object stayed shaped (see
    /// [`SHAPED_DELETES`]). Sits in padding before `internal`.
    shaped_deletes: u8,
    pub internal: Internal,
    /// The `[[Prototype]]`. Read freely; an object that may already be in
    /// use is given another one only through [`ObjectData::set_proto`].
    pub proto: Option<JsObject>,
    /// The spec `[[PrivateElements]]` list, keyed by [`PrivateName::id`].
    /// Boxed so the common no-privates object pays one pointer. Attached
    /// directly to the receiver — even a Proxy — with no traps and no
    /// extensibility check.
    pub privates: Option<Box<IndexMap<u64, PrivateElement>>>,
    /// The single slot of a shaped object that has exactly one property
    /// (`SLOTS_ONE`): it sits in bytes of the heap slot that were padding,
    /// so such an object — a function's `prototype` object, a one-field
    /// record, a ref cell — has no slot buffer to allocate, trace and
    /// free. A second property moves it into the buffer with the rest, so
    /// for every other object the buffer is the whole story. Holds
    /// `undefined` when unused.
    slot0: PropertyKind,
}

/// [`ObjectData::slots_at`]: the slots are in the buffer.
const SLOTS_BUF: u8 = 0;
/// [`ObjectData::slots_at`]: the object's one slot is `slot0`.
const SLOTS_ONE: u8 = 1;
/// [`ObjectData::slots_at`]: the slots are the shared starting slots of a
/// closure's function, read-only; the buffer is empty and unallocated.
const SLOTS_SHARED: u8 = 2;

/// The live slots of a shaped object: the inline one, or the buffer.
///
/// For shared slots ([`SLOTS_SHARED`]) this is the empty buffer: a reader
/// by position finds no slot there and takes them from
/// [`ObjectData::shared_slots`] on that (cold) miss, which keeps the paths
/// every other object takes as they were. [`all_slots!`] is for readers of
/// the whole list.
macro_rules! live_slots {
    ($self:ident, $slots:expr) => {
        if $self.slots_at == SLOTS_ONE {
            std::slice::from_ref(&$self.slot0)
        } else {
            &$slots[..]
        }
    };
}
/// Every live slot of a shaped object, shared ones included.
macro_rules! all_slots {
    ($self:ident, $slots:expr) => {
        if $self.slots_at == SLOTS_SHARED {
            $self.shared_slots()
        } else {
            live_slots!($self, $slots)
        }
    };
}
/// [`live_slots!`] for writing. Never shared slots: every caller makes the
/// object's own buffer first ([`ObjectData::unshare_slots`]).
macro_rules! live_slots_mut {
    ($self:ident, $slots:expr) => {
        if $self.slots_at == SLOTS_ONE {
            std::slice::from_mut(&mut $self.slot0)
        } else {
            debug_assert_ne!($self.slots_at, SLOTS_SHARED);
            &mut $slots[..]
        }
    };
}

impl ObjectData {
    /// The contents of a free heap slot: no prototype, no properties, no
    /// internal state, and nothing that owns an allocation.
    pub(crate) fn dead() -> Self {
        ObjectData {
            proto: None,
            props: PropStorage::default(),
            extensible: false,
            has_idx_keys: false,
            ic_watched: false,
            slots_at: SLOTS_BUF,
            shaped_deletes: 0,
            internal: Internal::Ordinary,
            privates: None,
            slot0: PropertyKind::Data {
                value: Value::Undefined,
            },
        }
    }

    /// Whether a collection may leave this object, found dead, in its heap
    /// slot until the slot is given out again (see the sweep in
    /// `Vm::collect`). True where the teardown only releases memory: a
    /// plain object, an array, a script function. Anything else goes at
    /// once: a native function's captures are roots until they are
    /// dropped, and the other kinds are few and may own a lot (buffers,
    /// suspended frames, collections).
    #[inline]
    pub(crate) fn teardown_can_wait(&self) -> bool {
        match &self.internal {
            Internal::Ordinary | Internal::Array(_) => true,
            Internal::Function(f) => matches!(f, FunctionInner::Bytecode(_)),
            _ => false,
        }
    }

    /// Whether these are the contents of a free heap slot that has nothing
    /// to tear down ([`ObjectData::dead`]'s): they own a reference to a
    /// shape and nothing else.
    #[inline]
    fn is_shell(&self) -> bool {
        self.slots_at == SLOTS_BUF
            && self.privates.is_none()
            && matches!(self.internal, Internal::Ordinary)
            && matches!(
                self.slot0,
                PropertyKind::Data {
                    value: Value::Undefined
                }
            )
            && matches!(&self.props, PropStorage::Shaped { slots, .. } if slots.capacity() == 0)
    }

    /// Tear down a dead object a collection left in its heap slot, leaving
    /// [`ObjectData::dead`] there. Its property buffer is kept for an
    /// object to come ([`SPARE_SLOTS`]).
    pub(crate) fn retire(&mut self) {
        if let PropStorage::Shaped { slots, .. } = &mut self.props {
            if (SPARE_SLOTS_MIN..=SPARE_SLOTS_MAX).contains(&slots.capacity()) {
                slots.clear();
                keep_spare_slots(std::mem::take(slots));
            }
        }
        *self = ObjectData::dead();
    }

    /// Put `new` in a free heap slot, whose contents are `cur`.
    ///
    /// Those have nothing to tear down but a shape reference (a collection
    /// may leave a dead object in a free slot, but it is torn down before
    /// the slot is given out), and the general drop glue (one out-of-line
    /// pass over every field, for every object allocated) is not run for
    /// it. It is still there for contents that turn out to be anything
    /// else.
    #[inline]
    pub(crate) fn install(cur: &mut ObjectData, new: ObjectData) {
        if !cur.is_shell() {
            *cur = new;
            return;
        }
        let ObjectData {
            props,
            internal,
            privates,
            slot0,
            ..
        } = std::mem::replace(cur, new);
        // None of these owns anything (checked above).
        std::mem::forget(internal);
        std::mem::forget(privates);
        std::mem::forget(slot0);
        match props {
            PropStorage::Shaped { shape, slots } => {
                std::mem::forget(slots);
                drop(shape);
            }
            dict @ PropStorage::Dict(_) => drop(dict),
        }
    }

    pub fn new(proto: Option<JsObject>, internal: Internal) -> Self {
        ObjectData {
            proto,
            props: PropStorage::default(),
            extensible: true,
            has_idx_keys: false,
            ic_watched: false,
            slots_at: SLOTS_BUF,
            shaped_deletes: 0,
            internal,
            privates: None,
            slot0: PropertyKind::Data {
                value: Value::Undefined,
            },
        }
    }

    /// A plain object born in shaped mode: `root` is the realm's empty root
    /// shape. Costs nothing until the first insert (no table, no slot vec
    /// allocation).
    pub fn new_shaped(proto: Option<JsObject>, root: Rc<crate::shape::Shape>) -> Self {
        ObjectData {
            proto,
            props: PropStorage::Shaped {
                shape: root,
                slots: Vec::new(),
            },
            extensible: true,
            has_idx_keys: false,
            ic_watched: false,
            slots_at: SLOTS_BUF,
            shaped_deletes: 0,
            internal: Internal::Ordinary,
            privates: None,
            slot0: PropertyKind::Data {
                value: Value::Undefined,
            },
        }
    }

    /// A plain object born shaped at a KNOWN shape with its slots pre-built
    /// (object-literal template instantiation). `slots.len()` must equal
    /// `shape.len()`; the properties' attributes are the shape's.
    pub fn new_shaped_with(
        proto: Option<JsObject>,
        shape: Rc<crate::shape::Shape>,
        slots: Vec<PropertyKind>,
        has_idx_keys: bool,
    ) -> Self {
        debug_assert_eq!(slots.len(), shape.len());
        debug_assert_eq!(
            has_idx_keys,
            shape
                .keys_in_order()
                .iter()
                .any(|k| k.array_index().is_some())
        );
        ObjectData {
            proto,
            props: PropStorage::Shaped { shape, slots },
            extensible: true,
            has_idx_keys,
            ic_watched: false,
            slots_at: SLOTS_BUF,
            shaped_deletes: 0,
            internal: Internal::Ordinary,
            privates: None,
            slot0: PropertyKind::Data {
                value: Value::Undefined,
            },
        }
    }

    /// A plain object born shaped with exactly one property (`shape.len()`
    /// must be 1): no slot buffer is allocated.
    pub fn new_shaped_one(
        proto: Option<JsObject>,
        shape: Rc<crate::shape::Shape>,
        kind: PropertyKind,
        has_idx_keys: bool,
    ) -> Self {
        debug_assert_eq!(shape.len(), 1);
        let mut data = ObjectData::new_shaped(proto, shape);
        data.slot0 = kind;
        data.slots_at = SLOTS_ONE;
        data.has_idx_keys = has_idx_keys;
        data
    }

    /// A script closure born shaped at `shape` with no slot buffer: its
    /// slots are its function's shared starting ones
    /// ([`crate::codecache::FuncRef::closure_slots`]), which must be made
    /// already, and of the shape's length. They are read in place and
    /// copied into a buffer of the object's own the first time anything
    /// may change one of them, or add or remove a property
    /// ([`Self::unshare_slots`]): until then every closure over the
    /// function has the same `length`, `name` and pending `prototype`, so
    /// sharing them is unobservable.
    pub(crate) fn new_fn_shared(
        proto: Option<JsObject>,
        shape: Rc<crate::shape::Shape>,
        bf: Rc<BytecodeFunction>,
    ) -> Self {
        debug_assert_eq!(
            bf.proto
                .func_ref()
                .and_then(|f| f.closure_slots_made())
                .map(|c| c.as_slice().len()),
            Some(shape.len())
        );
        let mut data = ObjectData::new_shaped(proto, shape);
        data.internal = Internal::Function(FunctionInner::Bytecode(bf));
        data.slots_at = SLOTS_SHARED;
        data
    }

    /// The shared starting slots of a closure in [`SLOTS_SHARED`] mode;
    /// none for any other object.
    #[cold]
    #[inline(never)]
    fn shared_slots(&self) -> &[PropertyKind] {
        if self.slots_at != SLOTS_SHARED {
            return &[];
        }
        match &self.internal {
            Internal::Function(FunctionInner::Bytecode(bf)) => bf
                .proto
                .func_ref()
                .and_then(|f| f.closure_slots_made())
                .map_or(&[], |c| c.as_slice()),
            _ => &[],
        }
    }

    /// Give an object whose slots are shared ([`SLOTS_SHARED`]) a buffer of
    /// its own holding a copy of them, with room for `extra` more; nothing
    /// for any other object. Every path that may write a slot, or add or
    /// remove a property, calls this first.
    #[inline(always)]
    fn unshare_slots(&mut self, extra: usize) {
        if self.slots_at == SLOTS_SHARED {
            self.unshare_slots_now(extra);
        }
    }

    /// The slot at `i` that [`live_slots!`] did not have: a shared one.
    /// Out of range for any other object, as the plain index was.
    #[cold]
    #[inline(never)]
    fn shared_slot(&self, i: usize) -> &PropertyKind {
        &self.shared_slots()[i]
    }

    #[cold]
    #[inline(never)]
    fn unshare_slots_now(&mut self, extra: usize) {
        let mut buf = {
            let shared = self.shared_slots();
            let mut buf = spare_slots(shared.len() + extra);
            buf.extend(shared.iter().cloned());
            buf
        };
        self.slots_at = SLOTS_BUF;
        if let PropStorage::Shaped { slots, .. } = &mut self.props {
            std::mem::swap(slots, &mut buf);
        }
    }

    /// Every slot of a shaped object, leaving it with none (the caller
    /// replaces or resets the shape).
    fn take_slots(&mut self) -> Vec<PropertyKind> {
        if self.slots_at == SLOTS_SHARED {
            self.slots_at = SLOTS_BUF;
            return self.shared_slots().to_vec();
        }
        let PropStorage::Shaped { slots, .. } = &mut self.props else {
            return Vec::new();
        };
        if self.slots_at == SLOTS_ONE {
            self.slots_at = SLOTS_BUF;
            let kind = std::mem::replace(
                &mut self.slot0,
                PropertyKind::Data {
                    value: Value::Undefined,
                },
            );
            return vec![kind];
        }
        std::mem::take(slots)
    }

    /// Append a slot to a shaped object (the caller moves the shape).
    /// `reach` is the property count to size a new buffer for.
    ///
    /// Four appends in five find a buffer with room (every one after an
    /// object's second property, until it is full), and that case is done
    /// in the caller: a length check and a 16-byte store.
    #[inline(always)]
    fn push_slot(&mut self, kind: PropertyKind, reach: usize, sized: bool) {
        if let PropStorage::Shaped { slots, .. } = &mut self.props {
            if self.slots_at == SLOTS_BUF && slots.len() < slots.capacity() {
                slots.push(kind);
                return;
            }
        }
        self.push_slot_slow(kind, reach, sized);
    }

    /// [`Self::push_slot`] for the first two properties and for a full
    /// buffer.
    #[inline(never)]
    fn push_slot_slow(&mut self, kind: PropertyKind, reach: usize, sized: bool) {
        // A closure's first own property past its starting ones.
        self.unshare_slots(1);
        let PropStorage::Shaped { slots, .. } = &mut self.props else {
            return;
        };
        if self.slots_at == SLOTS_ONE {
            // The second property: both move to the buffer.
            self.slots_at = SLOTS_BUF;
            let first = std::mem::replace(
                &mut self.slot0,
                PropertyKind::Data {
                    value: Value::Undefined,
                },
            );
            if slots.capacity() < 2 {
                // A step other objects took before has a known reach: the
                // buffer is made for it at once, where growing into it would
                // reallocate once or twice more per object.
                let want = if sized { reach.clamp(2, 32) } else { 4 };
                *slots = spare_slots(want);
            }
            slots.push(first);
            slots.push(kind);
            return;
        }
        if slots.is_empty() && slots.capacity() == 0 {
            // The first property: inline.
            self.slot0 = kind;
            self.slots_at = SLOTS_ONE;
            return;
        }
        let len = slots.len();
        if sized && len == slots.capacity() {
            let want = reach.clamp(len + 1, (2 * (len + 1)).max(4));
            slots.reserve_exact(want - len);
        }
        slots.push(kind);
    }

    pub fn private_get(&self, id: u64) -> Option<&PrivateElement> {
        self.privates.as_ref().and_then(|p| p.get(&id))
    }

    /// Demote to dictionary mode: materialize the map from the shape chain +
    /// slots, preserving insertion order. One-way — a demoted object never
    /// re-promotes (docs §3.4). Idempotent; returns the map for follow-up
    /// mutation.
    fn demote(&mut self) -> &mut crate::fxhash::FxIndexMap<PropertyKey, Property> {
        if matches!(self.props, PropStorage::Shaped { .. }) {
            let slots = self.take_slots();
            if let PropStorage::Shaped { shape, .. } = std::mem::take(&mut self.props) {
                let mut map = crate::fxhash::FxIndexMap::with_capacity_and_hasher(
                    slots.len() + 1,
                    Default::default(),
                );
                for ((k, flags), kind) in shape.entries_in_order().into_iter().zip(slots) {
                    map.insert(k.clone(), Property::from_parts(kind, flags));
                }
                self.props = PropStorage::Dict(Box::new(map));
            }
        }
        match &mut self.props {
            PropStorage::Dict(m) => m,
            PropStorage::Shaped { .. } => unreachable!("just demoted"),
        }
    }

    // =====================================================================
    // Own-property accessor API (see docs/js-object-shapes-design.md §4,
    // Phase 1). This is the ONLY way the rest of the engine touches the
    // ordinary own-property storage; the map itself is module-private.
    //
    // The API mirrors `IndexMap`'s surface deliberately: the inline caches
    // and the kernel prop machinery depend on stable insertion-order slot
    // indices (`own_get_full` hands them out, `own_get_index[_mut]` uses
    // them), and probes are generic over `Equivalent<PropertyKey>` so the
    // alloc-free `StrKeyRef` guards keep working unchanged.
    // =====================================================================

    /// Whether some own property key is an array index (exact — see the
    /// field's invariant note).
    #[inline]
    pub fn has_idx_keys(&self) -> bool {
        self.has_idx_keys
    }

    /// The own property for `key`, if present.
    #[inline]
    pub fn own_get<Q>(&self, key: &Q) -> Option<PropRef<'_>>
    where
        Q: ?Sized + std::hash::Hash + indexmap::Equivalent<PropertyKey>,
    {
        match &self.props {
            PropStorage::Dict(m) => m.get(key).map(Property::as_ref),
            PropStorage::Shaped { shape, slots } => {
                let slots = live_slots!(self, slots);
                shape.find(key).map(|(slot, _, flags)| {
                    let kind = match slots.get(slot as usize) {
                        Some(kind) => kind,
                        None => self.shared_slot(slot as usize),
                    };
                    PropRef::shaped(kind, flags)
                })
            }
        }
    }

    /// Mutable access to the own property for `key`, if present.
    #[inline]
    pub fn own_get_mut<Q>(&mut self, key: &Q) -> Option<PropMut<'_>>
    where
        Q: ?Sized + std::hash::Hash + indexmap::Equivalent<PropertyKey>,
    {
        self.unshare_slots(0);
        match &mut self.props {
            PropStorage::Dict(m) => m.get_mut(key).map(Property::as_mut),
            PropStorage::Shaped { shape, slots } => {
                let slots = live_slots_mut!(self, slots);
                shape
                    .find(key)
                    .map(|(slot, _, flags)| PropMut::shaped(&mut slots[slot as usize], flags))
            }
        }
    }

    /// The own property for `key` with its insertion-order slot index (the
    /// index the inline caches and kernel prop localization cache; it is
    /// stable for the property's lifetime).
    #[inline]
    pub fn own_get_full<Q>(&self, key: &Q) -> Option<(usize, &PropertyKey, PropRef<'_>)>
    where
        Q: ?Sized + std::hash::Hash + indexmap::Equivalent<PropertyKey>,
    {
        match &self.props {
            PropStorage::Dict(m) => m.get_full(key).map(|(i, k, p)| (i, k, p.as_ref())),
            PropStorage::Shaped { shape, slots } => {
                let slots = live_slots!(self, slots);
                let (slot, k, flags) = shape.find(key)?;
                let kind = match slots.get(slot as usize) {
                    Some(kind) => kind,
                    None => self.shared_slot(slot as usize),
                };
                Some((slot as usize, k, PropRef::shaped(kind, flags)))
            }
        }
    }

    /// Mutable variant of [`Self::own_get_full`].
    #[inline]
    pub fn own_get_full_mut<Q>(&mut self, key: &Q) -> Option<(usize, &PropertyKey, PropMut<'_>)>
    where
        Q: ?Sized + std::hash::Hash + indexmap::Equivalent<PropertyKey>,
    {
        self.unshare_slots(0);
        match &mut self.props {
            PropStorage::Dict(m) => m.get_full_mut(key).map(|(i, k, p)| (i, k, p.as_mut())),
            PropStorage::Shaped { shape, slots } => {
                let slots = live_slots_mut!(self, slots);
                let (slot, k, flags) = shape.find(key)?;
                Some((
                    slot as usize,
                    k,
                    PropMut::shaped(&mut slots[slot as usize], flags),
                ))
            }
        }
    }

    /// Whether an own property for `key` exists.
    #[inline]
    pub fn own_contains_key<Q>(&self, key: &Q) -> bool
    where
        Q: ?Sized + std::hash::Hash + indexmap::Equivalent<PropertyKey>,
    {
        match &self.props {
            PropStorage::Dict(m) => m.contains_key(key),
            PropStorage::Shaped { shape, .. } => shape.lookup(key).is_some(),
        }
    }

    /// Insert (or replace, preserving insertion order) the own property for
    /// `key`, returning the previous property if any — `IndexMap::insert`
    /// semantics. Spec checks (extensibility, writability) are the CALLER's
    /// job, exactly as with the raw map.
    #[inline]
    pub fn own_insert(&mut self, key: PropertyKey, prop: Property) -> Option<Property> {
        self.unshare_slots(1);
        self.has_idx_keys |= key.array_index().is_some();
        match &mut self.props {
            PropStorage::Dict(m) => {
                let old = m.insert(key, prop);
                if old.is_none() && self.ic_watched {
                    bump_dict_epoch();
                }
                return old;
            }
            PropStorage::Shaped { shape, slots } => {
                let flags = prop.flags();
                if let Some((slot, _, old_flags)) = shape.find(&key) {
                    // Replacing at an existing key keeps slot order in both
                    // modes; the shape changes only with the attributes.
                    let slots = live_slots_mut!(self, slots);
                    let old = std::mem::replace(&mut slots[slot as usize], prop.kind);
                    if flags != old_flags {
                        let next = shape.with_flags_at(slot, flags);
                        *shape = next;
                    }
                    return Some(Property::from_parts(old, old_flags));
                }
                let len = if self.slots_at == SLOTS_ONE {
                    1
                } else {
                    slots.len()
                };
                if crate::shape::Shape::can_append(&key, len) {
                    let next = shape.transition_with(key, flags);
                    let reach = shape.note_step(&next);
                    // Another holder of `next` means objects have taken this
                    // step before: size the buffer as the cached path does.
                    let sized = Rc::strong_count(&next) > 1;
                    *shape = next;
                    if self.ic_watched {
                        bump_dict_epoch();
                    }
                    self.push_slot(prop.kind, reach, sized);
                    return None;
                }
            }
        }
        // Shaped, but the key must not join the transition tree
        // (integer-index spam): fall to dictionary mode.
        self.demote().insert(key, prop)
    }

    /// Remove the own property for `key`, preserving the insertion order of
    /// the remaining properties (`shift_remove` semantics — enumeration
    /// order is observable).
    #[inline]
    pub fn own_remove<Q>(&mut self, key: &Q) -> Option<Property>
    where
        Q: ?Sized + std::hash::Hash + indexmap::Equivalent<PropertyKey>,
    {
        if self.slots_at == SLOTS_SHARED && !self.own_contains_key(key) {
            // Deleting an absent key changes nothing.
            return None;
        }
        self.unshare_slots(0);
        if let PropStorage::Shaped { shape, slots } = &mut self.props {
            // Deleting an absent key changes nothing: stay shaped.
            let (slot, _, flags) = shape.find(key)?;
            // One of the last few keys, on an object that has not made a
            // habit of it: move to the shape without the key (the keys
            // after it are re-appended) and close the gap in the slots. An
            // object that sheds the bookkeeping keys a library hung on it,
            // as it is torn down, stays shaped for the rest of its life.
            let after = shape.len() as u32 - 1 - slot;
            if after <= SHAPED_DELETE_TAIL && self.shaped_deletes < SHAPED_DELETES {
                self.shaped_deletes += 1;
                let next = shape.without_slot(slot);
                *shape = next;
                let kind = if self.slots_at == SLOTS_ONE {
                    self.slots_at = SLOTS_BUF;
                    std::mem::replace(
                        &mut self.slot0,
                        PropertyKind::Data {
                            value: Value::Undefined,
                        },
                    )
                } else {
                    slots.remove(slot as usize)
                };
                if self.has_idx_keys {
                    self.has_idx_keys = self.own_keys_iter().any(|k| k.array_index().is_some());
                }
                return Some(Property::from_parts(kind, flags));
            }
            // Anything else shifts the slot indices of a long tail, or is
            // an object used as a map: a private dictionary fits both
            // better (docs §3.4).
            self.demote();
        }
        let removed = match &mut self.props {
            PropStorage::Dict(m) => m.shift_remove(key),
            PropStorage::Shaped { .. } => unreachable!("demoted above"),
        };
        if self.ic_watched && removed.is_some() {
            bump_dict_epoch();
        }
        if self.has_idx_keys && removed.is_some() {
            // Deletes are rare and already O(n) (shift_remove); keep the
            // flag exact by recounting.
            self.has_idx_keys = self.own_keys_iter().any(|k| k.array_index().is_some());
        }
        removed
    }

    /// Whether any own property is an enumerable string-keyed one — the
    /// prototype-level test of the for-in fast path. Checks the slot flags
    /// FIRST and fetches a key only for an enumerable hit: standard
    /// prototypes are entirely non-enumerable, and the shaped `own_iter`'s
    /// per-step `key_at` parent-chain walk (O(len²) hops over
    /// `Object.prototype`'s dozen properties, every enumerate) is exactly
    /// what this scan exists to skip.
    #[inline]
    pub fn has_enumerable_str_prop(&self) -> bool {
        match &self.props {
            PropStorage::Shaped { shape, .. } => shape.has_enumerable_str_key(),
            PropStorage::Dict(m) => m
                .iter()
                .any(|(k, p)| p.enumerable && matches!(k, PropertyKey::Str(_))),
        }
    }

    /// Whether EVERY own property is enumerable — the condition for using
    /// the shape's cached for-in plan. A shape records its keys'
    /// attributes, so this is one flag of the shape.
    #[inline]
    pub fn all_own_enumerable(&self) -> bool {
        match &self.props {
            PropStorage::Shaped { shape, .. } => shape.all_enumerable(),
            // Dictionary mode has no shape, so no plan to qualify.
            PropStorage::Dict(_) => false,
        }
    }

    /// The current shape, when the storage is shaped (`None` in dictionary
    /// mode). Shape identity (`Rc::ptr_eq`) pins the whole key layout — the
    /// basis of the (shape, slot) inline caches (docs §3.3).
    #[inline]
    pub fn own_shape(&self) -> Option<&Rc<crate::shape::Shape>> {
        match &self.props {
            PropStorage::Shaped { shape, .. } => Some(shape),
            PropStorage::Dict(_) => None,
        }
    }

    /// Mark this dictionary-mode object as a level of a cached prototype-chain
    /// lookup, so later key-set changes invalidate that cache. Returns
    /// `false` (and marks nothing) for a shaped object.
    #[inline]
    pub fn watch_for_ic(&mut self) -> bool {
        match &self.props {
            PropStorage::Dict(_) => {
                self.ic_watched = true;
                true
            }
            PropStorage::Shaped { .. } => false,
        }
    }

    /// [`Self::own_append_cached`] for the case that makes no call: the
    /// object is extensible, not watched by a chain cache, already has its
    /// properties in the slot buffer and room there for one more, and
    /// `value` clones inline ([`Value::clone_inline`]). The CALLER must
    /// have checked that the object's shape is the transition's `from`.
    /// Returns the old shape, for the caller to let go of once nothing
    /// else is left to do; `None` (and nothing done) otherwise.
    #[inline]
    pub(crate) fn own_append_quick(
        &mut self,
        to: &Rc<crate::shape::Shape>,
        value: &Value,
    ) -> Option<Rc<crate::shape::Shape>> {
        if !self.extensible || self.ic_watched || self.slots_at != SLOTS_BUF {
            return None;
        }
        let PropStorage::Shaped { shape, slots } = &mut self.props else {
            return None;
        };
        if slots.len() >= slots.capacity() {
            return None;
        }
        let v = value.clone_inline()?;
        let reach = shape.note_step(to);
        let old = std::mem::replace(shape, to.clone());
        // The checks above are `push_slot`'s own: it stores in place.
        self.push_slot(PropertyKind::Data { value: v }, reach, true);
        Some(old)
    }

    /// [`Self::own_append_cached`] when the CALLER has checked that the
    /// object's shape is the transition's `from`, taking `to` by value:
    /// `false` (nothing done) for a non-extensible object.
    #[inline(never)]
    pub(crate) fn own_append_at_from(
        &mut self,
        to: Rc<crate::shape::Shape>,
        value: &Value,
    ) -> bool {
        if !self.extensible {
            return false;
        }
        let PropStorage::Shaped { shape, .. } = &mut self.props else {
            return false;
        };
        let reach = shape.note_step(&to);
        *shape = to;
        if self.ic_watched {
            bump_dict_epoch();
        }
        self.push_slot(
            PropertyKind::Data {
                value: value.clone(),
            },
            reach,
            true,
        );
        true
    }

    /// Overwrite the data value at slot `i` of a shaped object; `false`
    /// (and nothing done) when the slot is not a data property. The caller
    /// has checked the shape, as for [`Self::own_shaped_kind_at_mut`]. A
    /// value that clones inline is stored with no call (one that releases
    /// the old value comes last); any other is [`Self::own_put_slow`]'s.
    #[inline(always)]
    pub(crate) fn own_put_cached(&mut self, i: usize, value: &Value) -> bool {
        let Some(PropertyKind::Data { value: cell }) = self.own_shaped_kind_at_mut(i) else {
            return false;
        };
        let Some(v) = value.clone_inline() else {
            return Self::own_put_slow(cell, value);
        };
        Value::put(cell, v);
        true
    }

    /// [`Self::own_put_cached`] for a value whose clone is out of line.
    #[inline(never)]
    fn own_put_slow(cell: &mut Value, value: &Value) -> bool {
        *cell = value.clone();
        true
    }

    /// Append a default data property by a CACHED shape transition: valid
    /// only when the object is currently at `from`, and `to` is `from` plus
    /// the key being added (the caller's cache established both). Returns
    /// the value back when the object is no longer at `from`.
    #[inline]
    pub fn own_append_cached(
        &mut self,
        from: &Rc<crate::shape::Shape>,
        to: &Rc<crate::shape::Shape>,
        value: Value,
    ) -> Result<(), Value> {
        match &mut self.props {
            PropStorage::Shaped { shape, .. } if Rc::ptr_eq(shape, from) => {
                // A cached step is one other objects have taken before, so
                // the shape's reach is a real prediction: size a full buffer
                // for it (at most doubling past the default growth, so a
                // lineage that branches wastes little) instead of 4-8-16-32.
                let reach = from.note_step(to);
                *shape = to.clone();
                if self.ic_watched {
                    bump_dict_epoch();
                }
                self.push_slot(PropertyKind::Data { value }, reach, true);
                Ok(())
            }
            _ => Err(value),
        }
    }

    /// The property at slot `i` WITHOUT retrieving its key — for
    /// shape-verified cache hits, where shape identity already pins the key
    /// at every slot.
    #[inline]
    pub fn own_prop_at(&self, i: usize) -> Option<PropRef<'_>> {
        match &self.props {
            PropStorage::Shaped { shape, slots } => live_slots!(self, slots)
                .get(i)
                .or_else(|| self.shared_slots().get(i))
                .map(|k| PropRef::shaped(k, shape.flags_at(i as u32))),
            PropStorage::Dict(m) => m.get_index(i).map(|(_, p)| p.as_ref()),
        }
    }

    /// Mutable variant of [`Self::own_prop_at`].
    #[inline]
    pub fn own_prop_at_mut(&mut self, i: usize) -> Option<PropMut<'_>> {
        self.unshare_slots(0);
        match &mut self.props {
            PropStorage::Shaped { shape, slots } => live_slots_mut!(self, slots)
                .get_mut(i)
                .map(|k| PropMut::shaped(k, shape.flags_at(i as u32))),
            PropStorage::Dict(m) => m.get_index_mut(i).map(|(_, p)| p.as_mut()),
        }
    }

    /// The kind (value or accessor pair) at slot `i`, without the
    /// property's attributes: all a cached READ needs, and for a shaped
    /// object one load from the slot buffer with no look at the shape.
    /// `None` for a closure's shared starting slots: callers treat it as a
    /// cache miss (see [`Self::own_kind_at_or_shared`]).
    #[inline]
    pub fn own_kind_at(&self, i: usize) -> Option<&PropertyKind> {
        match &self.props {
            // The buffer first: only an object with a single property
            // misses there and has it inline.
            PropStorage::Shaped { slots, .. } => match slots.get(i) {
                Some(k) => Some(k),
                None if i == 0 && self.slots_at == SLOTS_ONE => Some(&self.slot0),
                None => None,
            },
            PropStorage::Dict(m) => m.get_index(i).map(|(_, p)| &p.kind),
        }
    }

    /// [`Self::own_kind_at`], always inlined: for the cache paths that read
    /// a slot off an object other than the receiver (a prototype), where the
    /// call would otherwise stay out of line.
    #[inline(always)]
    pub fn own_kind_at_inline(&self, i: usize) -> Option<&PropertyKind> {
        match &self.props {
            PropStorage::Shaped { slots, .. } => match slots.get(i) {
                Some(k) => Some(k),
                None if i == 0 && self.slots_at == SLOTS_ONE => Some(&self.slot0),
                None => None,
            },
            PropStorage::Dict(m) => m.get_index(i).map(|(_, p)| &p.kind),
        }
    }

    /// [`Self::own_kind_at`] that also finds a closure's shared starting
    /// slots ([`SLOTS_SHARED`]), which the cached paths above leave to
    /// their miss path: the cold half of a cached read.
    #[inline(never)]
    pub fn own_kind_at_or_shared(&self, i: usize) -> Option<&PropertyKind> {
        self.own_kind_at(i).or_else(|| self.shared_slots().get(i))
    }

    /// Mutable variant of [`Self::own_kind_at`] for a SHAPED object (`None`
    /// in dictionary mode). The caller must already know the slot is
    /// writable — a cache that recorded a writable data property under the
    /// object's current shape does, because a shape fixes its attributes.
    /// `None` for a closure's shared starting slots, which only the
    /// general write paths change (they give it a buffer first).
    #[inline]
    pub fn own_shaped_kind_at_mut(&mut self, i: usize) -> Option<&mut PropertyKind> {
        match &mut self.props {
            PropStorage::Shaped { slots, .. } => match slots.get_mut(i) {
                Some(k) => Some(k),
                None if i == 0 && self.slots_at == SLOTS_ONE => Some(&mut self.slot0),
                None => None,
            },
            PropStorage::Dict(_) => None,
        }
    }

    /// The own property at insertion-order slot `i` (IC/kernel verification:
    /// callers compare the returned key against the expected one).
    #[inline]
    pub fn own_get_index(&self, i: usize) -> Option<(&PropertyKey, PropRef<'_>)> {
        match &self.props {
            PropStorage::Dict(m) => m.get_index(i).map(|(k, p)| (k, p.as_ref())),
            PropStorage::Shaped { shape, slots } => {
                let (k, flags) = shape.entry_at(i as u32)?;
                let kind = live_slots!(self, slots)
                    .get(i)
                    .or_else(|| self.shared_slots().get(i))?;
                Some((k, PropRef::shaped(kind, flags)))
            }
        }
    }

    /// Mutable variant of [`Self::own_get_index`].
    #[inline]
    pub fn own_get_index_mut(&mut self, i: usize) -> Option<(&PropertyKey, PropMut<'_>)> {
        self.unshare_slots(0);
        match &mut self.props {
            PropStorage::Dict(m) => m.get_index_mut(i).map(|(k, p)| (k, p.as_mut())),
            PropStorage::Shaped { shape, slots } => {
                let (k, flags) = shape.entry_at(i as u32)?;
                Some((
                    k,
                    PropMut::shaped(live_slots_mut!(self, slots).get_mut(i)?, flags),
                ))
            }
        }
    }

    /// Read, and fold into a word, a value from each memory block the
    /// tracer is about to walk for this object: the prototype field (the
    /// heap slot's second cache line), both ends of the property buffer and
    /// the start of an array's element buffer. The collector does this for
    /// a batch of objects before tracing them (see `Vm::collect`), so that
    /// those reads are under way together. Only reads: what it returns
    /// means nothing.
    #[inline]
    pub(crate) fn trace_touch(&self) -> usize {
        let mut h = self.proto.map_or(0, |p| p.ptr_id());
        if let PropStorage::Shaped { slots, .. } = &self.props {
            for k in [slots.first(), slots.last()].into_iter().flatten() {
                if let PropertyKind::Data { value } = k {
                    h ^= matches!(value, Value::Object(_)) as usize;
                }
            }
        }
        if let Internal::Array(v) = &self.internal {
            if let Some(x) = v.first() {
                h ^= matches!(x, Value::Object(_)) as usize;
            }
        }
        h
    }

    /// Trace every own property's references (the collector's mark step):
    /// a pass over the slots that needs neither keys nor attributes.
    #[inline]
    pub(crate) fn own_trace(&self, t: &mut crate::gc::Tracer) {
        use crate::gc::Trace;
        match &self.props {
            // Shared starting slots are not visited: they hold no object
            // (a number, a string and the pending-prototype marker).
            PropStorage::Shaped { slots, .. } => {
                for kind in live_slots!(self, slots) {
                    kind.trace(t);
                }
            }
            PropStorage::Dict(m) => {
                for p in m.values() {
                    p.kind.trace(t);
                }
            }
        }
    }

    /// Number of own properties in the ordinary storage.
    #[inline]
    pub fn own_len(&self) -> usize {
        match &self.props {
            PropStorage::Dict(m) => m.len(),
            PropStorage::Shaped { slots, .. } => all_slots!(self, slots).len(),
        }
    }

    /// `true` when the ordinary own-property storage is empty — the guard
    /// Whether this object's own storage provably lacks a `toJSON` key —
    /// `Shaped` answers from the shape's immutable cache, `Dict` does one
    /// hash probe. (The JSON stringifier's per-node fast path.)
    #[inline]
    pub fn own_lacks_to_json(&self) -> bool {
        match &self.props {
            PropStorage::Dict(m) => m.get(&PropertyKey::str("toJSON")).is_none(),
            PropStorage::Shaped { shape, .. } => shape.lacks_to_json(),
        }
    }

    /// every dense-array/exotic fast path checks ("nothing reified can
    /// shadow").
    #[inline]
    pub fn own_is_empty(&self) -> bool {
        match &self.props {
            PropStorage::Dict(m) => m.is_empty(),
            PropStorage::Shaped { slots, .. } => self.slots_at == SLOTS_BUF && slots.is_empty(),
        }
    }

    /// Iterate own properties in insertion order.
    #[inline]
    pub fn own_iter(&self) -> OwnIter<'_> {
        match &self.props {
            PropStorage::Dict(m) => OwnIter::Dict(m.iter()),
            PropStorage::Shaped { shape, slots } if slots.len() <= ITER_WALK_MAX => {
                OwnIter::Shaped {
                    shape,
                    slots: all_slots!(self, slots),
                    pos: 0,
                }
            }
            PropStorage::Shaped { shape, slots } => OwnIter::ShapedWide {
                keys: shape.entries_in_order().into_iter(),
                slots: slots.iter(),
            },
        }
    }

    /// Iterate own property keys in insertion order.
    #[inline]
    pub fn own_keys_iter(&self) -> OwnKeys<'_> {
        match &self.props {
            PropStorage::Dict(m) => OwnKeys::Dict(m.keys()),
            PropStorage::Shaped { shape, slots } if slots.len() <= ITER_WALK_MAX => {
                OwnKeys::Shaped {
                    shape,
                    pos: 0,
                    len: all_slots!(self, slots).len() as u32,
                }
            }
            PropStorage::Shaped { shape, .. } => {
                OwnKeys::ShapedWide(shape.keys_in_order().into_iter())
            }
        }
    }

    /// Pre-size the storage for `n` additional properties.
    #[inline]
    pub fn own_reserve(&mut self, n: usize) {
        self.unshare_slots(n);
        match &mut self.props {
            PropStorage::Dict(m) => m.reserve(n),
            PropStorage::Shaped { slots, .. } => slots.reserve(n),
        }
    }

    /// Mark this object, of either mode, as part of the prototype chain of a
    /// cached property-adding write: from now on a key it gains, or another
    /// prototype it is given, moves the epoch.
    #[inline]
    pub fn watch_chain_level(&mut self) {
        self.ic_watched = true;
    }

    /// Replace the `[[Prototype]]`. Caches that pinned a prototype chain by
    /// the identity of its first object rely on this to hear of the change.
    #[inline]
    pub fn set_proto(&mut self, proto: Option<JsObject>) {
        if self.ic_watched {
            bump_dict_epoch();
        }
        self.proto = proto;
    }

    /// Allocated capacity of the storage (0 ⇔ nothing allocated yet).
    #[inline]
    pub fn own_capacity(&self) -> usize {
        match &self.props {
            PropStorage::Dict(m) => m.capacity(),
            PropStorage::Shaped { slots, .. } => {
                slots.capacity().max(all_slots!(self, slots).len())
            }
        }
    }

    /// Drop every own property (GC edge-clearing).
    #[inline]
    pub fn own_clear(&mut self) {
        self.has_idx_keys = false;
        if self.ic_watched {
            bump_dict_epoch();
        }
        match &mut self.props {
            PropStorage::Dict(m) => m.clear(),
            PropStorage::Shaped { shape, slots } => {
                slots.clear();
                *shape = shape.root();
                self.slots_at = SLOTS_BUF;
                self.slot0 = PropertyKind::Data {
                    value: Value::Undefined,
                };
            }
        }
    }

    /// Replace the whole storage with a pre-built map (object-literal
    /// template instantiation).
    #[inline]
    pub fn set_props_map(&mut self, map: crate::fxhash::FxIndexMap<PropertyKey, Property>) {
        self.has_idx_keys = map.keys().any(|k| k.array_index().is_some());
        if self.ic_watched {
            bump_dict_epoch();
        }
        // An inline slot belongs to the shaped storage being replaced.
        drop(self.take_slots());
        self.props = PropStorage::Dict(Box::new(map));
    }

    /// Take every own property VALUE, leaving the storage empty (teardown /
    /// cycle breaking — the keys are not needed to break value edges, and a
    /// shaped object must not pay a key-cloning dictionary materialization
    /// just to be dropped).
    #[inline]
    pub fn take_props_values(&mut self) -> PropsIntoValues {
        self.has_idx_keys = false;
        if self.ic_watched {
            bump_dict_epoch();
        }
        let slots = self.take_slots();
        match std::mem::take(&mut self.props) {
            PropStorage::Dict(m) => PropsIntoValues::Dict(m.into_values()),
            PropStorage::Shaped { .. } => PropsIntoValues::Slots(slots.into_iter()),
        }
    }
    /// Does `props` hold a (reified) entry for the array index `idx`?
    /// Alloc-free: the index is formatted into a stack buffer and probed via
    /// [`StrKeyRef`], so hot fast-path guards can call this per element.
    pub fn has_index_prop(&self, idx: u32) -> bool {
        if self.own_is_empty() {
            return false;
        }
        let mut buf = [0u8; 10];
        self.own_contains_key(&StrKeyRef(fmt_index(idx, &mut buf)))
    }
    /// Append a private element; `false` (no insert) when `id` is already
    /// present — the caller's duplicate-initialization TypeError.
    pub fn private_add(&mut self, id: u64, el: PrivateElement) -> bool {
        let table = self.privates.get_or_insert_with(Default::default);
        if table.contains_key(&id) {
            return false;
        }
        table.insert(id, el);
        true
    }
    pub fn is_callable(&self) -> bool {
        match &self.internal {
            Internal::Function(_) => true,
            // A proxy is callable iff it captured `[[Call]]` at creation.
            Internal::Proxy(p) => p.callable,
            _ => false,
        }
    }
    pub fn is_array(&self) -> bool {
        matches!(self.internal, Internal::Array(_))
    }

    /// An Array exotic object's `length`.
    ///
    /// `length` is normally DERIVED from the dense backing store, but it is
    /// reified into `props` whenever it can no longer be: a non-writable
    /// `length` (freeze/`defineProperty`) records its attributes there, and a
    /// `length` past the dense-storage ceiling records the SPARSE TAIL — the
    /// indices in `[dense.len(), length)`, which live in `props` (or nowhere,
    /// as holes) rather than in the vec. The reified entry always wins.
    pub fn array_length(&self) -> u32 {
        let dense = match &self.internal {
            Internal::Array(arr) => arr.len() as u32,
            _ => return 0,
        };
        // No props at all (the overwhelmingly common array) => derived. This
        // early-out keeps the generic index-write path free of a key
        // allocation + map probe.
        if self.own_is_empty() {
            return dense;
        }
        if let Some(p) = self.own_get(&PropertyKey::str("length")) {
            if let Some(Value::Number(n)) = p.value() {
                return *n as u32;
            }
        }
        dense
    }

    /// True when the array's whole `[0, length)` range is held in the dense
    /// backing store — i.e. there is no sparse tail. Every dense fast path
    /// that treats `arr.len()` as `length` requires this.
    pub fn array_is_dense(&self) -> bool {
        match &self.internal {
            Internal::Array(arr) => {
                self.own_is_empty() || self.array_length() as usize == arr.len()
            }
            _ => false,
        }
    }

    /// Reify (or clear) the `length` entry so it reports `len` with `writable`.
    /// Clearing is only possible when `len` is exactly the dense count and
    /// `length` stays writable — otherwise the entry is what carries the value.
    fn array_reify_length(&mut self, len: u32, writable: bool) {
        let dense = match &self.internal {
            Internal::Array(arr) => arr.len(),
            _ => 0,
        };
        if writable && len as usize == dense {
            // Derived again: drop any reified entry (nothing to drop when the
            // map is empty — the common `arr.length = n` shrink).
            if !self.own_is_empty() {
                self.own_remove(&PropertyKey::str("length"));
            }
        } else {
            self.own_insert(
                PropertyKey::str("length"),
                Property {
                    kind: PropertyKind::Data {
                        value: Value::Number(len as f64),
                    },
                    writable,
                    enumerable: false,
                    configurable: false,
                },
            );
        }
    }

    /// The storage half of `ArraySetLength`: resize the dense store, delete the
    /// index properties at or past `new_len` (the spec's "every property whose
    /// name is an array index not smaller than the new length is deleted"),
    /// and record the resulting `length`/`writable` state.
    pub fn array_set_length(&mut self, new_len: u32, writable: bool) {
        let n = new_len as usize;
        if let Internal::Array(arr) = &mut self.internal {
            if n < arr.len() {
                arr.truncate(n);
            } else if n <= MAX_DENSE_ARRAY {
                // Growing introduces HOLES, not undefined slots.
                arr.resize(n, Value::Hole);
            }
            // n > MAX_DENSE_ARRAY: the tail past `arr.len()` stays sparse.
        }
        if !self.own_is_empty() {
            let dropped: Vec<PropertyKey> = self
                .own_keys_iter()
                .filter(|k| k.array_index().is_some_and(|i| i >= new_len))
                .cloned()
                .collect();
            for k in dropped {
                self.own_remove(&k);
            }
        }
        self.array_reify_length(new_len, writable);
    }

    /// Grow an array's `length` to cover a newly created index, keeping the
    /// current `writable` state. No-op when `length` already covers it.
    pub fn array_grow_length(&mut self, needed: u32) {
        // With no props, `length` IS the dense count and the caller has
        // already grown the backing store to cover the index.
        if self.own_is_empty() || needed <= self.array_length() {
            return;
        }
        let writable = self
            .own_get(&PropertyKey::str("length"))
            .map(|p| p.writable)
            .unwrap_or(true);
        self.array_reify_length(needed, writable);
    }
    pub fn class_name(&self) -> &'static str {
        match &self.internal {
            Internal::Ordinary => "Object",
            Internal::Array(_) => "Array",
            Internal::Function(_) => "Function",
            Internal::Error => "Error",
            Internal::Boolean(_) => "Boolean",
            Internal::Number(_) => "Number",
            Internal::StringObj(_) => "String",
            Internal::Symbol(_) => "Symbol",
            Internal::Map(_) => "Map",
            Internal::Set(_) => "Set",
            Internal::WeakMap(_) => "WeakMap",
            Internal::WeakSet(_) => "WeakSet",
            Internal::Promise(_) => "Promise",
            Internal::Generator(_) => "Generator",
            Internal::Date(_) => "Date",
            Internal::Arguments(_) => "Arguments",
            Internal::Iterator(_) => "Iterator",
            Internal::ArrayBuffer(_) => "ArrayBuffer",
            Internal::TypedArray(_) => "TypedArray",
            Internal::DataView(_) => "DataView",
            Internal::BigIntObj(_) => "BigInt",
            Internal::Proxy(_) => "Proxy",
            Internal::ModuleNamespace(_) => "Module",
            Internal::Temporal(_) => "Temporal",
            Internal::IteratorHelper(_) => "Object",
            Internal::RegExpStringIterator(_) => "Object",
        }
    }
}

/// Exotic behaviors / internal slots.
pub enum Internal {
    Ordinary,
    /// Dense array storage. The `length` property is derived from this vec.
    Array(Vec<Value>),
    Function(FunctionInner),
    Error,
    Boolean(bool),
    Number(f64),
    StringObj(JsString),
    Symbol(JsSymbol),
    Map(Box<crate::fxhash::FxIndexMap<MapKey, Value>>),
    Set(Box<crate::fxhash::FxIndexMap<MapKey, ()>>),
    /// WeakMap/WeakSet. Our GC is reference-counting with no weak references, so
    /// these hold strong refs — observationally identical for all of Test262
    /// (which cannot force collection); only `WeakRef`/`FinalizationRegistry`
    /// expose collection and remain unsupported (determinism contract).
    WeakMap(Box<crate::fxhash::FxIndexMap<MapKey, Value>>),
    WeakSet(Box<crate::fxhash::FxIndexMap<MapKey, ()>>),
    /// Boxed: `PromiseData` is the largest inline payload (104 bytes) and
    /// promises are allocation-rare next to plain objects — boxing it (and
    /// `NamespaceData`) shrinks EVERY `ObjectData` by ~32 bytes.
    Promise(Box<crate::vm::PromiseData>),
    Generator(Box<crate::vm::GeneratorData>),
    Date(f64),
    /// The `arguments` exotic object. For a MAPPED one (sloppy, simple
    /// parameter list) the vec aliases each index to its parameter's live
    /// cell (`None` = unmapped index); empty for unmapped arguments.
    Arguments(Vec<Option<Rc<RefCell<Value>>>>),
    /// A built-in iterator over an array/string/Map/Set.
    Iterator(Box<IterState>),
    /// Raw byte buffer backing typed arrays / data views. `None` = detached.
    ArrayBuffer(Option<Vec<u8>>),
    /// A typed-array view onto an `ArrayBuffer`.
    TypedArray(TypedArrayData),
    /// A `DataView` onto an `ArrayBuffer`.
    DataView(DataViewData),
    /// Boxed BigInt (Object(new BigInt-wrapper)); holds the primitive.
    BigIntObj(Rc<BigInt>),
    /// A Proxy exotic object: forwards internal methods to `handler` traps,
    /// defaulting to `target`. `revoked` clears both once `revoke()` is called.
    Proxy(ProxyData),
    /// A Module Namespace exotic object (`import * as ns` / dynamic
    /// `import()` result): null prototype, non-extensible, exports exposed as
    /// live {writable:true, enumerable:true, configurable:false} data
    /// properties whose [[Set]] always fails and whose [[Delete]] refuses.
    ModuleNamespace(Box<NamespaceData>),
    /// A `Temporal.*` object. The spec arithmetic lives in `temporal_rs`; the
    /// slot holds the immutable backing value (no JS references, so the GC
    /// treats it as a leaf).
    Temporal(Box<TemporalSlot>),
    /// An Iterator Helper (`Iterator.prototype.map/filter/take/drop/flatMap`
    /// result) or an `Iterator.from` wrapper: a generator-like object driving
    /// an underlying iterator record through one transformation.
    IteratorHelper(Box<IteratorHelperData>),
    /// A RegExp String Iterator (`String.prototype.matchAll` /
    /// `RegExp.prototype[@@matchAll]` result). The brand
    /// %RegExpStringIteratorPrototype%.next checks for.
    RegExpStringIterator(Box<RegExpStringIterData>),
}

/// State backing an `Internal::RegExpStringIterator` object (spec
/// CreateRegExpStringIterator's internal slots).
pub struct RegExpStringIterData {
    /// The matcher object ([[IteratingRegExp]]).
    pub matcher: Value,
    /// The subject string ([[IteratedString]]).
    pub string: JsString,
    pub global: bool,
    pub unicode: bool,
    pub done: bool,
}

/// State backing an `Internal::IteratorHelper` object.
pub struct IteratorHelperData {
    /// Underlying iterator record: the iterator object and its `next` method
    /// captured at helper creation (GetIteratorDirect).
    pub iter: Value,
    pub next: Value,
    /// Helper completed (a done result was produced, an error unwound it, or
    /// `return()` closed it).
    pub done: bool,
    /// Re-entrancy guard — resuming a helper from inside its own callback
    /// throws, matching generator semantics.
    pub running: bool,
    /// Zero-based count of values taken from the underlying iterator, passed
    /// as the second callback argument for map/filter/flatMap.
    pub counter: f64,
    pub kind: HelperKind,
}

/// Which transformation an iterator helper applies.
pub enum HelperKind {
    /// `map(mapper)`.
    Map(Value),
    /// `filter(predicate)`.
    Filter(Value),
    /// `take(limit)`: values remaining to yield (integer or +∞).
    Take(f64),
    /// `drop(limit)`: values still to skip (integer or +∞).
    Drop(f64),
    /// `flatMap(mapper)`: `inner` is the live inner iterator record, if any.
    FlatMap {
        mapper: Value,
        inner: Option<(Value, Value)>,
    },
    /// `Iterator.from` wrap: forwards `next`/`return` to the record verbatim.
    Wrap,
}

/// The backing value of a `Temporal.*` object (see `Internal::Temporal`).
pub enum TemporalSlot {
    Instant(temporal_rs::Instant),
    Duration(temporal_rs::Duration),
    PlainDate(temporal_rs::PlainDate),
    PlainTime(temporal_rs::PlainTime),
    PlainDateTime(temporal_rs::PlainDateTime),
    PlainYearMonth(temporal_rs::PlainYearMonth),
    PlainMonthDay(temporal_rs::PlainMonthDay),
    ZonedDateTime(temporal_rs::ZonedDateTime),
}

/// Backing slots for a Module Namespace exotic object: export name → the
/// module's live binding cell, pre-sorted by name (spec: ascending code-unit
/// order). Reads go through the cell so post-snapshot reassignment in the
/// module is observable; an uninitialized (TDZ) cell read throws.
pub struct NamespaceData {
    pub exports: IndexMap<JsString, Rc<RefCell<Value>>>,
}

/// Backing slots for a Proxy exotic object.
pub struct ProxyData {
    pub target: JsObject,
    pub handler: JsObject,
    pub revoked: bool,
    /// Whether the proxy exposes `[[Call]]` — fixed at creation from the
    /// target's callability (spec ProxyCreate). It survives revocation, so
    /// `IsCallable`/`typeof` of a revoked function proxy stays `"function"`.
    pub callable: bool,
}

/// Element type of a typed array.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TAKind {
    I8,
    U8,
    U8Clamped,
    I16,
    U16,
    I32,
    U32,
    F32,
    F64,
    I64,
    U64,
}

impl TAKind {
    pub fn bytes(self) -> usize {
        match self {
            TAKind::I8 | TAKind::U8 | TAKind::U8Clamped => 1,
            TAKind::I16 | TAKind::U16 => 2,
            TAKind::I32 | TAKind::U32 | TAKind::F32 => 4,
            TAKind::F64 | TAKind::I64 | TAKind::U64 => 8,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            TAKind::I8 => "Int8Array",
            TAKind::U8 => "Uint8Array",
            TAKind::U8Clamped => "Uint8ClampedArray",
            TAKind::I16 => "Int16Array",
            TAKind::U16 => "Uint16Array",
            TAKind::I32 => "Int32Array",
            TAKind::U32 => "Uint32Array",
            TAKind::F32 => "Float32Array",
            TAKind::F64 => "Float64Array",
            TAKind::I64 => "BigInt64Array",
            TAKind::U64 => "BigUint64Array",
        }
    }
    /// Whether elements are BigInt values (vs. JS numbers).
    pub fn is_bigint(self) -> bool {
        matches!(self, TAKind::I64 | TAKind::U64)
    }
    pub fn all() -> [TAKind; 11] {
        [
            TAKind::I8,
            TAKind::U8,
            TAKind::U8Clamped,
            TAKind::I16,
            TAKind::U16,
            TAKind::I32,
            TAKind::U32,
            TAKind::F32,
            TAKind::F64,
            TAKind::I64,
            TAKind::U64,
        ]
    }
}

pub struct TypedArrayData {
    pub buffer: JsObject,
    pub byte_offset: usize,
    pub length: usize,
    pub kind: TAKind,
    /// True for an auto-length view on a resizable buffer: its length tracks the
    /// buffer's current byte length rather than being fixed at construction.
    pub length_tracking: bool,
}

pub struct DataViewData {
    pub buffer: JsObject,
    pub byte_offset: usize,
    pub byte_length: usize,
    /// True for an auto-length view on a resizable buffer (no explicit length):
    /// its byteLength tracks the buffer's current byte length.
    pub length_tracking: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum IterKind {
    ArrayKeys,
    ArrayValues,
    ArrayEntries,
    StringChars,
    MapKeys,
    MapValues,
    MapEntries,
    SetValues,
    SetEntries,
}

pub struct IterState {
    pub target: Option<JsObject>,
    pub string: Option<JsString>,
    /// Lazily-built UTF-16 view of `string` for `StringChars` stepping.
    /// Strings are immutable, so this is a pure cache: without it every
    /// `next()` re-converts the whole string and iteration goes quadratic.
    /// Not snapshotted — a decoded iterator rebuilds it on first step.
    pub string_units: Option<std::rc::Rc<Vec<u16>>>,
    pub index: usize,
    pub kind: IterKind,
    pub done: bool,
    /// Map and Set iterators: the position, shared with the collection's
    /// cursor table so that deleting an entry before it moves it back
    /// (`Vm::coll_cursor`); `index` is unused for them. `None` for every
    /// other kind.
    pub cursor: Option<std::rc::Rc<std::cell::Cell<usize>>>,
}

/// A `SameValueZero`-keyed map/set key (NaN equal to NaN, +0 equal to -0).
#[derive(Clone)]
pub struct MapKey(pub Value);

impl PartialEq for MapKey {
    fn eq(&self, other: &Self) -> bool {
        same_value_zero(&self.0, &other.0)
    }
}
impl Eq for MapKey {}
impl std::hash::Hash for MapKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        match &self.0 {
            Value::Undefined | Value::Uninitialized | Value::Hole => 0u8.hash(state),
            Value::Null => 1u8.hash(state),
            Value::Bool(b) => {
                2u8.hash(state);
                b.hash(state);
            }
            Value::Number(n) => {
                3u8.hash(state);
                // Normalize -0 to +0 and NaN to a canonical bit pattern.
                let norm = if *n == 0.0 {
                    0.0f64
                } else if n.is_nan() {
                    f64::NAN
                } else {
                    *n
                };
                norm.to_bits().hash(state);
            }
            Value::String(s) => {
                4u8.hash(state);
                s.hash(state);
            }
            Value::Symbol(s) => {
                5u8.hash(state);
                s.hash(state);
            }
            Value::BigInt(n) => {
                7u8.hash(state);
                n.hash(state);
            }
            Value::Object(o) => {
                6u8.hash(state);
                o.ptr_id().hash(state);
            }
        }
    }
}

/// `SameValueZero`: like `===` but NaN equals NaN. Used for Map/Set keys,
/// `Array.prototype.includes`, etc.
pub fn same_value_zero(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => (x.is_nan() && y.is_nan()) || x == y,
        _ => strict_equals_nonnumeric(a, b),
    }
}

/// `SameValue`: like SameValueZero but distinguishes +0/-0. Used by
/// `Object.is`.
pub fn same_value(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => {
            if x.is_nan() && y.is_nan() {
                true
            } else if *x == 0.0 && *y == 0.0 {
                x.is_sign_negative() == y.is_sign_negative()
            } else {
                x == y
            }
        }
        _ => strict_equals_nonnumeric(a, b),
    }
}

/// Whether two values are of the same kind (the same variant).
#[inline(always)]
pub fn same_kind(a: &Value, b: &Value) -> bool {
    std::mem::discriminant(a) == std::mem::discriminant(b)
}

/// `Some(a === b)` for two values of the same kind where that takes only
/// a look at both: objects, numbers, booleans, `null`, `undefined` and
/// strings stored inline. `None` for every other pair, whose answer is
/// [`strict_equals_general`]'s. (For two values of the same kind `==` and
/// `===` agree, so this serves both.)
///
/// Objects, numbers and booleans sit behind one range test of
/// [`Value::kind_hint`], then the two empty values, then strings; a `match`
/// over all the pairs is a table jump. As in [`Value::clone`], the hint
/// only chooses which `match` runs.
#[cfg(not(feature = "jit"))]
#[cfg_attr(not(debug_assertions), inline(always))]
pub fn equals_same_kind(a: &Value, b: &Value) -> Option<bool> {
    let hint = a.kind_hint();
    if hint < 3 {
        match (a, b) {
            (Value::Object(x), Value::Object(y)) => Some(x.same(y)),
            (Value::Number(x), Value::Number(y)) => Some(x == y),
            (Value::Bool(x), Value::Bool(y)) => Some(x == y),
            _ => None,
        }
    } else if hint < 5 {
        match (a, b) {
            (Value::Null, Value::Null) | (Value::Undefined, Value::Undefined) => Some(true),
            _ => None,
        }
    } else if hint >= 9 {
        match (a, b) {
            (Value::String(x), Value::String(y)) => x.eq_if_inline(y),
            _ => None,
        }
    } else {
        None
    }
}

/// `Some(a === b)` for two values of the same kind where that takes only
/// a look at both; `None` for every other pair.
#[cfg(feature = "jit")]
#[inline]
pub fn equals_same_kind(a: &Value, b: &Value) -> Option<bool> {
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => Some(x.same(y)),
        (Value::Number(x), Value::Number(y)) => Some(x == y),
        (Value::Bool(x), Value::Bool(y)) => Some(x == y),
        (Value::Null, Value::Null) | (Value::Undefined, Value::Undefined) => Some(true),
        (Value::String(x), Value::String(y)) => x.eq_if_inline(y),
        _ => None,
    }
}

/// `===`. Values of different kinds are never equal.
#[cfg_attr(not(debug_assertions), inline(always))]
pub fn strict_equals(a: &Value, b: &Value) -> bool {
    match equals_same_kind(a, b) {
        Some(eq) => eq,
        None => same_kind(a, b) && strict_equals_general(a, b),
    }
}

/// `===` for every pair of values.
#[inline(never)]
fn strict_equals_general(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x == y,
        _ => strict_equals_nonnumeric(a, b),
    }
}

/// The non-numeric portion of `===` (numbers handled by callers).
pub fn strict_equals_nonnumeric(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Undefined, Value::Undefined) => true,
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Symbol(x), Value::Symbol(y)) => x == y,
        (Value::BigInt(x), Value::BigInt(y)) => x == y,
        (Value::Object(x), Value::Object(y)) => x.same(y),
        _ => false,
    }
}

/// A boxed native function: a Rust closure callable from JS. `Err` carries the
/// thrown JS value.
pub type NativeFn = Rc<dyn Fn(&mut crate::vm::Vm, Value, &[Value]) -> Result<Value, Value>>;

pub enum FunctionInner {
    Native(Box<NativeFunction>),
    Bytecode(Rc<BytecodeFunction>),
    Bound(Box<BoundFunction>),
}

pub struct NativeFunction {
    pub name: Rc<str>,
    pub length: u32,
    pub func: NativeFn,
    /// Native constructor (e.g. `new Map()`), if this is constructable.
    pub construct: Option<NativeFn>,
    /// Which builtin this is, for the few a call site runs without calling
    /// `func` (see [`NativeKind`]).
    pub kind: NativeKind,
}

/// The identity of a builtin whose call the interpreter may run in place.
/// Only the realm's own builtin object carries a kind other than `Other`,
/// set when the realm is built, so a call through a value that is still
/// that object is a call of exactly that builtin: replacing the property
/// (`Object.prototype.hasOwnProperty = …`) leaves the site holding some
/// other function, which takes the ordinary path. A kind only chooses a
/// faster way to compute what `func` itself computes.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum NativeKind {
    #[default]
    Other,
    /// `Object.prototype.hasOwnProperty`.
    HasOwnProperty,
    /// `Function.prototype.call`.
    FunctionCall,
}

/// How many captured cells a closure holds without a buffer of their own:
/// most closures capture one or two bindings.
pub const UPVALUES_INLINE: usize = 2;

/// A closure's captured cells (see [`BytecodeFunction::upvalues`]).
pub type Upvalues = smallvec::SmallVec<[Rc<RefCell<Value>>; UPVALUES_INLINE]>;

#[derive(Clone)]
pub struct BytecodeFunction {
    /// The compiled function. One read from the on-disk cache is decoded the
    /// first time anything looks inside it, normally its first call.
    pub proto: crate::codecache::ProtoCell,
    /// Captured variables (closure environment), one cell per upvalue
    /// descriptor. Up to [`UPVALUES_INLINE`] are held in place, in the
    /// function's own allocation.
    pub upvalues: Upvalues,
    /// For methods: the object the method was defined on (used by `super`).
    pub home_object: Option<JsObject>,
    /// For class constructors only.
    pub is_class_ctor: bool,
    /// The `with`-scope chain active when this closure was created (innermost
    /// last). A function defined inside `with (o) { … }` resolves its free
    /// identifiers against `o` even when called after the block; the chain
    /// seeds the callee frame's with-scope stack.
    pub captured_with: Vec<JsObject>,
    /// The PrivateEnvironment chain active when this closure was created.
    /// Methods/initializers defined inside a class body resolve `#x` storage
    /// keys against it; `None` outside class bodies.
    pub captured_priv_env: Option<Rc<PrivateEnv>>,
}

pub struct BoundFunction {
    pub target: JsObject,
    pub bound_this: Value,
    pub bound_args: Vec<Value>,
}

impl ObjectData {
    pub fn as_function(&self) -> Option<&FunctionInner> {
        match &self.internal {
            Internal::Function(f) => Some(f),
            _ => None,
        }
    }
}

#[cfg(all(test, not(feature = "jit")))]
mod layout_tests {
    use super::*;

    /// The compact layout the fast paths are written for: 16 bytes, and
    /// the hint `Value::clone` branches on numbers the variants in
    /// declaration order. Nothing breaks if this stops holding (the hint
    /// only picks between complete `match`es), but cloning gets slower, so
    /// a compiler that lays the enum out differently should fail here.
    #[test]
    fn compact_layout_and_kind_hint() {
        assert_eq!(std::mem::size_of::<Value>(), 16);
        assert_eq!(std::mem::size_of::<Option<Value>>(), 16);
        let sym = JsSymbol(Rc::new(SymbolData {
            id: 0,
            description: None,
        }));
        let long = "a string too long to be stored inline";
        let values = [
            (Value::Object(JsObject::ordinary(None)), 0),
            (Value::Number(1.5), 1),
            (Value::Bool(true), 2),
            (Value::Null, 3),
            (Value::Undefined, 4),
            (Value::Hole, 5),
            (Value::Uninitialized, 6),
            (Value::Symbol(sym), 7),
            (Value::bigint(BigInt::from(7)), 8),
            (Value::str("short"), 9),
            (Value::str(long), 9),
        ];
        for (v, hint) in &values {
            assert_eq!(v.kind_hint(), *hint, "{v:?}");
            let inline = matches!(v, Value::String(JsString(Repr::Inline { .. })));
            assert_eq!(v.may_be_counted(), *hint >= 7, "{v:?}");
            assert_eq!(v.is_counted(), *hint >= 7 && !inline, "{v:?}");
            Value::discard(v.clone());
            let mut slot = v.clone();
            Value::clear(&mut slot);
            assert!(matches!(slot, Value::Undefined));
            let mut slot = v.clone();
            Value::put(&mut slot, Value::Null);
            assert!(matches!(slot, Value::Null));
            let c = v.clone();
            assert_eq!(c.kind_hint(), *hint, "{v:?}");
            assert_eq!(format!("{c:?}"), format!("{v:?}"));
        }
    }
}

#[cfg(test)]
mod kind_fast_path_tests {
    use super::*;

    fn samples() -> Vec<Value> {
        let sym = JsSymbol(Rc::new(SymbolData {
            id: 0,
            description: None,
        }));
        let callable = JsObject::new(ObjectData::new(
            None,
            Internal::Function(FunctionInner::Native(Box::new(NativeFunction {
                name: Rc::from("f"),
                length: 0,
                func: Rc::new(|_, _, _| Ok(Value::Undefined)),
                construct: None,
                kind: NativeKind::Other,
            }))),
        ));
        let obj = JsObject::ordinary(None);
        vec![
            Value::Object(obj),
            Value::Object(obj),
            Value::Object(JsObject::ordinary(None)),
            Value::Object(callable),
            Value::Number(0.0),
            Value::Number(-0.0),
            Value::Number(1.5),
            Value::Number(f64::NAN),
            Value::Bool(true),
            Value::Bool(false),
            Value::Null,
            Value::Undefined,
            Value::Hole,
            Value::Uninitialized,
            Value::Symbol(sym.clone()),
            Value::Symbol(sym),
            Value::bigint(BigInt::from(0)),
            Value::bigint(BigInt::from(7)),
            Value::bigint(BigInt::from(7)),
            Value::str(""),
            Value::str("short"),
            Value::str("short"),
            Value::str("a string too long to be stored inline"),
            Value::str("a string too long to be stored inline"),
        ]
    }

    /// The paths chosen by kind agree with the plain `match` over every
    /// variant, for every value and every pair.
    #[test]
    fn agree_with_the_general_forms() {
        let values = samples();
        for a in &values {
            assert_eq!(a.truthy(), a.truthy_general(), "{a:?}");
            let name = a.typeof_value();
            assert_eq!(name.as_str(), Some(a.type_of()), "{a:?}");
            assert!(strict_equals(&name, &Value::str(a.type_of())), "{a:?}");
            assert_eq!(
                equals_same_kind(&name, &Value::str(a.type_of())),
                Some(true)
            );
            for b in &values {
                assert_eq!(
                    strict_equals(a, b),
                    strict_equals_general(a, b),
                    "{a:?} === {b:?}"
                );
                if let Some(eq) = equals_same_kind(a, b) {
                    assert!(same_kind(a, b), "{a:?} {b:?}");
                    assert_eq!(eq, strict_equals_general(a, b), "{a:?} === {b:?}");
                }
                assert_eq!(same_kind(a, b), same_kind(b, a));
                if !same_kind(a, b) {
                    assert!(!strict_equals_general(a, b), "{a:?} === {b:?}");
                }
            }
        }
    }
}
