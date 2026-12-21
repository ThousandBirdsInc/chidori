//! On-disk cache of compiled scripts.
//!
//! Compiling is most of what loading a program costs (parse, scope analysis,
//! lowering and the register translation), and the result depends only on
//! the source text and on this build of the engine. [`compile_script_on_disk`]
//! therefore keeps the compiled form in a directory, keyed by both, and a
//! later process reads it back instead of compiling again.
//!
//! A cache file is only ever an optimization. Anything wrong with one — a
//! different build, a different source, a short or damaged file — makes the
//! call compile from source as if the file were absent. Files are checksummed,
//! and the decoder is ordinary safe Rust, so a damaged file cannot do worse
//! than be rejected. The directory is trusted exactly as far as the source
//! itself: whoever can write it can already choose what runs.

use crate::bytecode::{FuncProto, IcEntry, ObjTemplate, SourceInfo};
use crate::value::{JsString, Property, PropertyKey, Value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::Hasher;
use std::path::{Path, PathBuf};
use std::rc::Rc;

const MAGIC: &[u8; 8] = b"chdrjs\x00\x02";
const BUILD_ID: &str = env!("CHIDORI_JS_BUILD_ID");
/// Refuse absurd lengths in a file before allocating for them.
const MAX_LEN: u32 = 1 << 24;

thread_local! {
    /// The decode in progress on this thread, if any.
    static DECODE: RefCell<Option<Rc<DecodeCtx>>> = const { RefCell::new(None) };
}

/// What every function decoded from one cache file shares: the source info,
/// and an interner so equal strings share one allocation, as they do after
/// a compile.
struct DecodeCtx {
    source_info: Rc<SourceInfo>,
    strings: RefCell<HashMap<String, JsString>>,
    /// The functions of the file, each still encoded; a nested function is
    /// stored as its index here.
    table: Vec<u8>,
    spans: Vec<(usize, usize)>,
    /// Per function of the file: the reference read for it so far, if
    /// any, for the expanded calls that name it ([`LazyCallee`]).
    refs: RefCell<Vec<std::rc::Weak<FuncSlot>>>,
}

impl DecodeCtx {
    fn function(self: &Rc<Self>, index: usize) -> bincode::Result<FuncProto> {
        let (start, end) = *self.spans.get(index).ok_or_else(|| -> bincode::Error {
            serde::de::Error::custom("function index out of range")
        })?;
        let prev = DECODE.with(|st| st.replace(Some(self.clone())));
        let proto = wire_decode(&self.table[start..end]);
        DECODE.with(|st| *st.borrow_mut() = prev);
        proto
    }
}

/// An encode in progress.
struct EncodeCtx {
    /// The function table so far.
    table: Vec<Vec<u8>>,
    /// Each function's index in the table, by address, as this pass
    /// assigns them.
    index: HashMap<usize, u32>,
    /// The same, from the pass before (see [`encode`]): what an expanded
    /// call names its function by, since the function may come after it.
    known: HashMap<usize, u32>,
}

thread_local! {
    /// The encode in progress on this thread.
    static ENCODE: RefCell<Option<EncodeCtx>> = const { RefCell::new(None) };
}

/// The function an expanded call ([`crate::reg::InlineSite`]) read back
/// from the cache was copied from: its index in the file. It is the
/// function decoded for that index, found once the cache has read the
/// reference to it (which is before any closure of it can be made).
pub struct LazyCallee {
    index: u32,
    ctx: Rc<DecodeCtx>,
}

impl std::fmt::Debug for LazyCallee {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "LazyCallee({})", self.index)
    }
}

impl LazyCallee {
    pub(crate) fn resolve(&self) -> Option<Rc<FuncProto>> {
        let slot = self.ctx.refs.borrow().get(self.index as usize)?.upgrade()?;
        Some(FuncRef(slot).get().clone())
    }
}

/// The cache form of a [`crate::reg::InlineSite`].
#[derive(serde::Serialize)]
struct InlineSiteOut<'a> {
    callee: Option<u32>,
    ups: &'a [(u32, u32)],
    cell_ups: u32,
    call_pos: u32,
    exit: &'a Option<Box<crate::reg::InlineExitInfo>>,
}

#[derive(serde::Deserialize)]
struct InlineSiteIn {
    callee: Option<u32>,
    ups: Box<[(u32, u32)]>,
    cell_ups: u32,
    call_pos: u32,
    exit: Option<Box<crate::reg::InlineExitInfo>>,
}

impl serde::Serialize for crate::reg::InlineSite {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        // A function the file does not hold (none, after a compile) is
        // written as no function: the guard then never passes, and the
        // call is taken, as before the expansion.
        let callee = self.proto.get().and_then(|p| {
            let at = Rc::as_ptr(p) as *const () as usize;
            ENCODE.with(|st| st.borrow().as_ref()?.known.get(&at).copied())
        });
        InlineSiteOut {
            callee,
            ups: &self.ups,
            cell_ups: u32::try_from(self.cell_ups).map_err(serde::ser::Error::custom)?,
            call_pos: self.call_pos,
            exit: &self.exit,
        }
        .serialize(s)
    }
}

impl<'de> serde::Deserialize<'de> for crate::reg::InlineSite {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let w = <InlineSiteIn as serde::Deserialize>::deserialize(d)?;
        if w.cell_ups as usize > w.ups.len() {
            return Err(serde::de::Error::custom("inline site cell count out of range"));
        }
        let lazy = match w.callee {
            Some(index) => {
                let ctx = DECODE
                    .with(|st| st.borrow().clone())
                    .ok_or_else(|| serde::de::Error::custom("no decode in progress"))?;
                if index as usize >= ctx.spans.len() {
                    return Err(serde::de::Error::custom("inline callee out of range"));
                }
                Some(LazyCallee { index, ctx })
            }
            None => None,
        };
        Ok(crate::reg::InlineSite {
            addr: 0,
            proto: std::cell::OnceCell::new(),
            lazy: RefCell::new(lazy),
            ups: w.ups,
            cell_ups: w.cell_ups as usize,
            call_pos: w.call_pos,
            seen: Default::default(),
            seen_at: Default::default(),
            seen_obj: Default::default(),
            exit: w.exit,
        })
    }
}

/// A nested function inside a compiled script (`Const::Func`).
///
/// A compile produces these ready. A script read from the cache holds each
/// one as its encoded bytes and decodes it the first time it is needed, so
/// loading a program costs the functions it runs, not the functions it
/// contains. Dereferences to the compiled function either way.
#[derive(Clone)]
pub struct FuncRef(Rc<FuncSlot>);

struct FuncSlot {
    ready: std::cell::OnceCell<Rc<FuncProto>>,
    pending: RefCell<Option<(usize, Rc<DecodeCtx>)>>,
    /// What creating a closure needs, for a function not yet decoded.
    head: Option<FuncHead>,
    /// The values a fresh closure's own properties start with, shared by
    /// every closure over this function until one of them is changed (see
    /// `ObjectData::new_fn_shared`).
    closure_slots: std::cell::OnceCell<ClosureSlots>,
}

/// The starting slots of a closure's own properties: `length`, `name` and
/// (for an ordinary function) the pending `prototype` marker.
pub(crate) struct ClosureSlots {
    slots: [crate::value::PropertyKind; 3],
    len: u8,
}

impl ClosureSlots {
    pub(crate) fn new(slots: [crate::value::PropertyKind; 3], len: u8) -> ClosureSlots {
        debug_assert!(len <= 3);
        ClosureSlots { slots, len }
    }
    #[inline]
    pub(crate) fn as_slice(&self) -> &[crate::value::PropertyKind] {
        &self.slots[..usize::from(self.len)]
    }
}

/// The part of a function a closure is built from, stored beside its index
/// so that creating a closure does not decode the function.
#[derive(serde::Serialize, serde::Deserialize)]
struct FuncHead {
    name: String,
    kind: crate::bytecode::FuncKind,
    num_params: u32,
    inherit_home: bool,
    upvalues: Vec<crate::bytecode::UpvalueSource>,
}

impl FuncRef {
    pub fn new(proto: Rc<FuncProto>) -> FuncRef {
        FuncRef(Rc::new(FuncSlot {
            ready: std::cell::OnceCell::from(proto),
            pending: RefCell::new(None),
            head: None,
            closure_slots: std::cell::OnceCell::new(),
        }))
    }

    fn head(&self) -> Option<&FuncHead> {
        match self.0.ready.get() {
            Some(_) => None,
            None => self.0.head.as_ref(),
        }
    }
    /// `FuncProto::name`, without decoding.
    pub fn name(&self) -> &str {
        self.head()
            .map_or_else(|| self.get().name.as_str(), |h| h.name.as_str())
    }
    /// `FuncProto::kind`, without decoding.
    pub fn kind(&self) -> crate::bytecode::FuncKind {
        self.head().map_or_else(|| self.get().kind, |h| h.kind)
    }
    /// `FuncProto::num_params`, without decoding.
    pub fn num_params(&self) -> u32 {
        self.head()
            .map_or_else(|| self.get().num_params, |h| h.num_params)
    }
    /// `FuncProto::inherit_home`, without decoding.
    pub fn inherit_home(&self) -> bool {
        self.head()
            .map_or_else(|| self.get().inherit_home, |h| h.inherit_home)
    }
    /// `FuncProto::upvalues`, without decoding.
    pub fn upvalues(&self) -> &[crate::bytecode::UpvalueSource] {
        self.head()
            .map_or_else(|| self.get().upvalues.as_slice(), |h| h.upvalues.as_slice())
    }
    /// The starting slots shared by the closures over this function, made
    /// by `init` the first time they are asked for.
    #[inline]
    pub(crate) fn closure_slots(&self, init: impl FnOnce() -> ClosureSlots) -> &ClosureSlots {
        self.0.closure_slots.get_or_init(init)
    }
    /// The starting slots, once made.
    #[inline]
    pub(crate) fn closure_slots_made(&self) -> Option<&ClosureSlots> {
        self.0.closure_slots.get()
    }
    /// Whether two references name the same function.
    pub fn ptr_eq(a: &FuncRef, b: &FuncRef) -> bool {
        Rc::ptr_eq(&a.0, &b.0)
    }

    /// The compiled function to change in place, when this reference is
    /// its only holder and it is compiled (not still encoded).
    pub fn get_mut(&mut self) -> Option<&mut FuncProto> {
        Rc::get_mut(Rc::get_mut(&mut self.0)?.ready.get_mut()?)
    }

    /// The compiled function, decoding it on first use.
    pub fn get(&self) -> &Rc<FuncProto> {
        self.0.ready.get_or_init(|| {
            let (index, ctx) = self
                .0
                .pending
                .borrow_mut()
                .take()
                .expect("a function reference is either ready or pending");
            let proto = ctx.function(index);
            // The whole file passed its checksum and was written by this
            // build, so its parts decode; anything else is an engine bug.
            Rc::new(proto.expect("checksummed compiled-code cache entry did not decode"))
        })
    }
}

/// A function object's hold on its compiled function
/// (`BytecodeFunction::proto`).
///
/// Reading through it costs one test of a pointer the reader was loading
/// anyway. Only a closure over a function still encoded in the cache takes
/// the slow path, once, on the first look inside — normally its first call.
#[derive(Clone)]
pub struct ProtoCell {
    ready: std::cell::OnceCell<Rc<FuncProto>>,
    lazy: Option<FuncRef>,
}

impl ProtoCell {
    #[inline(always)]
    pub fn get(&self) -> &Rc<FuncProto> {
        match self.ready.get() {
            Some(p) => p,
            None => self.decode(),
        }
    }

    #[cold]
    #[inline(never)]
    fn decode(&self) -> &Rc<FuncProto> {
        self.ready.get_or_init(|| {
            self.lazy
                .as_ref()
                .expect("a proto cell is either ready or lazy")
                .get()
                .clone()
        })
    }
}

impl std::ops::Deref for ProtoCell {
    type Target = Rc<FuncProto>;
    #[inline(always)]
    fn deref(&self) -> &Rc<FuncProto> {
        self.get()
    }
}

impl From<FuncRef> for ProtoCell {
    fn from(f: FuncRef) -> ProtoCell {
        // The reference is kept even when the function is compiled: a
        // closure's shared starting slots are reached through it.
        ProtoCell {
            ready: match f.0.ready.get() {
                Some(p) => std::cell::OnceCell::from(p.clone()),
                None => std::cell::OnceCell::new(),
            },
            lazy: Some(f),
        }
    }
}

impl ProtoCell {
    /// The function reference this cell was made from, if any.
    #[inline]
    pub(crate) fn func_ref(&self) -> Option<&FuncRef> {
        self.lazy.as_ref()
    }
}

impl From<Rc<FuncProto>> for ProtoCell {
    fn from(proto: Rc<FuncProto>) -> ProtoCell {
        ProtoCell {
            ready: std::cell::OnceCell::from(proto),
            lazy: None,
        }
    }
}

impl From<Rc<FuncProto>> for FuncRef {
    fn from(proto: Rc<FuncProto>) -> FuncRef {
        FuncRef::new(proto)
    }
}

impl std::ops::Deref for FuncRef {
    type Target = Rc<FuncProto>;
    fn deref(&self) -> &Rc<FuncProto> {
        self.get()
    }
}

impl std::fmt::Debug for FuncRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0.ready.get() {
            Some(p) => p.fmt(f),
            None => f.write_str("<function not yet decoded>"),
        }
    }
}

impl serde::Serialize for FuncRef {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        // Children first, so a function's own index is known once it is done.
        let bytes = wire_encode(self.get()).map_err(serde::ser::Error::custom)?;
        let at = Rc::as_ptr(self.get()) as *const () as usize;
        let index = ENCODE.with(|st| {
            st.borrow_mut().as_mut().map(|cx| {
                cx.table.push(bytes);
                let index = cx.table.len() - 1;
                cx.index.entry(at).or_insert(index as u32);
                index
            })
        });
        let Some(index) = index else {
            return Err(serde::ser::Error::custom("no encode in progress"));
        };
        let p = self.get();
        let head = FuncHead {
            name: p.name.clone(),
            kind: p.kind,
            num_params: p.num_params,
            inherit_home: p.inherit_home,
            upvalues: p.upvalues.clone(),
        };
        serde::Serialize::serialize(&(index as u32, head), s)
    }
}

impl<'de> serde::Deserialize<'de> for FuncRef {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let (index, head) = <(u32, FuncHead) as serde::Deserialize>::deserialize(d)?;
        let index = index as usize;
        let ctx = DECODE
            .with(|st| st.borrow().clone())
            .ok_or_else(|| serde::de::Error::custom("no decode in progress"))?;
        let slot = Rc::new(FuncSlot {
            ready: std::cell::OnceCell::new(),
            pending: RefCell::new(Some((index, ctx.clone()))),
            head: Some(head),
            closure_slots: std::cell::OnceCell::new(),
        });
        if let Some(r) = ctx.refs.borrow_mut().get_mut(index) {
            if r.strong_count() == 0 {
                *r = Rc::downgrade(&slot);
            }
        }
        Ok(FuncRef(slot))
    }
}

/// The byte encoding: variable-length integers, since most operands and
/// every enum tag are small.
fn wire() -> impl bincode::Options {
    use bincode::Options;
    bincode::options()
        .with_varint_encoding()
        .allow_trailing_bytes()
}

fn wire_encode(proto: &FuncProto) -> bincode::Result<Vec<u8>> {
    use bincode::Options;
    // `serialize_into`, not `serialize`: the latter first walks the value to
    // size its buffer, and a second walk would enter every nested function
    // in the table twice.
    let mut out = Vec::new();
    wire().serialize_into(&mut out, proto)?;
    Ok(out)
}

fn wire_decode(bytes: &[u8]) -> bincode::Result<FuncProto> {
    use bincode::Options;
    wire().deserialize(bytes)
}

#[derive(serde::Serialize, serde::Deserialize)]
enum StrWire {
    Str(String),
    Units(Vec<u16>),
}

impl serde::Serialize for JsString {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if self.is_well_formed() {
            s.serialize_newtype_variant("StrWire", 0, "Str", self.as_str())
        } else {
            StrWire::Units(self.code_units().collect()).serialize(s)
        }
    }
}

impl<'de> serde::Deserialize<'de> for JsString {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(match <StrWire as serde::Deserialize>::deserialize(d)? {
            StrWire::Units(u) => JsString::from_code_units(&u),
            StrWire::Str(s) => match DECODE.with(|st| st.borrow().clone()) {
                Some(ctx) => {
                    let mut strings = ctx.strings.borrow_mut();
                    match strings.get(&s) {
                        Some(j) => j.clone(),
                        None => {
                            let j = JsString::new(&s);
                            strings.insert(s, j.clone());
                            j
                        }
                    }
                }
                None => JsString::new(&s),
            },
        })
    }
}

/// Inline caches are runtime state: only their count is stored.
pub(crate) mod ic_len {
    use super::*;
    pub fn serialize<S: serde::Serializer>(v: &[IcEntry], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u32(v.len() as u32)
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Box<[IcEntry]>, D::Error> {
        let n = <u32 as serde::Deserialize>::deserialize(d)?;
        if n > MAX_LEN {
            return Err(serde::de::Error::custom("inline-cache count out of range"));
        }
        Ok((0..n).map(|_| IcEntry::new()).collect())
    }
}

/// Object-literal templates are stored as their key lists; every value is
/// the `undefined` placeholder the compiler puts there.
pub(crate) mod obj_tpls {
    use super::*;
    pub fn serialize<S: serde::Serializer>(v: &[Rc<ObjTemplate>], s: S) -> Result<S::Ok, S::Error> {
        let keys: Vec<Vec<&JsString>> = v
            .iter()
            .map(|t| {
                t.map
                    .keys()
                    .filter_map(|k| match k {
                        PropertyKey::Str(s) => Some(s),
                        PropertyKey::Sym(_) => None,
                    })
                    .collect()
            })
            .collect();
        serde::Serialize::serialize(&keys, s)
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        d: D,
    ) -> Result<Vec<Rc<ObjTemplate>>, D::Error> {
        let keys = <Vec<Vec<JsString>> as serde::Deserialize>::deserialize(d)?;
        Ok(keys
            .into_iter()
            .map(|ks| {
                let mut map = crate::fxhash::FxIndexMap::default();
                map.reserve(ks.len());
                for k in ks {
                    map.insert(PropertyKey::Str(k), Property::data(Value::Undefined));
                }
                Rc::new(ObjTemplate {
                    has_idx_keys: map.keys().any(|k| k.array_index().is_some()),
                    map,
                    shape_cache: Default::default(),
                })
            })
            .collect())
    }
}

/// Whether a function carries source info is stored; the info itself is
/// rebuilt from the source and shared by every function of the decode.
pub(crate) mod source_info {
    use super::*;
    pub fn serialize<S: serde::Serializer>(
        v: &Option<Rc<SourceInfo>>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        s.serialize_bool(v.is_some())
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        d: D,
    ) -> Result<Option<Rc<SourceInfo>>, D::Error> {
        let has = <bool as serde::Deserialize>::deserialize(d)?;
        Ok(if has {
            DECODE.with(|st| st.borrow().as_ref().map(|ctx| ctx.source_info.clone()))
        } else {
            None
        })
    }
}

/// A `typeof` result name: stored as text, read back as the same static
/// the compiler uses.
pub(crate) mod typeof_tag {
    use crate::reg::TypeofTag;
    pub fn serialize<S: serde::Serializer>(v: &TypeofTag, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(v.name())
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<TypeofTag, D::Error> {
        let s = <String as serde::Deserialize>::deserialize(d)?;
        TypeofTag::of(&s).ok_or_else(|| serde::de::Error::custom("unknown typeof name"))
    }
}

fn hash64(seed: u64, parts: &[&[u8]]) -> u64 {
    let mut h = crate::fxhash::FxHasher::default();
    h.write_u64(seed);
    for p in parts {
        h.write_u64(p.len() as u64);
        h.write(p);
    }
    h.finish()
}

fn cache_path(dir: &Path, src: &str) -> PathBuf {
    let a = hash64(
        0x9e37_79b9_7f4a_7c15,
        &[BUILD_ID.as_bytes(), src.as_bytes()],
    );
    let b = hash64(
        0xc2b2_ae3d_27d4_eb4f,
        &[src.as_bytes(), BUILD_ID.as_bytes()],
    );
    dir.join(format!("{a:016x}{b:016x}.cjs"))
}

/// Encode a compiled script for [`decode`].
///
/// Layout after the header: the function count, each function's length,
/// then the functions back to back. The script itself is the last one.
///
/// An expanded call names the function it was copied from by that
/// function's index, which may come after it in the table; so the table is
/// made twice, the second time with the first time's indices (the order
/// does not depend on them, which the second pass checks).
pub fn encode(proto: &FuncProto, src: &str) -> Result<Vec<u8>, String> {
    let pass = |known: HashMap<usize, u32>| -> Result<EncodeCtx, String> {
        let prev = ENCODE.with(|st| {
            st.replace(Some(EncodeCtx {
                table: Vec::new(),
                index: HashMap::new(),
                known,
            }))
        });
        let root = wire_encode(proto);
        let cx = ENCODE.with(|st| std::mem::replace(&mut *st.borrow_mut(), prev));
        let mut cx = cx.ok_or("code cache: encode state lost")?;
        cx.table.push(root.map_err(|e| e.to_string())?);
        Ok(cx)
    };
    let first = pass(HashMap::new())?;
    let table = if first.index.is_empty() {
        first.table
    } else {
        let second = pass(first.index.clone())?;
        if second.index != first.index || second.table.len() != first.table.len() {
            return Err("code cache: function order differs between passes".into());
        }
        second.table
    };

    let mut body = Vec::with_capacity(table.iter().map(|f| f.len() + 4).sum::<usize>() + 4);
    body.extend_from_slice(&(table.len() as u32).to_le_bytes());
    for f in &table {
        body.extend_from_slice(&(f.len() as u32).to_le_bytes());
    }
    for f in &table {
        body.extend_from_slice(f);
    }

    let mut out = Vec::with_capacity(body.len() + 64);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(BUILD_ID.as_bytes());
    out.extend_from_slice(&(src.len() as u64).to_le_bytes());
    out.extend_from_slice(&hash64(1, &[src.as_bytes()]).to_le_bytes());
    out.extend_from_slice(&hash64(2, &[&body]).to_le_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

/// Decode what [`encode`] produced for this same `src` under this same
/// build. `None` for anything else. Nested functions stay encoded until
/// first used ([`FuncRef`]).
pub fn decode(bytes: &[u8], src: &str) -> Option<FuncProto> {
    let rest = bytes.strip_prefix(MAGIC.as_slice())?;
    let rest = rest.strip_prefix(BUILD_ID.as_bytes())?;
    let (len, rest) = rest.split_first_chunk::<8>()?;
    let (src_hash, rest) = rest.split_first_chunk::<8>()?;
    let (body_hash, body) = rest.split_first_chunk::<8>()?;
    if u64::from_le_bytes(*len) != src.len() as u64
        || u64::from_le_bytes(*src_hash) != hash64(1, &[src.as_bytes()])
        || u64::from_le_bytes(*body_hash) != hash64(2, &[body])
    {
        return None;
    }
    let (count, mut rest) = body.split_first_chunk::<4>()?;
    let count = u32::from_le_bytes(*count);
    if count == 0 || count > MAX_LEN {
        return None;
    }
    let mut spans = Vec::with_capacity(count as usize);
    let mut at = 0usize;
    for _ in 0..count {
        let (n, r) = rest.split_first_chunk::<4>()?;
        rest = r;
        let end = at.checked_add(u32::from_le_bytes(*n) as usize)?;
        spans.push((at, end));
        at = end;
    }
    if at != rest.len() {
        return None;
    }
    let ctx = Rc::new(DecodeCtx {
        source_info: Rc::new(SourceInfo::new(Rc::from(src))),
        strings: RefCell::new(HashMap::new()),
        table: rest.to_vec(),
        refs: RefCell::new(vec![std::rc::Weak::new(); spans.len()]),
        spans,
    });
    ctx.function(count as usize - 1).ok()
}

/// As [`crate::compiler::compile_script`], keeping the compiled form in
/// `dir` so a later process (or thread) loads it instead of compiling.
/// Failing to read or write the cache is never an error: the script is
/// compiled from source.
pub fn compile_script_on_disk(src: &str, dir: &Path) -> Result<Rc<FuncProto>, String> {
    if crate::compiler::tier_policy() != crate::compiler::TierPolicy::ALL {
        return Ok(Rc::new(crate::compiler::compile_script(src)?));
    }
    let path = cache_path(dir, src);
    if let Ok(bytes) = std::fs::read(&path) {
        if let Some(proto) = decode(&bytes, src) {
            return Ok(Rc::new(proto));
        }
    }
    let proto = crate::compiler::compile_script(src)?;
    if let Ok(bytes) = encode(&proto, src) {
        // Write beside the target and rename, so a reader never sees a
        // partial file and concurrent writers cannot interleave.
        let tmp = path.with_extension(format!("tmp{}", std::process::id()));
        if std::fs::create_dir_all(dir).is_ok()
            && std::fs::write(&tmp, bytes).is_ok()
            && std::fs::rename(&tmp, &path).is_err()
        {
            let _ = std::fs::remove_file(&tmp);
        }
    }
    Ok(Rc::new(proto))
}

/// `CHIDORI_CODE_CACHE_STRESS=1`: every script compile is encoded and decoded
/// again before it runs, so whatever executes came through the cache format,
/// nested functions decoded on demand. A testing aid: with it set, the test
/// suites and Test262 exercise the cache on every program they run.
pub(crate) fn stress_round_trip(proto: FuncProto, src: &str) -> Result<FuncProto, String> {
    static STRESS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*STRESS.get_or_init(|| std::env::var_os("CHIDORI_CODE_CACHE_STRESS").is_some()) {
        return Ok(proto);
    }
    let bytes = encode(&proto, src)?;
    decode(&bytes, src)
        .ok_or_else(|| "code cache: a script did not survive a round trip".to_string())
}
