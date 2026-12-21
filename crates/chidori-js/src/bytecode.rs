//! Bytecode definitions: the compact instruction set the compiler lowers the
//! oxc AST into, and `FuncProto`, the per-function compiled artifact.
//!
//! The VM is a stack machine: most opcodes consume operands from and push
//! results to a per-frame operand stack. Per-frame operand stacks (rather than
//! one shared stack) make generator/async frame suspension trivial — a suspended
//! frame is just its `{ip, locals, stack}` frozen in memory, never serialized.

use std::rc::Rc;

use crate::value::JsString;

/// A compile-time constant referenced by index from `OpLoadConst`.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub enum Const {
    Undefined,
    Null,
    Bool(bool),
    Number(f64),
    /// An interned string constant. Holds a `JsString` (not `Rc<str>`) so a
    /// literal containing lone surrogates (`'\uD83D'`) is representable; loading
    /// it is a cheap clone.
    String(JsString),
    /// A nested function template (compiled). `OpClosure` instantiates it.
    Func(crate::codecache::FuncRef),
    /// A `BigInt` literal stored as its decimal string (parsed on load).
    BigInt(Rc<str>),
}

/// A compilation's source text plus its line-start index, shared (one `Rc`)
/// by every `FuncProto` the compilation produced. Exists so stack frames can
/// resolve a bytecode position table entry (a byte offset — see
/// [`FuncProto::pos`]) into a 1-based line/column *lazily, on the error path
/// only*: the happy path pays one `Rc` per proto instead of an eager per-op
/// line/column resolution at compile time.
#[derive(Debug)]
pub struct SourceInfo {
    text: Rc<str>,
    /// Byte offset of each line start in `text` (`[0]` is always 0).
    line_starts: Box<[u32]>,
}

impl SourceInfo {
    pub fn new(text: Rc<str>) -> SourceInfo {
        let mut line_starts = vec![0u32];
        for (i, b) in text.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push(i as u32 + 1);
            }
        }
        SourceInfo {
            text,
            line_starts: line_starts.into_boxed_slice(),
        }
    }

    /// 1-based (line, column) of byte `offset` in the source. Columns count
    /// characters, not bytes, matching the parser's diagnostics.
    pub fn line_col_of(&self, offset: u32) -> (u32, u32) {
        let offset = offset.min(self.text.len() as u32);
        let line = self.line_starts.partition_point(|&s| s <= offset).max(1);
        let start = self.line_starts[line - 1] as usize;
        let col = self
            .text
            .get(start..offset as usize)
            .map(|s| s.chars().count())
            .unwrap_or(0) as u32
            + 1;
        (line as u32, col)
    }

    /// The source text in `[start, end)`, or `None` when the range is not a
    /// char boundary / out of bounds.
    pub fn slice(&self, start: u32, end: u32) -> Option<&str> {
        self.text.get(start as usize..end as usize)
    }
}

/// How a free variable referenced by a nested function is captured at closure
/// creation time.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug)]
pub enum UpvalueSource {
    /// Capture cell slot `index` from the *enclosing* frame's cell array.
    ParentCell(u32),
    /// Capture upvalue `index` from the *enclosing* function's upvalue array
    /// (transitive capture).
    ParentUpvalue(u32),
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum FuncKind {
    Normal,
    Arrow,
    Method,
    Getter,
    Setter,
    Async,
    AsyncArrow,
    AsyncMethod,
    Generator,
    GeneratorMethod,
    AsyncGenerator,
    AsyncGeneratorMethod,
    ClassCtor,
    /// Constructor of a class with an `extends` clause: `this` is in TDZ until
    /// `super()` constructs it, and `return` follows the derived-constructor
    /// rules (object | undefined-becomes-this | else TypeError).
    DerivedCtor,
}

impl FuncKind {
    pub fn is_class_ctor(self) -> bool {
        matches!(self, FuncKind::ClassCtor | FuncKind::DerivedCtor)
    }
    pub fn is_async(self) -> bool {
        matches!(
            self,
            FuncKind::Async
                | FuncKind::AsyncArrow
                | FuncKind::AsyncMethod
                | FuncKind::AsyncGenerator
                | FuncKind::AsyncGeneratorMethod
        )
    }
    pub fn is_generator(self) -> bool {
        matches!(
            self,
            FuncKind::Generator
                | FuncKind::GeneratorMethod
                | FuncKind::AsyncGenerator
                | FuncKind::AsyncGeneratorMethod
        )
    }
    pub fn is_arrow(self) -> bool {
        matches!(self, FuncKind::Arrow | FuncKind::AsyncArrow)
    }
    /// Concise methods / accessors are callable but not constructors.
    pub fn is_method(self) -> bool {
        matches!(
            self,
            FuncKind::Method
                | FuncKind::Getter
                | FuncKind::Setter
                | FuncKind::AsyncMethod
                | FuncKind::GeneratorMethod
                | FuncKind::AsyncGeneratorMethod
        )
    }
}

/// A compiled function (or the top-level script, which compiles as a function).
#[derive(serde::Serialize, serde::Deserialize, Debug)]
pub struct FuncProto {
    pub name: String,
    pub code: Vec<Op>,
    pub consts: Vec<Const>,
    /// Typed loop kernels compiled by `kernel.rs` (docs/js-performance-roadmap.md
    /// §6.5): an [`Op::LoopKernel`] at a loop header indexes into this table.
    /// Empty for functions with no eligible loops.
    pub kernels: Vec<Kernel>,
    /// FUNCTION kernel (docs/js-performance-roadmap.md §6.5): the ENTIRE body
    /// as a register program, executed FRAMELESS by the call paths when the
    /// entry guard passes (every consumed argument a `Number`, captured
    /// upvalues `Number`s, no op budget, no trace sink). Guard failure takes
    /// the ordinary frame path. `None` for anything but tiny pure-scalar
    /// bodies (sort comparators, map/filter/reduce callbacks).
    pub fn_kernel: Option<Kernel>,
    /// Register bytecode for the WHOLE body (reg.rs, docs/js-performance-
    /// roadmap.md §3.5): executed by `Vm::run_reg_frame` instead of the stack
    /// interpreter whenever present and no op budget is installed. `None`
    /// when any op falls outside the translated subset (try/finally, `with`/
    /// direct-eval, suspension, super/private, loop kernels, …).
    pub reg: Option<Rc<crate::reg::RegProto>>,
    /// Number of plain (non-captured) local slots.
    pub num_locals: u32,
    /// Number of cell (captured-by-closure) slots.
    pub num_cells: u32,
    /// Declared positional parameter count (for `Function.prototype.length`).
    pub num_params: u32,
    /// Whether the last param is a rest param.
    pub has_rest: bool,
    /// Capture descriptors used by `OpClosure` to build a child's upvalues.
    pub upvalues: Vec<UpvalueSource>,
    pub kind: FuncKind,
    /// Source span for stack traces (start byte offset).
    pub source_start: u32,
    /// `[[SourceText]]`: the `[start, end)` byte range of the *whole* syntactic
    /// production this function came from — `FunctionDeclaration`,
    /// `ArrowFunction`, `MethodDefinition` (key included, `static` excluded),
    /// or, for a class constructor, the entire `ClassDeclaration`/
    /// `ClassExpression`. Resolved against [`Self::source_info`] by
    /// `Function.prototype.toString`. `None` for synthetic protos and
    /// compilations carrying no source text, which fall back to the
    /// `{ [native code] }` form.
    pub source_text: Option<(u32, u32)>,
    /// 1-based line/column of the function's definition site in its source.
    /// `0` = unknown (synthetic protos, sources compiled without position
    /// tracking). Stack frames prefer the per-op position (`pos` at the
    /// frame's current ip); this is the fallback when no source is attached.
    pub source_line: u32,
    pub source_col: u32,
    /// Per-op source position table, index-parallel to `code`: the byte
    /// offset (into `source_info`'s text) of the statement or call the op was
    /// emitted for. Lets a stack frame report where the frame *is* — the
    /// throwing statement for the innermost frame, the call site for outer
    /// frames — instead of where its function was declared. Maintained by
    /// every code-shortening pass (fusion remaps it alongside the ops);
    /// resolved to line/column only on the error path.
    pub pos: Box<[u32]>,
    /// The compilation's shared source text + line index used to resolve
    /// `pos` entries. `None` for synthetic protos and sources compiled
    /// without text, which then fall back to the definition site.
    #[serde(with = "crate::codecache::source_info")]
    pub source_info: Option<Rc<SourceInfo>>,
    /// Which source this function came from — the module key/path supplied to
    /// [`crate::compiler::compile_module_labeled`] — rendered in stack frames
    /// as `at name (label:line:col)` so an embedder can resolve the frame back
    /// to a file. `None` for unlabeled compilations (plain scripts, eval).
    pub source_label: Option<Rc<str>>,
    /// Whether this function references `arguments`.
    pub uses_arguments: bool,
    /// Names of the positional params, for `arguments`/debug.
    pub param_names: Vec<String>,
    /// For a MAPPED `arguments` object (sloppy, simple parameter list): the
    /// cell index of each positional parameter (`None` for an index shadowed
    /// by a later duplicate name). Empty when the function is unmapped.
    pub mapped_param_cells: Vec<Option<u32>>,
    /// Strict-mode code: assignment to a non-writable / setter-less / non-existent
    /// property of a non-extensible object (and to a primitive) throws a TypeError
    /// rather than silently failing (PutValue with Throw=true).
    pub is_strict: bool,
    /// Cell indices that must be STABLE: `InitCell`/`InitCellTdz` mutate them in
    /// place instead of replacing the `Rc`. Used for a module body's top-level
    /// bindings so the linker can pre-allocate them, wire imports to the
    /// exporter's cell, and have the body fill them without breaking the link.
    /// Empty for ordinary scripts/functions (default replace-the-`Rc` semantics).
    pub stable_cells: Vec<u32>,
    /// `stable_cells` as a dense `bool` per cell index (len == `num_cells`),
    /// precomputed at compile finish so the hot `InitCell`/`InitCellTdz`
    /// handlers test stability with one indexed load instead of a linear scan
    /// of `stable_cells` on every executed init.
    pub stable_flags: Box<[bool]>,
    /// Per original cell index (len == `num_cells`): `true` when the
    /// localization pass rewrote that binding to a `frame.locals` slot. Its
    /// cell-vec slot is filled with a shared never-read placeholder at frame
    /// setup instead of a pooled cell. See `localize.rs`.
    pub localized: Box<[bool]>,
    /// Number of LEADING cell slots a frame must materialize: one past the
    /// highest NON-localized cell index (`num_cells` when nothing is
    /// localized). Every cell op, closure capture and `this_cell` read
    /// targets a non-localized index, so the trailing localized slots —
    /// which only ever held a never-read placeholder — are not allocated
    /// at all. Frame setup for a small helper is then a loop over the
    /// cells it actually uses, usually none.
    pub cells_live: u32,
    /// Per-op inline-cache entries (len == `code.len()`, indexed by
    /// instruction pointer). Used by `GetProp`/`SetProp`/`LoadGlobal` to
    /// remember where the property resolved at that site. Every hint is
    /// **verified on every use** (the key stored at the cached slot must equal
    /// the op's key; a cached prototype holder must be pointer-identical to
    /// the receiver's CURRENT direct prototype), so a stale hint is a cache
    /// miss, never a wrong answer — no invalidation protocol exists or is
    /// needed. The holder identity check also keeps realms isolated when a
    /// proto is shared across `Vm`s by the source→proto cache. Pure
    /// performance side effect: never serialized, never observed by the
    /// journal.
    #[serde(with = "crate::codecache::ic_len")]
    pub ic: Box<[IcEntry]>,
    /// Scope snapshots for the direct-`eval` call sites in this function,
    /// indexed by `Op::DirectEval`'s `scope` payload.
    pub eval_scopes: Vec<std::rc::Rc<EvalScopeDesc>>,
    /// For a [`FuncKind::DerivedCtor`]: the cell holding `%this`, listed in
    /// `stable_cells` so [[Construct]] can watch the SAME `Rc` across the call
    /// and apply the derived-constructor completion rules (object passes;
    /// undefined yields the bound `this` or a ReferenceError when `super()`
    /// never ran; other primitives are a TypeError) at frame exit — i.e.
    /// after `finally` blocks have run.
    pub this_cell: Option<u32>,
    /// Closures over this proto inherit the CREATING frame's [[HomeObject]]
    /// (arrows do this implicitly; set for synthetic in-class closures like a
    /// derived constructor's `%fieldinit`, so `super.x` in field initializers
    /// resolves against the class prototype).
    pub inherit_home: bool,
    /// Tagged-template literals in this function, indexed by
    /// [`Op::GetTemplateObject`]. The cached frozen template object is keyed
    /// at runtime by `(this proto's pointer, index)` — the spec's per-Parse
    /// Node template cache (a shared proto is the same Parse Node).
    pub templates: Vec<TemplateParts>,
    /// Object-literal templates for [`Op::NewObjectTpl`]: each carries the
    /// literal's static keys and a pre-built property map (placeholder
    /// `undefined` values) that instantiation CLONES instead of re-hashing
    /// and re-inserting every key per evaluation.
    #[serde(with = "crate::codecache::obj_tpls")]
    pub obj_tpls: Vec<std::rc::Rc<ObjTemplate>>,
}

/// Compile-time template for an all-static-data-key object literal (see
/// [`Op::NewObjectTpl`]). `map` holds every key inserted in source order with
/// a placeholder `undefined` data property (writable/enumerable/configurable
/// — exactly what `CreateDataProperty` defines); instantiation clones the map
/// (bucket layout included — no hashing) and overwrites slots `0..N` with the
/// evaluated values.
pub struct ObjTemplate {
    pub map: crate::fxhash::FxIndexMap<crate::value::PropertyKey, crate::value::Property>,
    /// Precomputed at template build: does any key parse as an array index?
    /// Instantiation hands it straight to `ObjectData::new_shaped_with`, so
    /// the per-object `has_idx_keys` bit costs nothing per literal.
    pub has_idx_keys: bool,
    /// Memoized (realm root, leaf) shape pair for this literal site: after
    /// the first instantiation in a realm, building the object is ONE slot
    /// vec allocation + N value writes under the cached leaf shape — no
    /// hashing, no transition walk (docs/js-object-shapes-design.md §3.3).
    /// The root is stored to verify the cache belongs to the CURRENT realm
    /// (a `FuncProto` may be shared across realms by the source cache);
    /// a mismatch just recomputes. Never serialized, never observable.
    pub shape_cache: std::cell::RefCell<Option<(Rc<crate::shape::Shape>, Rc<crate::shape::Shape>)>>,
}

impl std::fmt::Debug for ObjTemplate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.map.keys().map(|k| format!("{k:?}")))
            .finish()
    }
}

/// One inline-cache entry (see [`FuncProto::ic`]). `own_slot` indexes the
/// RECEIVER's own property map; independently, `proto_slot` indexes the
/// cached holder (the receiver's direct prototype as last seen).
///
/// The entry itself is the 24 bytes a cached own-property read or write
/// needs: the shape address to compare and the slot to use. Everything else
/// a site may come to need — the strong shape references, the one-level
/// prototype cache, the polymorphic tables — sits in [`IcCold`], allocated
/// when the site first caches something. Entries are read on every property
/// operation and there is one per site, so how many share a cache line
/// matters (measured on the console benchmark; see the commit that
/// introduced the split).
#[derive(Debug)]
#[repr(C)]
pub struct IcEntry {
    /// The address of the cached own shape (0 when none), so a hit is one
    /// load and compare. [`IcCold::own_shape`] holds that shape strongly,
    /// which keeps the address from being reused while it is cached; the
    /// two are only ever set together ([`IcEntry::set_own_shape`]).
    pub own_id: std::cell::Cell<usize>,
    pub own_slot: std::cell::Cell<u32>,
    pub proto_slot: std::cell::Cell<u32>,
    cold: std::cell::OnceCell<Box<IcCold>>,
}

/// The part of an inline-cache site that a cached own-property hit does not
/// read (see [`IcEntry`]).
///
/// Layout (`repr(C)`, aligned to a cache line): a site is a read or a write,
/// and each kind finds what it consults in ONE line of this record. The
/// first line is the read side — a borrow flag and the first read entry,
/// stored inline, so a site that settled on one outcome (a method found on
/// the prototype of same-shaped receivers is the usual one) answers from it
/// without following a pointer to an entry list, and the pointer to the
/// site's hint table (see [`IcHints`]). The second line is the
/// write side: its own borrow flag, the first write entry inline, and the
/// list of further ones. The sizes are asserted below.
#[derive(Default)]
#[repr(C, align(64))]
pub struct IcCold {
    /// The first read-side entry; `None` exactly when the site has no read
    /// entries at all. Read-side entries cover everything the monomorphic
    /// fields do not: further receiver shapes, properties found any number
    /// of levels up the prototype chain, getters, keys absent from the
    /// whole chain, and receivers that are not plain objects (functions,
    /// arrays, primitives).
    pub chain0: std::cell::RefCell<Option<ChainIc>>,
    /// The entry each receiver was last answered from (see [`IcHints`]),
    /// in the read side's line, so that a site that keeps hints reaches the
    /// hinted entry from the line it compared its first entry on.
    pub hints: IcHints,
    /// Write-side entries. See [`SetExt`].
    pub sets: std::cell::RefCell<SetExt>,
    /// Read-side entries after the first.
    pub chain: std::cell::RefCell<Vec<ChainIc>>,
    /// How many entries were ever filled here. Past [`IC_MAX_FILLS`] the
    /// site is megamorphic and stops caching.
    pub fills: std::cell::Cell<u16>,
    /// Next entry to replace once the list is full: a write entry, or at a
    /// read site that keeps hints, a read entry.
    pub victim: std::cell::Cell<u8>,
    /// As [`IcEntry::own_id`], for `proto_shape`.
    proto_id: std::cell::Cell<usize>,
    holder: std::cell::Cell<Option<crate::value::JsObject>>,
    /// The receiver's shape when `own_slot` was resolved (`None` when it was
    /// in dictionary mode). Holds the shape strongly: an IC pins at most one
    /// small key chain per site.
    own_shape: std::cell::Cell<Option<Rc<crate::shape::Shape>>>,
    /// As `own_shape`, for the prototype holder's `proto_slot`.
    proto_shape: std::cell::Cell<Option<Rc<crate::shape::Shape>>>,
}

/// Slots in a site's [`IcHints`] (a power of two).
pub const IC_HINTS: usize = 256;

/// For a site with several read entries after the first: a copy of the
/// entry each receiver was last answered from, at a slot chosen by a hash of
/// what pins the receiver (its shape, or itself in dictionary mode) and of
/// its prototype. A site that reads one field off thirty kinds of object
/// would otherwise compare its way through half the list on every read.
///
/// A copy is checked in full like any entry of the list: an entry is a
/// self-validating fact about key layout (it holds its shapes strongly, and
/// a dictionary level is checked by identity and the dictionary epoch), so a
/// copy whose original has since been replaced in the list still answers
/// correctly or misses. Two receivers that share a slot just send each other
/// through the list in order. Each slot is a cache line of its own, so the
/// copy is compared without touching a second line, and without reading the
/// list itself. The table is allocated the first time an answer is found
/// past the first few list entries, so a site with a short list never has
/// one.
#[derive(Default)]
pub struct IcHints(std::cell::OnceCell<Box<[HintSlot; IC_HINTS]>>);

/// One slot of an [`IcHints`] table.
#[derive(Default)]
#[repr(align(64))]
pub struct HintSlot(pub std::cell::RefCell<Option<ChainIc>>);

impl IcHints {
    /// The table, if the site has one.
    #[inline(always)]
    pub fn get(&self) -> Option<&[HintSlot; IC_HINTS]> {
        self.0.get().map(|t| &**t)
    }
    /// The table, allocated on first use.
    #[cold]
    #[inline(never)]
    pub fn get_or_init(&self) -> &[HintSlot; IC_HINTS] {
        self.0.get_or_init(|| {
            // Built on the heap: the table is too large to build on the
            // stack and move.
            let slots: Box<[HintSlot]> = (0..IC_HINTS).map(|_| HintSlot::default()).collect();
            slots
                .try_into()
                .unwrap_or_else(|_| unreachable!("IC_HINTS slots"))
        })
    }
}

/// The write-side entries of a site: further receiver shapes for in-place
/// writes, and shape transitions for writes that ADD a property. `set0` is
/// the first entry; it is `None` exactly when there are no entries at all.
#[derive(Default)]
#[repr(C)]
pub struct SetExt {
    pub set0: Option<SetIc>,
    pub more: Vec<SetIc>,
}

impl std::fmt::Debug for IcCold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IcCold")
            .field("proto_id", &self.proto_id.get())
            .field("fills", &self.fills.get())
            .finish_non_exhaustive()
    }
}

impl Default for IcEntry {
    fn default() -> Self {
        IcEntry::new()
    }
}

impl IcEntry {
    /// [`IcEntry::own_slot`] of a write site whose monomorphic shape is one
    /// it ADDS the property to (`crate::ic::mono_add`): no object has a slot
    /// this high, so the in-place overwrite never takes it.
    pub const ADDS: u32 = u32::MAX - 1;

    /// [`IcEntry::own_slot`] of a read site, with no monomorphic shape, that
    /// reads `length` off arrays (`crate::ic::first_entry_into` answers
    /// those from the array itself).
    pub const ARRAY_LENGTH: u32 = u32::MAX - 2;

    /// A fresh, empty entry.
    #[inline]
    pub fn new() -> IcEntry {
        IcEntry {
            own_id: std::cell::Cell::new(0),
            own_slot: std::cell::Cell::new(u32::MAX),
            proto_slot: std::cell::Cell::new(u32::MAX),
            cold: std::cell::OnceCell::new(),
        }
    }
    #[inline]
    fn cold(&self) -> Option<&IcCold> {
        self.cold.get().map(|c| &**c)
    }
    #[inline]
    fn cold_or_init(&self) -> &IcCold {
        self.cold.get_or_init(Default::default)
    }
    #[inline]
    pub fn set_own_shape(&self, s: Option<Rc<crate::shape::Shape>>) {
        self.own_id
            .set(s.as_ref().map_or(0, |s| Rc::as_ptr(s) as usize));
        if s.is_some() || self.cold().is_some() {
            self.cold_or_init().own_shape.set(s);
        }
    }
    #[inline]
    pub fn set_proto_shape(&self, s: Option<Rc<crate::shape::Shape>>) {
        let cold = self.cold_or_init();
        cold.proto_id
            .set(s.as_ref().map_or(0, |s| Rc::as_ptr(s) as usize));
        cold.proto_shape.set(s);
    }
    /// Whether `s` is the cached own shape.
    #[inline(always)]
    pub fn own_is(&self, s: &Rc<crate::shape::Shape>) -> bool {
        Rc::as_ptr(s) as usize == self.own_id.get()
    }
    #[inline(always)]
    pub fn proto_is(&self, s: &Rc<crate::shape::Shape>) -> bool {
        self.cold()
            .is_some_and(|c| Rc::as_ptr(s) as usize == c.proto_id.get())
    }
    /// The cached one-level prototype holder, if any.
    #[inline]
    pub fn holder(&self) -> Option<crate::value::JsObject> {
        self.cold().and_then(|c| c.holder.get())
    }
    #[inline]
    pub fn set_holder(&self, h: Option<crate::value::JsObject>) {
        self.cold_or_init().holder.set(h);
    }
    /// The site's polymorphic caches, if it has any.
    #[inline]
    pub fn poly(&self) -> Option<&IcCold> {
        self.cold()
    }
    /// The site's polymorphic caches, for filling.
    #[inline]
    pub fn poly_or_init(&self) -> &IcCold {
        self.cold_or_init()
    }
}

/// Entries kept per polymorphic cache; the oldest is replaced.
pub const IC_WAYS: usize = 32;
/// Refill budget of a site's polymorphic caches (see [`IcExt::fills`]).
pub const IC_MAX_FILLS: u16 = 4000;
/// Longest prototype chain a cache entry records.
pub const IC_MAX_DEPTH: usize = 8;

/// One level of a cached prototype-chain walk: what must still be true of
/// the object found at that level for the cached outcome to stand.
#[derive(Clone)]
pub enum ChainLevel {
    /// A shaped object: shape identity pins its exact key list, whichever
    /// object it is.
    Shape(Rc<crate::shape::Shape>),
    /// A dictionary-mode object (built-in prototypes, constructors): pinned
    /// by identity plus the dictionary epoch (`value::dict_epoch`). Held
    /// weakly — the weak count keeps the address from being reused.
    Dict(crate::value::JsObject),
}

/// A cached `[[Get]]` outcome: starting at the receiver (or, for a primitive
/// receiver, its wrapper prototype), `levels` are the objects walked, none
/// but the last holding the key. `slot` is the key's slot on the last level,
/// or [`ChainIc::ABSENT`] when the chain ends without it.
///
/// The first level is stored inline, and so is a lone second one: a lookup
/// that ends on the receiver or on its direct prototype — nearly all of
/// them — is checked without leaving the entry.
#[derive(Clone)]
pub struct ChainIc {
    pub first: ChainLevel,
    pub rest: ChainRest,
    pub slot: u32,
    /// `value::dict_epoch()` at fill; checked only when `has_dict`.
    pub epoch: u64,
    pub has_dict: bool,
}

/// The levels of a [`ChainIc`] after the first. A lone second level is
/// stored as one of its own variants rather than as a [`ChainLevel`], so that
/// the form of an entry is read off one tag with a compare per form.
#[derive(Clone)]
pub enum ChainRest {
    None,
    /// One more level, a shaped object (see [`ChainLevel::Shape`]).
    Shape(Rc<crate::shape::Shape>),
    /// One more level, a dictionary-mode object (see [`ChainLevel::Dict`]).
    Dict(crate::value::JsObject),
    /// Two or more levels. Boxed twice so that the variant is one pointer
    /// wide: the enum then takes 16 bytes, and an entry 48.
    Many(Box<Box<[ChainLevel]>>),
}

impl ChainIc {
    pub const ABSENT: u32 = u32::MAX;
    /// Set in [`ChainIc::slot`] (never with [`ChainIc::ABSENT`]) when the
    /// slot is a bytecode function's `prototype`, which another function of
    /// the same shape may hold as [`crate::value::PENDING_PROTOTYPE`]. The
    /// flagged number is out of every object's range, so the plain read of
    /// a hit misses, and only that miss path checks the value (see
    /// `crate::ic::read_slot`): no other entry pays for the check.
    pub const GUARDED: u32 = 1 << 30;

    /// An entry for the walked `levels` (at least one).
    pub fn new(levels: Vec<ChainLevel>, slot: u32, epoch: u64, has_dict: bool) -> ChainIc {
        let mut it = levels.into_iter();
        let first = it.next().expect("a lookup walks at least the start object");
        let rest = match it.len() {
            0 => ChainRest::None,
            1 => match it.next().expect("one left") {
                ChainLevel::Shape(s) => ChainRest::Shape(s),
                ChainLevel::Dict(d) => ChainRest::Dict(d),
            },
            _ => ChainRest::Many(Box::new(it.collect())),
        };
        ChainIc {
            first,
            rest,
            slot,
            epoch,
            has_dict,
        }
    }
}

/// A cached `[[Set]]` outcome for a plain-object receiver at shape `from`.
pub struct SetIc {
    pub from: Rc<crate::shape::Shape>,
    pub kind: SetIcKind,
}

pub enum SetIcKind {
    /// The receiver owns the key at this slot.
    Own(u32),
    /// The receiver lacks the key and so does its whole prototype chain: the
    /// write appends the property, moving the receiver to shape `to`.
    ///
    /// The chain is pinned by the IDENTITY of its first object, `proto` (the
    /// receiver's prototype, `None` for an object without one), and by
    /// `epoch`, the value of `value::dict_epoch()` at fill. Every object of
    /// the chain was marked watched when the entry was recorded, and the
    /// epoch moves whenever a watched object gains a key or is given another
    /// prototype (and whenever the collector frees anything, so the address
    /// cannot have been reused). An unmoved epoch therefore says that the
    /// chain hanging off `proto` is the one that was walked and that the key
    /// is still absent from all of it — checked without reading any object
    /// of the chain.
    Add {
        to: Rc<crate::shape::Shape>,
        proto: Option<crate::value::JsObject>,
        epoch: u64,
    },
}

// The read side of a site is one cache line of its `IcCold` and the write
// side the next one.
const _: () = assert!(std::mem::size_of::<std::cell::RefCell<Option<ChainIc>>>() == 56);
const _: () = assert!(std::mem::offset_of!(IcCold, hints) == 56);
const _: () = assert!(std::mem::size_of::<std::cell::RefCell<SetExt>>() == 64);
const _: () = assert!(std::mem::offset_of!(IcCold, sets) == 64);
// The hint table's pointer fits in what the alignment padded the record to
// already.
const _: () = assert!(std::mem::size_of::<IcCold>() == 256);

impl FuncProto {
    /// Source position (byte offset) recorded for the op at `ip`, or `None`
    /// when this proto carries no position table (synthetic protos).
    pub fn pos_at(&self, ip: usize) -> Option<u32> {
        self.pos.get(ip).copied()
    }

    pub fn empty(name: &str, kind: FuncKind) -> FuncProto {
        FuncProto {
            name: name.to_string(),
            code: Vec::new(),
            consts: Vec::new(),
            kernels: Vec::new(),
            fn_kernel: None,
            reg: None,
            num_locals: 0,
            num_cells: 0,
            num_params: 0,
            has_rest: false,
            upvalues: Vec::new(),
            kind,
            source_start: 0,
            source_text: None,
            source_line: 0,
            source_col: 0,
            pos: Box::new([]),
            source_info: None,
            source_label: None,
            uses_arguments: false,
            param_names: Vec::new(),
            mapped_param_cells: Vec::new(),
            is_strict: false,
            stable_cells: Vec::new(),
            stable_flags: Box::new([]),
            localized: Box::new([]),
            cells_live: 0,
            ic: Box::new([]),
            eval_scopes: Vec::new(),
            this_cell: None,
            inherit_home: false,
            templates: Vec::new(),
            obj_tpls: Vec::new(),
        }
    }
}

/// The compile-time parts of one tagged-template literal: the cooked strings
/// (`None` for an illegal escape, which cooks to `undefined`) and the raw
/// strings. Used by [`Op::GetTemplateObject`] to build the cached, frozen
/// template object on first evaluation.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub struct TemplateParts {
    pub cooked: Vec<Option<Rc<str>>>,
    pub raw: Vec<Rc<str>>,
}

/// A local binding slot — either a plain stack slot or a heap cell (captured).
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug)]
pub enum Slot {
    Local(u32),
    Cell(u32),
}

/// Where a caller binding visible at a direct-`eval` call site lives in the
/// CALLER's frame (see [`EvalScopeDesc`]).
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug)]
pub enum EvalSlot {
    Cell(u32),
    Upvalue(u32),
}

/// The declared-name lists a script's `Op::GlobalDeclChecks` validates.
#[derive(serde::Serialize, serde::Deserialize, Debug)]
pub struct GlobalDecls {
    /// Script-level `let`/`const`/`class` names.
    pub lex_names: Vec<String>,
    /// Script-level `var`/`function` names.
    pub var_names: Vec<String>,
}

/// One caller binding visible at a direct-`eval` call site.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub struct EvalBinding {
    pub name: String,
    pub slot: EvalSlot,
    /// let/const/class (a sloppy eval `var` of the same name is a SyntaxError —
    /// but only when the binding is in the eval caller's own scope chain up to
    /// its variable environment, see `own_scope`).
    pub is_lexical: bool,
    pub is_const: bool,
    /// A formal parameter (an eval var-declared `arguments` colliding with a
    /// parameter named `arguments` is a SyntaxError).
    pub is_param: bool,
    /// The binding lives in the eval caller's OWN variable-scope chain (its
    /// function context, or a block within it). EvalDeclarationInstantiation
    /// only consults that chain: a same-named binding in an enclosing function
    /// neither satisfies a `var` redeclaration nor collides with it.
    pub own_scope: bool,
    /// A named function expression's immutable self-binding: assignment from
    /// the eval body is ignored in sloppy code, a TypeError in strict code.
    pub is_fn_name: bool,
}

/// The kind of a private class element, resolved lexically at compile time.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum PrivKind {
    Field,
    Method,
    Accessor,
    StaticField,
    StaticMethod,
    StaticAccessor,
}

/// One enclosing class body's private-name declarations, snapshotted at a
/// direct-`eval` call site so the eval body can compile `this.#x` against the
/// caller's private scope (the runtime names come from the caller frame's
/// private environment chain).
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub struct EvalClassPriv {
    /// The compile-time class id (`#name@<id>` storage-key suffix).
    pub id: u32,
    pub names: Vec<(String, PrivKind)>,
}

/// Compile-time snapshot of the scope at a direct-`eval` call site. The
/// runtime compiles the eval source against these bindings (they become the
/// eval body's upvalues, wired to the caller frame's live cells) and uses the
/// context flags for the spec's eval early errors and var-target selection.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub struct EvalScopeDesc {
    pub bindings: Vec<EvalBinding>,
    /// Enclosing class bodies' private names (outermost first); empty outside
    /// class bodies.
    pub class_privs: Vec<EvalClassPriv>,
    /// The eval site is inside a class field initializer or class static
    /// block: the eval body may not contain `arguments` (early SyntaxError).
    pub in_field_initializer: bool,
    /// An enclosing NON-ARROW function exists (`new.target` is legal; the
    /// parse wrapper is a function).
    pub in_function: bool,
    /// The eval site is inside a PARAMETER list whose scope owns an
    /// `arguments` binding (non-arrow params, or any params that declare a
    /// parameter literally named `arguments`): a sloppy direct eval
    /// var-declaring `arguments` here is a SyntaxError.
    pub arguments_param_scope: bool,
    /// The caller's var scope is the global script (sloppy eval vars become
    /// global object properties).
    pub is_global_var_scope: bool,
    /// `super.x` resolves via the [[HomeObject]] path at the call site.
    pub home_super: bool,
    /// `super.x` is syntactically allowed at the call site at all.
    pub allow_super_prop: bool,
    /// Caller code is strict (the eval inherits strictness).
    pub strict: bool,
}

/// Which comparison a fused [`Op::CmpBranchFalse`] performs. Each maps 1:1 to a
/// standalone comparison opcode and is evaluated with the identical helper, so
/// fusion never changes coercion or thrown-error behavior.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    StrictEq,
    StrictNe,
    Lt,
    Gt,
    Le,
    Ge,
}

impl CmpOp {
    /// The comparison on numbers, as the kernel reference semantics
    /// (`chidori_kspec`) names it. The kernel interpreter compares through
    /// this (`exec::knum_cmp`) and the native tier lowers through it, so
    /// the mapping is shared, not twinned.
    #[inline(always)]
    pub fn num(self) -> chidori_kspec::Cmp {
        use chidori_kspec::Cmp;
        match self {
            CmpOp::Eq | CmpOp::StrictEq => Cmp::Eq,
            CmpOp::Ne | CmpOp::StrictNe => Cmp::Ne,
            CmpOp::Lt => Cmp::Lt,
            CmpOp::Gt => Cmp::Gt,
            CmpOp::Le => Cmp::Le,
            CmpOp::Ge => Cmp::Ge,
        }
    }
    /// One of `==`, `!=`, `===`, `!==`.
    #[inline(always)]
    pub fn is_equality(self) -> bool {
        matches!(
            self,
            CmpOp::Eq | CmpOp::Ne | CmpOp::StrictEq | CmpOp::StrictNe
        )
    }
    /// `===` or `!==`.
    #[inline(always)]
    pub fn is_strict(self) -> bool {
        matches!(self, CmpOp::StrictEq | CmpOp::StrictNe)
    }
    /// `!=` or `!==`.
    #[inline(always)]
    pub fn is_negated(self) -> bool {
        matches!(self, CmpOp::Ne | CmpOp::StrictNe)
    }
}

/// The instruction set. Jump targets are absolute indices into `code`, patched
/// by the compiler.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub enum Op {
    // ---- constants / literals ----
    LoadConst(u32),
    LoadUndefined,
    /// Push an array hole sentinel (`Value::Hole`) for an elision in an array
    /// literal. Stored directly into the dense backing Vec by `NewArray`.
    LoadHole,
    LoadNull,
    LoadTrue,
    LoadFalse,
    LoadThis,
    /// `RequireObjectCoercible`: throw a TypeError if the top of stack is
    /// `null`/`undefined`, otherwise leave it in place. Emitted at the start of
    /// object-pattern destructuring (which must reject a nullish source even when
    /// the pattern is empty).
    RequireObjectCoercible,
    /// `OrdinaryCallBindThis` for a sloppy (non-strict) function: replace the
    /// top-of-stack `this` with the global object when it is `undefined`/`null`,
    /// or `ToObject(this)` when it is a primitive. (Strict functions skip this.)
    BindThisSloppy,
    /// Push `new.target` (undefined unless in a [[Construct]] call).
    LoadNewTarget,
    /// Push positional argument `i` (undefined if not supplied).
    LoadArg(u32),
    /// Push an array of arguments from index `n` onward (rest parameter).
    LoadRestArgs(u32),

    // ---- locals / cells / upvalues / globals ----
    /// Read a `frame.locals` slot (a provably-uncaptured binding, rewritten
    /// from `LoadCell` by the localization pass — see `localize.rs`). Keeps
    /// the same TDZ check as `LoadCell`.
    LoadLocal(u32),
    StoreLocal(u32),
    /// As [`Op::StoreLocal`] but throws a ReferenceError while the slot is in
    /// the Temporal Dead Zone (mirror of `StoreCellChecked`).
    StoreLocalChecked(u32),
    /// Put the TDZ marker in a local slot (mirror of `InitCellTdz`).
    InitLocalTdz(u32),
    /// Superinstruction: `LoadLocal ; LoadConst` (mirror of `LoadCellConst`).
    LoadLocalConst {
        local: u32,
        konst: u32,
    },
    /// Superinstruction: a whole `i < N` loop test on a localized binding
    /// (mirror of `CmpCellConstBranchFalse`).
    CmpLocalConstBranchFalse {
        local: u32,
        konst: u32,
        cmp: CmpOp,
        target: u32,
    },
    CmpLocalConstBranchTrue {
        local: u32,
        konst: u32,
        cmp: CmpOp,
        target: u32,
    },
    /// Superinstruction: `local + const` via `op_add` (mirror of `AddCellConst`).
    AddLocalConst {
        local: u32,
        konst: u32,
    },
    /// Superinstruction: `local <op> const` via `Vm::arith`.
    ArithLocalConst {
        local: u32,
        konst: u32,
        kind: crate::exec::ArithKind,
    },
    /// Superinstruction: statement-position `i++`/`--i` on a localized binding
    /// (mirror of `IncCellStmt`; same TDZ + ToNumeric + unary semantics).
    IncLocalStmt {
        local: u32,
        dec: bool,
    },
    /// Superinstruction: `LoadLocal(src) ; StoreLocal(dest)` — the localized
    /// per-iteration `let` copy. Keeps the TDZ check on the read.
    CopyLocal {
        src: u32,
        dest: u32,
    },
    LoadCell(u32),
    /// Superinstruction (fusion): `LoadCell(cell) ; LoadConst(konst)` — the
    /// single most frequent adjacent pair in the Phase-0 survey (~8.9% of
    /// executed pairs), e.g. the `i`, `n` operand loads of a `i < n` loop test.
    /// Performs the cell read (including the same TDZ check as `LoadCell`, so a
    /// use-before-init still throws identically) then pushes the constant.
    LoadCellConst {
        cell: u32,
        konst: u32,
    },
    StoreCell(u32),
    /// As [`StoreCell`], but throws a ReferenceError if the cell is still in the
    /// Temporal Dead Zone (assignment to a `let`/`const`/`class` binding before
    /// its initializer runs). Emitted for assignment *expressions* only; binding
    /// *initialization* keeps using `StoreCell`/`InitCell`.
    StoreCellChecked(u32),
    /// Initialize a fresh cell slot with the top of stack (used when entering a
    /// scope / per-iteration binding).
    InitCell(u32),
    /// Initialize a fresh cell slot to the Temporal Dead Zone marker (a hoisted
    /// `let`/`const`/`class` binding); reading it before its initializer throws.
    InitCellTdz(u32),
    LoadUpvalue(u32),
    StoreUpvalue(u32),
    /// As [`StoreUpvalue`], but throws a ReferenceError if the captured cell is
    /// still in the Temporal Dead Zone (assignment-expression path only).
    StoreUpvalueChecked(u32),
    LoadGlobal(u32),  // const index of name
    StoreGlobal(u32), // const index of name
    /// Declare a global var/function binding (const index of name).
    DeclareGlobal {
        name: u32,
        /// CreateGlobalVarBinding's D argument: eval-created globals are
        /// deletable (configurable); script-level ones are not.
        deletable: bool,
    },
    /// CanDeclareGlobalFunction check for a global function declaration
    /// (const index of name): throw a TypeError when an existing
    /// non-configurable own property can't be redefined as a writable,
    /// enumerable data property. Emitted before the closure is built so the
    /// spec's instantiation-time error precedes any function evaluation.
    CanDeclareGlobalFunc(u32),
    /// CreateGlobalFunctionBinding `[value] -> []` (const index of name): if
    /// the existing property is absent or configurable, (re)define it as
    /// `{value, writable, enumerable, configurable: deletable}`; otherwise
    /// keep its attributes and just set the value.
    DefineGlobalFunc {
        name: u32,
        deletable: bool,
    },
    /// GlobalDeclarationInstantiation's collision checks, run atomically at
    /// script entry BEFORE any binding is created: a lexical name colliding
    /// with an existing global lexical or a restricted (non-configurable own)
    /// global property, or a var name colliding with a global lexical, is a
    /// SyntaxError — and the script then creates no bindings at all.
    GlobalDeclChecks(std::rc::Rc<GlobalDecls>),
    /// Create a script-level `let`/`const`/`class` binding in the realm's
    /// global declarative environment: the frame cell at `cell` (starting in
    /// TDZ) is registered under `name` so every later script resolves the
    /// same live binding. The cell must be marked stable.
    DeclareGlobalLex {
        cell: u32,
        name: u32,
        is_const: bool,
    },
    /// Strict-mode `name = rhs` on an unresolved (global) reference: the spec
    /// captures the reference's resolvability BEFORE the right-hand side runs
    /// (an RHS that creates the property cannot rescue the reference), but the
    /// ReferenceError itself is PutValue's — thrown only after the RHS
    /// evaluated without an abrupt completion. `[] -> [resolvable]` (const
    /// index of name); pair with [`Op::GlobalRefThrow`] after the RHS.
    GlobalRefCheck(u32),
    /// As [`Op::GlobalRefCheck`], but `[base] -> [resolvable]`: pops the
    /// with-aware resolved base (from `ResolveNameBase`); an object base means
    /// the name resolved on a with-object and is always resolvable.
    GlobalRefCheckBase(u32),
    /// PutValue's unresolvable-reference throw: `[resolvable, rhs] -> [rhs]`,
    /// throwing ReferenceError (const index of name) when the pre-RHS
    /// resolvability flag is false.
    GlobalRefThrow(u32),
    /// `[obj] -> [proto]`: the object's live [[Prototype]] (through a Proxy
    /// trap when applicable) — `super()`'s GetSuperConstructor.
    GetProtoOf,
    /// First op of every finalizer landing pad: move the completion that
    /// routed control here (if any) from the hand-off slot onto the frame's
    /// finalizer-region stack. `Op::EndFinally` pops the region.
    EnterFinally,
    /// `[base] -> [this]`: WithBaseObject for a bare-identifier call under
    /// `with`/eval scoping — a real with-object becomes the call's `this`;
    /// an eval-vars scope object or unresolved base yields `undefined`.
    WithBaseThis,
    /// Throw ReferenceError if the named global is not defined (TDZ-ish for
    /// `typeof`-safe reads we use LoadGlobalOrUndefined instead).
    LoadGlobalTypeof(u32),

    // ---- `with` statement scope chain ----
    /// Pop the top of stack (an object, after ToObject) and push it as a new
    /// dynamic `with` scope on the frame's with-scope stack.
    PushWithScope,
    /// Pop the innermost `with` scope off the frame's with-scope stack.
    PopWithScope,
    /// Dynamic identifier read inside a `with` block. `name` is the const index
    /// of the identifier. At runtime, the with-scope stack is consulted
    /// (innermost first, honoring @@unscopables); if a scope HasProperty(name)
    /// the value is read from it, otherwise `fallback` (the static
    /// Load{Cell,Upvalue,Global,GlobalTypeof}) is executed instead.
    LoadName {
        name: u32,
        fallback: Box<Op>,
    },
    /// Dynamic identifier write inside a `with` block. Consumes the value on top
    /// of the stack. If a with-scope HasProperty(name) the value is written to
    /// it; otherwise `fallback` (the static Store{Cell,Upvalue,Global}) runs.
    StoreName {
        name: u32,
        fallback: Box<Op>,
    },
    /// `delete name` inside a `with` block. If a with-scope HasProperty(name),
    /// deletes the property from that object and pushes the result; otherwise
    /// pushes `true` (deleting an unresolvable/lexical reference is reported as
    /// success in sloppy mode).
    DeleteName(u32),
    /// Resolve the Reference base for `name` ONCE (spec: compound assignment /
    /// update expressions evaluate the LHS reference a single time). Pushes the
    /// with-object holding `name` per the current with-scope chain, or
    /// `undefined` when the name resolves statically. The captured base is then
    /// consumed by `LoadFromBase`/`StoreToBase`, so a getter/RHS side effect
    /// that deletes the binding can't redirect the later read/write.
    ResolveNameBase(u32),
    /// `[base] -> [value]`: object-environment GetBindingValue against a base
    /// captured by `ResolveNameBase`; a non-object base runs `fallback` (the
    /// static Load{Cell,Upvalue,Global}).
    LoadFromBase {
        name: u32,
        fallback: Box<Op>,
    },
    /// `[base, value] -> []`: PutValue against a captured base; a non-object
    /// base re-pushes the value and runs `fallback` (the static checked store).
    StoreToBase {
        name: u32,
        fallback: Box<Op>,
    },
    /// Pop a base value and throw TypeError if it is null/undefined
    /// (RequireObjectCoercible, run before a computed key's ToPropertyKey).
    RequireCoercible,
    /// Peek the top of stack and throw TypeError unless it is an Object —
    /// the iterator protocol's "result must be an Object" check.
    RequireIterResult,
    /// Mark the most recently pushed try-handler as a `yield*` delegation
    /// handler (see `TryHandler::delegation`). The operand is the ip a
    /// `.return(v)` resumption jumps to (with `v` pushed) so the delegation
    /// loop can forward it to the inner iterator's `return` method;
    /// `u32::MAX` = no return delegation.
    MarkDelegationHandler(u32),
    /// Direct `eval(...)` call site: `[callee, arg0..argN-1] -> [result]`.
    /// When the callee is the %eval% intrinsic, the source compiles against
    /// the scope snapshot `FuncProto::eval_scopes[scope]` and runs with the
    /// caller's `this`/`new.target`/with-chain (spec PerformEval); any other
    /// callee gets an ordinary call.
    /// As [`Op::DirectEval`] but the arguments were built as a spread
    /// array: `[callee, argsArray] -> [result]`. `eval(...list)` is still a
    /// DIRECT eval (the spec keys on the callee, not the argument form).
    DirectEvalSpread {
        scope: u32,
    },
    DirectEval {
        argc: u32,
        scope: u32,
    },
    /// Function-entry op for functions containing direct `eval`: create the
    /// frame's eval-vars object (where sloppy eval `var`s that don't match a
    /// visible binding live) and push it as the OUTERMOST with-scope, so the
    /// function's dynamic name ops — and closures created inside — see
    /// eval-introduced vars.
    InitEvalVars,

    // ---- private class elements ----
    /// ClassDefinitionEvaluation's NewPrivateEnvironment: mint a fresh runtime
    /// [`crate::value::PrivateName`] for each compile-time storage key (string
    /// const indices) and push the environment onto the frame's chain. Closures
    /// created while it is active capture the chain.
    PushPrivateEnv(Rc<[u32]>),
    /// Pop the innermost private environment (end of class definition).
    PopPrivateEnv,
    /// PrivateFieldAdd: `[obj, value] -> [obj]` — append a Field element for
    /// the resolved name; TypeError if the object already has it (a field
    /// initializer re-entered on the same object via return-override).
    PrivateFieldAdd(u32),
    /// PrivateMethodOrAccessorAdd for a method: `[obj, value] -> [obj]`;
    /// TypeError on a duplicate (double initialization).
    PrivateMethodAdd(u32),
    /// PrivateMethodOrAccessorAdd for a merged accessor pair:
    /// `[obj, getter, setter] -> [obj]` (`undefined` = absent side);
    /// TypeError on a duplicate.
    PrivateAccessorAdd(u32),
    /// `#x in obj`: `[obj] -> [bool]` — whether obj's [[PrivateElements]] has
    /// the resolved private name.
    PrivateHasOwn(u32),
    /// `[super, args.., newTarget] -> [instance]`: the construct step of
    /// `super(...)` — `Construct(super, args, newTarget)` (argc is the
    /// payload). The parent allocates `this` (so subclassing a builtin yields
    /// a real exotic instance) with `newTarget.prototype` as its prototype.
    ConstructSuper(u32),
    /// `[super, argsArray, newTarget] -> [instance]`: spread form.
    ConstructSuperSpread,
    /// `[super, newTarget] -> [instance]`: the SYNTHESIZED default derived
    /// constructor's super call. The spec (ClassDefinitionEvaluation) forwards
    /// the constructor's argument list straight to `Construct` — there is no
    /// rest array and no iteration, so a patched `Array.prototype[@@iterator]`
    /// must not be observable here (unlike a source-level `super(...args)`).
    ConstructSuperForward,
    /// `[instance] -> [instance]`: BindThisValue — initialize the derived
    /// constructor's `%this` cell (index payload) IN PLACE so closures that
    /// captured it before `super()` observe the value. Throws a
    /// ReferenceError if the cell is already initialized (`super()` twice).
    BindThisCell(u32),
    /// Same, for a `%this` captured as an upvalue (`super()` in an arrow).
    BindThisUpvalue(u32),
    /// `[ctor, superclass] -> []`: ClassDefinitionEvaluation prototype wiring:
    /// `ctor.prototype.[[Prototype]] = superclass.prototype` and
    /// `ctor.[[Prototype]] = superclass`, handling `extends null` (proto chain
    /// ends; ctor still inherits %Function.prototype%) and throwing TypeError
    /// when the heritage is not a constructor or its `prototype` is neither
    /// object nor null.
    ClassLinkSuper,

    // ---- stack manipulation ----
    Pop,
    Dup,
    /// Duplicate the value 1 below the top (a b -> a a b ... actually a b -> b a b)
    Swap,
    /// Rotate: bring stack[len-3] to top ( a b c -> b c a ).
    Rot3,

    // ---- objects / arrays ----
    NewObject,
    /// Instantiate an all-static-data-key object literal from the pre-built
    /// template at [`FuncProto::obj_tpls`]\[payload\]: pops the template's N
    /// values (pushed in source order) and pushes the object. The template's
    /// property map is CLONED (no hashing, no growth rehash, no per-key
    /// descriptor validation — the compiler proved every key a distinct
    /// static string data property on a fresh ordinary extensible object,
    /// where `CreateDataPropertyOrThrow` cannot observe anything and cannot
    /// fail) and the popped values are written into slots `0..N` in order —
    /// the exact map the generic `NewObject` + N×`DefineField` sequence
    /// builds, at a fraction of the cost. `n` is the key count (kept in the
    /// op so stack-effect tables need no template lookup).
    NewObjectTpl {
        idx: u32,
        n: u32,
    },
    NewArray(u32), // number of initial elements popped
    /// Push the cached, frozen template object for tagged-template literal
    /// `index` (into the function's `templates`): `[] -> [templateObject]`.
    /// Built once per `(proto, index)` and reused on later evaluations.
    GetTemplateObject(u32),
    /// Push a hole into array-literal construction (for elisions).
    ArrayPushElision,
    /// Spread the iterable on top into the array being built (array literal).
    ArraySpread,
    /// obj key value -> ; defines an own (enumerable) data property.
    DefineField,
    /// obj key value -> ; defines a non-enumerable data property (class methods).
    DefineMethod,
    /// obj key getter -> ; defines an enumerable getter (object literals).
    DefineGetter,
    /// obj key setter -> ; defines an enumerable setter (object literals).
    DefineSetter,
    /// obj key getter -> ; defines a non-enumerable getter (class accessors).
    DefineMethodGetter,
    /// obj key setter -> ; defines a non-enumerable setter (class accessors).
    DefineMethodSetter,
    /// `[obj, key, value]` unchanged on the stack; sets the value closure's
    /// [[HomeObject]] to `obj` (MakeMethod). Emitted for object-literal concise
    /// methods/accessors so their `super.prop` resolves against the object.
    SetHomeObject,
    /// Stack unchanged; sets the top value closure's [[HomeObject]] to the
    /// object `n` slots below the top (MakeMethod for private static
    /// methods/accessors, whose stack shape carries no key).
    SetHomeObjectAt(u32),
    /// GetSuperBase: push `[[HomeObject]].[[GetPrototypeOf]]()` from the
    /// frame's function (`undefined` when the home prototype is null).
    GetSuperBase,
    /// `super.NAME` read: `[this, base] -> [value]` — Get(base, NAME) with
    /// receiver `this`.
    SuperGet(u32),
    /// `super[key]` read: `[this, base, key] -> [value]` — ToPropertyKey runs
    /// here (after GetSuperBase, per MakeSuperPropertyReference ordering).
    SuperGetDynamic,
    /// `super.NAME = v`: `[this, base, value] -> [value]` — Set(base, NAME,
    /// value, receiver=this); a failed write throws in strict code.
    SuperSet(u32),
    /// `super[key] = v`: `[this, base, key, value] -> [value]`.
    SuperSetDynamic,
    /// Spread source object into target ( target source -> target ).
    ObjectSpread,
    /// CopyDataProperties with excludedItems for object-rest destructuring:
    /// `[target, src, key1..keyN] -> [target]` (N is the payload; the keys
    /// are already property keys). Excluded keys are never read on the
    /// source — not even [[GetOwnProperty]].
    CopyDataPropertiesExcept(u32),
    GetProp(u32), // const index of name; obj -> value
    /// PrivateGet `obj.#x`: resolve the storage key (const index) through the
    /// frame's private environment, then read the element from the receiver's
    /// own [[PrivateElements]] (TypeError when absent — the brand check).
    /// obj -> value.
    PrivateGet(u32),
    SetProp(u32), // const index of name; obj value -> value
    /// PrivateSet `obj.#x = v`: brand-checks like [`Op::PrivateGet`], then
    /// writes the field / calls the setter (methods and setter-less accessors
    /// are TypeErrors). obj value -> value.
    PrivateSet(u32),
    GetPropDynamic, // obj key -> value
    SetPropDynamic, // obj key value -> value
    /// Delete: obj key -> bool
    DeleteProp(u32),
    DeletePropDynamic,
    /// `in` operator: key obj -> bool
    HasProp,
    /// optional-chain short-circuit: if top is nullish, jump (leaving undefined).
    JumpIfNullish(u32),

    // ---- calls ----
    /// func this argc -> result. Args are on the stack above `this`.
    Call(u32),
    /// func argc -> result (this = undefined). Args on the stack above func.
    CallMethodless(u32),
    /// Construct: ctor argc -> instance.
    New(u32),
    /// Call with a spread-collected argument array: func this argsArray -> result
    CallSpread,
    NewSpread,
    Return,
    /// Implicit return of `this`/last completion for scripts.
    ReturnUndefined,

    // ---- closures ----
    Closure(u32), // const index of FuncProto

    // ---- arithmetic / unary ----
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
    Neg,
    Pos,
    /// ToNumeric coercion (keeps BigInt; used by `++`/`--` for the old value).
    ToNumeric,
    /// Throw a `TypeError` for assignment to a `const` binding.
    ThrowConstAssign,
    /// `import(specifier)`: pops the (already-evaluated) specifier and pushes a
    /// Promise. Module loading is unsupported, so the Promise is rejected — but
    /// returning a real Promise lets `import(x).then(...)`/`.catch(...)` work.
    DynamicImport,
    BitNot,
    Not,
    Inc,
    Dec,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    UShr,
    TypeofExpr, // typeof of value on stack

    // ---- comparison ----
    Eq, // ==
    Ne, // !=
    StrictEq,
    StrictNe,
    Lt,
    Le,
    Gt,
    Ge,
    InstanceOf,

    // ---- control flow ----
    Jump(u32),
    JumpIfTrue(u32),
    JumpIfFalse(u32),
    /// Superinstruction (peephole fusion, see `fuse.rs`): a comparison
    /// immediately followed by `JumpIfFalse(target)` — the dominant loop-test
    /// idiom (`for (…; i < n; …)`). Pops `b` then `a`, computes the comparison
    /// using the **same** helpers as the standalone comparison op (identical
    /// coercion and thrown errors), and branches to `target` when the result is
    /// false. Exactly equivalent to the two-op sequence: the intermediate
    /// boolean the pair would push/pop is never observable to JS.
    CmpBranchFalse {
        cmp: CmpOp,
        target: u32,
    },
    /// Superinstruction: a comparison immediately followed by `JumpIfTrue` —
    /// the bottom-tested loop back-edge (`do { … } while (cond)`) and negated
    /// conditions. Mirror of [`Op::CmpBranchFalse`]; branches to `target` when
    /// the comparison is true. Same helpers, same coercion/throw behavior.
    CmpBranchTrue {
        cmp: CmpOp,
        target: u32,
    },
    /// Superinstruction: `LoadCellConst ; CmpBranchFalse` — the complete
    /// top-tested loop condition (`i < N`) in ONE dispatch. The cell read keeps
    /// the `LoadCell` TDZ check; the comparison and branch reuse the
    /// `CmpBranchFalse` helpers, so coercion order and thrown errors are
    /// identical to the unfused sequence.
    CmpCellConstBranchFalse {
        cell: u32,
        konst: u32,
        cmp: CmpOp,
        target: u32,
    },
    /// Mirror of [`Op::CmpCellConstBranchFalse`] for `JumpIfTrue` back-edges.
    CmpCellConstBranchTrue {
        cell: u32,
        konst: u32,
        cmp: CmpOp,
        target: u32,
    },
    /// Superinstruction: `LoadCellConst ; Add` — push `cell + konst` via the
    /// same `op_add` helper (Number fast path, string concat, coercions and
    /// throws identical). The `fib(n - 1)`-style argument computation.
    AddCellConst {
        cell: u32,
        konst: u32,
    },
    /// Superinstruction: `LoadCellConst ; <binop>` for the non-`Add` binary
    /// arithmetic/bitwise ops — push `cell <op> konst` via the same
    /// `Vm::arith` helper.
    ArithCellConst {
        cell: u32,
        konst: u32,
        kind: crate::exec::ArithKind,
    },
    /// Superinstruction: a statement-position `i++`/`++i`/`i--`/`--i` on a cell
    /// binding — the 6-op window `LoadCell; ToNumeric; Dup; Inc; StoreCell; Pop`
    /// (or its prefix mirror) collapsed to one dispatch. Semantics preserved
    /// exactly: TDZ check on the read, `ToNumeric` (which may run user code —
    /// `valueOf` — that reassigns the binding first), then the same
    /// `unary_arith` increment, then a plain in-place `StoreCell` write. The
    /// old/new values the sequence would leave on the stack are consumed by the
    /// window's own `Dup`/`Pop`, so eliding them is unobservable.
    IncCellStmt {
        cell: u32,
        dec: bool,
    },
    /// Superinstruction: `LoadCell(src) ; InitCell(dest)` — the per-iteration
    /// `let` copy at loop-body entry (5.0% of executed pairs in the Phase-0
    /// survey). Same TDZ check on the read; the init keeps `InitCell`'s
    /// stable-vs-fresh-`Rc` behavior for `dest`.
    LoadCellInit {
        src: u32,
        dest: u32,
    },
    /// Pop; jump if falsy but leave the value if truthy (for `&&`). Actually we
    /// implement `&&`/`||`/`??` with peek-based jumps below.
    JumpIfFalsyPeek(u32), // peek top; if falsy jump (keep), else pop
    JumpIfTruthyPeek(u32),
    JumpIfNullishPeek(u32),
    /// Optional CALL short-circuit for method callees (`o.m?.()`): stack is
    /// [receiver, func]. Peek func; if nullish, pop BOTH, push `undefined`,
    /// and jump (the optional chain's end expects exactly one value). Falls
    /// through with the stack untouched otherwise.
    JumpIfNullishDropUnder(u32),

    // ---- exceptions ----
    Throw,
    /// Push a try handler: catch target, finally target (u32::MAX if none).
    PushTryHandler {
        catch: u32,
        finally: u32,
    },
    PopTryHandler,
    /// `break`/`continue` that crosses one or more enclosing `finally` regions:
    /// park a `Jump` completion and run the crossed finallys (down to the target
    /// loop's handler depth `boundary`) before jumping to `target`.
    CompletionJump {
        target: u32,
        boundary: u32,
    },
    /// End of a `finally` body: if a non-local completion is parked, resume it
    /// (run the next outer finally, or perform return/throw/break/continue);
    /// otherwise the finalizer ran on the normal path and execution falls through.
    EndFinally,

    // ---- iteration ----
    /// Get iterator from iterable on stack (calls Symbol.iterator).
    GetIterator,
    GetAsyncIterator,
    /// iterator -> iterator done? value pushed; advances. Pushes (value, done).
    /// We implement as: IteratorNext leaves [iterator] and pushes result obj;
    /// the compiler then reads .done/.value.
    IteratorNext,
    /// Fused sync for-of protocol round: pops `[next, iterator]` (the iterator
    /// record the loop header read once), pushes `[value, done]` — `value` is
    /// `undefined` when done. Observably identical to the sequence it replaces
    /// (`Call(0); RequireIterResult; Dup; GetProp done; …; GetProp value`),
    /// but when `next` is a pinned canonical builtin-iterator `next`
    /// (`realm.builtin_iter_next`) the step runs inline: no call frame, no
    /// `{value, done}` result object, no done/value property reads.
    IteratorStepValue,
    /// Close the iterator (calls return()) — used on early loop exit.
    IteratorClose,
    /// for-in: build a list of enumerable keys from object; push an enumerator.
    ForInEnumerate,
    /// Advance enumerator: push next key + has_next flag.
    ForInNext,
    /// Pop the current for-in enumerator (at loop end).
    ForInPop,

    // ---- generators / async ----
    /// Mark current frame as a generator/async and yield the initial suspended
    /// generator object (used at generator function entry). Emitted by the VM,
    /// not normally by the compiler.
    Yield,
    YieldStar, // delegate yield*
    Await,
    /// Suspend a generator/async-generator after its parameter prologue has run
    /// (parameters are evaluated at call time per spec; the body runs lazily).
    GeneratorStart,
    /// Async/generator function epilogue.
    AsyncReturn,

    // ---- misc ----
    /// Convert top to property key (ToPropertyKey).
    ToPropertyKey,
    /// Convert top to string (template parts).
    ToStringOp,
    /// Concatenate `n` strings on the stack into one (template literals).
    ConcatStrings(u32),
    /// Build a RegExp from (pattern, flags) consts.
    NewRegExp {
        pattern: u32,
        flags: u32,
    },
    /// `[.., key, fn] -> [.., key, fn]` (peek): SetFunctionName for a
    /// computed-key anonymous function/class value — name becomes the runtime
    /// key (a Symbol key yields "[description]" or ""), with the payload
    /// const ("", "get", "set") as prefix.
    SetFunctionNameFromKey(u32),
    /// `[obj, v] -> [obj]`: object-literal `__proto__: v` — set obj's
    /// [[Prototype]] to v when v is an Object or null; ignore otherwise.
    SetProtoFromLiteral,
    /// Open a `using` dispose capability for the entering block/body.
    PushDisposeScope,
    /// `[v] -> [v]` (peek): AddDisposableResource — record `v` and its
    /// dispose method (`@@dispose`; for `await using`, `@@asyncDispose`
    /// falling back to `@@dispose`) in the innermost dispose scope.
    /// Nullish `v` records nothing; a non-object or a missing/uncallable
    /// method is a TypeError (thrown BEFORE the binding initializes).
    TrackDisposable {
        is_await: bool,
    },
    /// DisposeResources: pop the innermost dispose scope and call each
    /// method (reverse order). Runs on a finally landing pad with the
    /// in-flight completion parked: a dispose error converts the parked
    /// completion to a throw, chaining prior throws via SuppressedError.
    DisposeScope,
    /// Async DisposeResources step: take the TOP resource off the innermost
    /// dispose scope and call its method (a call error merges like
    /// [`Op::DisposeScope`]); pushes `[result, more]` — when the scope is
    /// exhausted it is popped and `[undefined, false]` is pushed. The
    /// compiled landing pad Awaits `result` between steps (`await using`).
    DisposeAsyncNext,
    /// `[error] -> []`: merge an awaited dispose rejection into the parked
    /// completion (same chaining as [`Op::DisposeScope`]).
    MergeDisposeError,
    /// no-op / line marker
    Nop,
    /// Create the `arguments` object from current frame.
    LoadArguments,
    /// `[] -> [n]`: `arguments.length` read straight off the frame's argument
    /// list. Emitted only where the compiler proved the function's
    /// `arguments` object is never otherwise observed (so it is never
    /// built); see `Compiler::args_direct`.
    ArgsLength,
    /// `[key] -> [value]`: `arguments[key]` read straight off the frame's
    /// argument list — same proof as [`Op::ArgsLength`]. A key that is not
    /// an in-range index takes the ordinary lookup on a freshly built
    /// (unmapped) arguments object.
    ArgsGet,
    /// A typed loop kernel sits at this loop header (see [`Kernel`] and
    /// `kernel.rs`). The payload indexes [`FuncProto::kernels`]. Placed by the
    /// kernelization pass REPLACING the original header op (which is preserved
    /// as [`Kernel::fallback`]), so every other instruction index — and every
    /// jump target — in the function is unchanged.
    LoopKernel(u32),
}

// =============================================================================
// Typed loop kernels
// =============================================================================

/// Fixed size of one kernel register WINDOW. Translation declines any kernel
/// needing more than `KWIN` registers (every observed kernel uses ≤ 10), so
/// the executors can hold registers in a `&mut [f64; KWIN]` and index it as
/// `regs[(r as usize) & KWIN_MASK]` — the mask proves the index in-bounds to
/// the compiler, eliminating the per-access bounds check (measured at 12–17%
/// of kernel-owned workloads) with zero `unsafe`. Translation guarantees every
/// register index is `< n_regs ≤ KWIN`, so the mask never changes a valid
/// index; it only removes the panic branch. The reference semantics of the
/// kernel ops (`chidori_kspec`) owns the constant.
pub const KWIN: usize = chidori_kspec::KWIN;
/// `KWIN - 1`, the index mask (KWIN is a power of two).
pub const KWIN_MASK: usize = chidori_kspec::KWIN_MASK;

/// The kernel register machine's instruction set: unboxed `f64` registers, no
/// operand stack, no heap values. Produced by `kernel.rs` from an eligible
/// loop region's bytecode; executed by `Vm::run_kernel`. `target` fields index
/// [`Kernel::code`]. Numeric semantics are shared with the interpreter
/// (`number_arith_raw`, `js_mod`, `to_int32`, …) so results are bit-identical
/// to the generic path on `Number` inputs — which the entry guard establishes
/// and the (closed-under-arithmetic) op set preserves.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug)]
pub enum KOp {
    /// `regs[dst] = regs[src]`
    Mov { dst: u16, src: u16 },
    /// `regs[dst] = k`
    Const { dst: u16, k: f64 },
    /// `regs[dst] = regs[a] + regs[b]` (numeric `+`; strings can't occur here)
    Add { dst: u16, a: u16, b: u16 },
    /// `regs[dst] = regs[a] + k`
    AddK { dst: u16, a: u16, k: f64 },
    /// `regs[dst] = regs[a] <kind> regs[b]` (same table as `number_arith`)
    Arith {
        kind: crate::exec::ArithKind,
        dst: u16,
        a: u16,
        b: u16,
    },
    /// `regs[dst] = regs[a] <kind> k`
    ArithK {
        kind: crate::exec::ArithKind,
        dst: u16,
        a: u16,
        k: f64,
    },
    /// `regs[dst] = -regs[src]`
    Neg { dst: u16, src: u16 },
    /// `regs[dst] = ~ToInt32(regs[src])`
    BitNot { dst: u16, src: u16 },
    /// SUPERINSTRUCTION (translation-time fusion of two adjacent ops; see
    /// `fuse_kops`): two `Mov`s executed sequentially in one dispatch. The
    /// unfused second op stays in the next code slot as a branch-target
    /// landing pad; a fused arm skips it (`pc += 2`).
    Mov2 { d1: u16, s1: u16, d2: u16, s2: u16 },
    /// SUPERINSTRUCTION: `Arith` followed by `Add`, sequentially — the
    /// `s += a <op> b` accumulation shape.
    ArithAdd {
        kind: crate::exec::ArithKind,
        dst: u16,
        a: u16,
        b: u16,
        d2: u16,
        a2: u16,
        b2: u16,
    },
    /// SUPERINSTRUCTION: `AddK` followed by an unconditional `Br` — the
    /// `i += 1; continue` loop back-edge (same poll cadence as the `Br`).
    AddKBr {
        dst: u16,
        a: u16,
        k: f64,
        target: u16,
    },
    /// SUPERINSTRUCTION: `ArithK` followed by `Add` — the `s += a <op> K`
    /// accumulation shape after const-propagation folded the constant.
    ArithKAdd {
        kind: crate::exec::ArithKind,
        dst: u16,
        a: u16,
        k: f64,
        d2: u16,
        a2: u16,
        b2: u16,
    },
    /// SUPERINSTRUCTION: `LoadLen` followed by `BrCmp` — the `i < a.length`
    /// loop header test in one dispatch. Element/length semantics (and the
    /// `bail` edge) are exactly [`KOp::LoadLen`]'s; the compare-and-branch is
    /// exactly [`KOp::BrCmp`]'s.
    LenBrCmp {
        dst: u16,
        obj: u16,
        bail: u16,
        cmp: CmpOp,
        a: u16,
        b: u16,
        if_true: bool,
        target: u16,
    },
    /// SUPERINSTRUCTION: `LoadElem` followed by `Add` — the `s += a[i]`
    /// accumulation shape. Element semantics (and the `bail` edge) are
    /// exactly [`KOp::LoadElem`]'s.
    LoadElemAdd {
        dst: u16,
        obj: u16,
        idx: u16,
        bail: u16,
        d2: u16,
        a2: u16,
        b2: u16,
    },
    /// `regs[dst] = <utf16 length>` of the pinned STRING in string slot
    /// `str`. TOTAL (no bail): the entry guard proved the slot holds a flat
    /// ASCII string, strings are immutable, and the local is pinned — the
    /// length is an activation constant.
    StrLen { dst: u16, str: u16 },
    /// `regs[dst] = charCodeAt(regs[idx])` over the pinned ASCII string in
    /// string slot `str`. TOTAL on the interpreter tier (no bail is ever
    /// taken there): the index conversion (ToIntegerOrInfinity — NaN→0,
    /// truncate toward zero, saturating) and the out-of-range NaN result
    /// are computed exactly in-kernel; the entry guard proved the receiver
    /// a flat ASCII string (unit == byte) and the canonical
    /// `String.prototype.charCodeAt` resolution. `bail` exists for the
    /// JIT's INT-typed bodies, where an out-of-range index cannot produce
    /// the NaN an i64 register has no representation for — it resumes the
    /// generic interpreter at the call, which computes that NaN.
    CharCodeAt {
        dst: u16,
        str: u16,
        idx: u16,
        bail: u16,
    },
    /// SUPERINSTRUCTION: `LoadElem` followed by `Arith` — the
    /// `d += a[i] * b[i]` dot-product shape's second load feeding its
    /// multiply (which the `(Arith, Add)` fusion then folds separately).
    LoadElemArith {
        dst: u16,
        obj: u16,
        idx: u16,
        bail: u16,
        kind: crate::exec::ArithKind,
        d2: u16,
        a2: u16,
        b2: u16,
    },
    /// unconditional jump
    Br { target: u16 },
    /// numeric compare-and-branch: jump when `cmp(a, b) == if_true`
    BrCmp {
        cmp: CmpOp,
        a: u16,
        b: u16,
        if_true: bool,
        target: u16,
    },
    /// as [`KOp::BrCmp`] with a constant right operand
    BrCmpK {
        cmp: CmpOp,
        a: u16,
        k: f64,
        if_true: bool,
        target: u16,
    },
    /// jump when `regs[src]` is falsy (`0`, `-0`, or NaN)
    BrFalsy { src: u16, target: u16 },
    /// jump when `regs[src]` is truthy
    BrTruthy { src: u16, target: u16 },
    /// `regs[dst] = <element>` of the dense array in object slot `obj` at
    /// index `regs[idx]` — IF the index is a non-negative integral f64, the
    /// array is unshadowed (`props` empty), the element is in bounds, not a
    /// hole, and a `Number`. Anything else jumps to the [`KOp::Exit`] at
    /// kernel pc `bail`, which resumes the generic interpreter AT the access
    /// op with the operand stack reconstructed — the slow path then performs
    /// the exact spec semantics (prototype walk, holes, getters, strings).
    LoadElem {
        dst: u16,
        obj: u16,
        idx: u16,
        bail: u16,
    },
    /// In-place dense element overwrite (the `Op::SetPropDynamic` fast-path
    /// conditions exactly: unshadowed dense array, integral in-bounds index,
    /// existing non-hole slot). Everything else bails like [`KOp::LoadElem`].
    StoreElem {
        obj: u16,
        idx: u16,
        val: u16,
        bail: u16,
    },
    /// Pinned-native `Array.prototype.push` over the dense array in object
    /// slot `obj`: append `Value::Number(regs[val])` and set `regs[dst]` to
    /// the new length. The activation entry verified the canonical `push`
    /// still resolves (`Kernel::uses_array_push`) and — via the
    /// `stores_elems` chain guard — that no prototype can intercept element
    /// creation; the op re-checks the receiver per push (unshadowed `props`
    /// empty, extensible, direct proto IS the canonical Array.prototype,
    /// dense bound) and bails to the generic `Call` otherwise.
    ArrayPush {
        obj: u16,
        val: u16,
        dst: u16,
        bail: u16,
    },
    /// Pinned-native `Array.prototype.pop` over the dense array in object
    /// slot `obj`: remove the last element (a non-hole `Number`, else bail —
    /// an empty array's `undefined` result and a trailing hole's prototype
    /// consult belong to the generic path) and set `regs[dst]` to it. Entry
    /// guard as [`KOp::ArrayPush`] (canonical method + receiver resolution,
    /// `Kernel::uses_array_pop`); the receiver conditions re-check per op.
    ArrayPop { obj: u16, dst: u16, bail: u16 },
    /// `regs[dst] = <length>` of the dense array in object slot `obj`
    /// (unshadowed only — a reified `length` marker bails).
    LoadLen { dst: u16, obj: u16, bail: u16 },
    /// Materialize a comparison as a BOOLEAN register (`0.0`/`1.0`): the
    /// translator types the destination as Bool, so it writes back as
    /// `Value::Bool` and never feeds an array index.
    CmpSet {
        cmp: CmpOp,
        dst: u16,
        a: u16,
        b: u16,
    },
    /// `regs[dst] = ToBoolean(regs[src]) ? 0.0 : 1.0` (JS `!x` on a scalar).
    BoolNot { dst: u16, src: u16 },
    /// `regs[dst] = Math.<kind>(regs[src])` via the builtin's own core fn.
    Math1 { kind: KMath, dst: u16, src: u16 },
    /// `regs[dst] = Math.<kind>(regs[a], regs[b])`.
    Math2 {
        kind: KMath,
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Leave the kernel: write every mapped local back to `frame.locals`,
    /// materialize the operand stack from `shapes[shape]` (Numbers from
    /// registers, objects from object slots), and resume the bytecode
    /// interpreter at `resume_ip`.
    Exit { resume_ip: u32, shape: u16 },
    /// FUNCTION kernels only (`FuncProto::fn_kernel`): finish the frameless
    /// call, yielding `regs[src]` as the call's result — `Value::Bool` when
    /// the register is statically boolean-typed, else `Value::Number`. Never
    /// emitted for loop kernels (their region has no `Return` on the
    /// allowlist).
    Ret { src: u16, boolean: bool },
    /// Named own-property READ (`o.a`) on the pinned object in
    /// [`Kernel::props_used`] entry `prop`. No per-access check and no bail:
    /// the kernel ENTRY resolved the property to a raw slot index and proved
    /// it a `Number`-holding own data property on an `Internal::Ordinary`
    /// object — and nothing inside a kernel region can restructure a
    /// property map (no calls, no property creation/deletion; the only
    /// in-kernel property writes are [`KOp::StoreProp`]'s in-place `Number`
    /// overwrites), so the slot and its Number-ness hold for the whole
    /// activation. Any entry-time surprise declines the activation into the
    /// generic fallback iteration instead.
    LoadProp { dst: u16, prop: u16 },
    /// Named own-property WRITE (`o.a = v`) — the in-place overwrite of the
    /// entry-resolved WRITABLE own data property (exactly the interpreter's
    /// `Op::SetProp` fast-path conditions). See [`KOp::LoadProp`] for why no
    /// per-access check is needed.
    StoreProp { prop: u16, src: u16 },
    /// LOOP kernels only: call the PINNED CLOSURE of
    /// [`Kernel::callee_slots`]`[fslot]` — a plain bytecode function whose
    /// proto carries a (non-recursive, Number-returning) function kernel —
    /// by running that kernel's register program on a dedicated window above
    /// the caller's registers. The window's upvalue registers were loaded
    /// ONCE at entry (the callee resolution — an oslot local or a
    /// global-object own data property, see [`KCalleeSrc`] — is an
    /// activation constant, so the closure identity is pinned); per call
    /// only the `argc` argument registers at `base..` copy in, and the
    /// callee's `Ret` value copies out to `dst`. A cell-writing callee
    /// ([`Kernel::uv_writes`]) additionally flushes its written registers
    /// back to the cells after EVERY call, so a mid-loop bail resumes the
    /// generic loop against current cell state; cross-window cell aliasing
    /// declines at entry. The entry guard verified everything a per-call
    /// `run_fn_kernel` guard would (arguments are statically Numbers here),
    /// plus one depth check for the whole activation (the loop calls at a
    /// CONSTANT depth). No trace sink may be active (it would see an
    /// enter/exit per call on the generic path).
    CallKernel {
        dst: u16,
        fslot: u16,
        base: u16,
        argc: u16,
    },
    /// FUNCTION kernels only: a DIRECT SELF-RECURSIVE call (`fib(n - 1)`
    /// inside `fib`), executed as a fresh register WINDOW running the same
    /// kernel code from pc 0 — no frame, no `Value`s, just an explicit
    /// (return-pc, dst, window) stack in the executor. `argc` argument
    /// registers sit contiguously at `base..`; the callee's `Ret` lands in
    /// `regs[dst]` of the calling window (always a Number — recursive
    /// kernels reject boolean returns). Only emitted when the body's callee
    /// is `LoadGlobal` of the function's OWN name or a callee-position
    /// captured binding; the entry guard then verifies the referenced
    /// bindings still hold the expected closures ([`Kernel::rec`]), so a
    /// rebound name/cell declines to the generic path. `callee` selects the
    /// target: 0 = the invoked closure itself (via its own global name),
    /// `1 + i` = the closure resolved for [`KernelRec::globals`]`[i]`
    /// (global mutual recursion), `1 + globals.len() + j` = the closure the
    /// cell at [`KernelRec::upvalues`]`[j]` holds (function-scoped self or
    /// mutual recursion, member-mapped per activation). Depth is tracked
    /// against the interpreter's limit; an overflow ABANDONS the (pure,
    /// side-effect-free) kernel activation and reruns the whole call
    /// generically, which raises the spec RangeError.
    SelfCall {
        dst: u16,
        base: u16,
        argc: u16,
        callee: u16,
    },
}

/// How a recursive function kernel's body referenced the function ITSELF —
/// the entry guard verifies each holds the very closure being invoked
/// (pointer identity), so a rebound/shadowed reference declines to the
/// generic path.
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum SelfRefKind {
    /// `function f() { … f() … }` — via the global binding `f`. (A
    /// captured-cell reference is not a self-REF: callee-position upvalues
    /// are speculated as family CALLEES — [`KernelRec::upvalues`] — and the
    /// entry resolution decides per activation whether the cell holds the
    /// invoked closure itself or a partner.)
    Global(Box<str>),
}

/// Recursion descriptor for a FUNCTION kernel containing [`KOp::SelfCall`]s.
/// Present iff the kernel is recursive; such kernels run on the windowed
/// executor (`Vm::run_fn_kernel_rec`) or, under the `jit` feature, as
/// mutually-recursive native functions compiled against the resolved family.
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, PartialEq)]
pub struct KernelRec {
    /// Every way the body referenced the invoked function itself by NAME.
    pub self_refs: Box<[SelfRefKind]>,
    /// GLOBAL names of the OTHER functions the body calls recursively
    /// (mutual recursion): [`KOp::SelfCall`] `callee` `1 + i` targets the
    /// closure the entry guard resolves for `globals[i]`. The guard requires
    /// each to be a plain data global holding a plain bytecode closure with
    /// a compatible recursive-class kernel, closed transitively over the
    /// whole call family.
    pub globals: Box<[Box<str>]>,
    /// UPVALUE indices the body calls through (function-scoped recursion:
    /// `const f = () => … f() …` self-capture, and function-scoped MUTUAL
    /// recursion — `isEven`/`isOdd` defined inside a function capturing each
    /// other): [`KOp::SelfCall`] `callee` `1 + globals.len() + j` targets
    /// the closure held by the cell at `upvalues[j]`. Which family member
    /// that is — the invoked closure itself or a partner — is resolved (and
    /// re-verified) per activation by the entry guard; the cell must hold a
    /// plain bytecode closure with a compatible kernel, closed transitively
    /// over the whole call family.
    pub upvalues: Box<[u32]>,
}

/// A numeric register's source: a frame local (read/write), a captured
/// upvalue cell (read-only snapshot), or — FUNCTION kernels only — a call
/// argument (read-only; the entry guard requires it present and a `Number`).
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum KSlot {
    Local(u32),
    Upvalue(u32),
    Arg(u32),
}

/// One named-property access class in a kernel (`o.a` / `o.a = v` sites over
/// the pinned base object in oslot `oslot`): resolved ONCE per kernel
/// activation to a raw property-map slot index AND LOCALIZED into a
/// dedicated register at the tail of the register file — the entry loads
/// the slot's current value, the build pass rewrote every in-region access
/// into a register `Mov` (then propagated/deleted by the cleanup pass), and
/// `store`-class registers are written back to the slot on every exit /
/// bail / interrupt unwind. The entry check requires an
/// [`crate::value::Internal::Ordinary`] receiver whose OWN data property
/// `key` exists, holds a `Number` (the register must carry the current
/// value even for a store-only class, so a conditionally skipped store
/// writes the original back), is writable when `store`, and does not alias
/// another class's (object, slot) — declining the activation otherwise.
/// Slot indices are stable for the activation because kernel regions
/// contain no calls and no property creation/deletion.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub struct KProp {
    pub oslot: u16,
    pub key: Box<str>,
    pub load: bool,
    pub store: bool,
}

/// One pinned CALLEE of a loop kernel (see [`KOp::CallKernel`]): where the
/// closure resolves from, and the smallest `argc` any call site in the
/// region supplies — the entry guard requires the callee's function kernel
/// to consume no argument index at or beyond it (a shorter call would need
/// the generic `undefined` parameter).
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub struct KCallee {
    pub source: KCalleeSrc,
    pub min_argc: u16,
}

/// Where a pinned callee's closure lives. Both are activation constants: an
/// oslot local is never stored to in-region, and nothing inside a kernel
/// region can rebind a global — `StoreGlobal` is not on the allowlist, and
/// a [`KProp`] store aimed at the same global-object property cannot pass
/// its own holds-a-Number entry check while this guard sees a closure.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum KCalleeSrc {
    /// The closure is held in this oslot local (discovered like an array
    /// base; in-region stores to it reject).
    Oslot(u16),
    /// The closure is the value of a global-object OWN DATA property — the
    /// exact fast path `LoadGlobal` takes for a top-level `function`
    /// binding. Accessor, proto-inherited, and missing globals decline the
    /// activation into the generic loop (which then resolves or throws
    /// exactly as the spec says).
    Global(Box<str>),
}

/// One operand-stack slot of a kernel exit shape, bottom-up: a `Number` read
/// from a register, an object read from an object slot, or a canonical Math
/// intrinsic (the entry guard proved the live values ARE the canonicals, so a
/// bail can reconstruct them from the realm).
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug)]
pub enum KShapeSlot {
    Num(u16),
    /// The canonical `Array.prototype.push` function object (the entry guard
    /// proved the live value IS the canonical, so a bail reconstructs it
    /// from the realm — exactly like `MathFn`).
    ArrayPushFn,
    /// The canonical `Array.prototype.pop`, likewise.
    ArrayPopFn,
    /// A register statically typed BOOLEAN (holds exactly 0.0/1.0):
    /// materialized as `Value::Bool` — `typeof` must not see a number.
    Bool(u16),
    Obj(u16),
    MathObj,
    MathFn(KMath),
    /// The pinned string in string slot `s` (cached at kernel entry).
    Str(u16),
    /// The canonical `String.prototype.charCodeAt` function object (entry
    /// guard proved the live resolution IS the canonical — like `MathFn`).
    CharCodeFn,
}

/// The `Math` methods the loop kernels can execute directly. Every kind maps
/// to the SAME core function its builtin uses (`builtins::numbers`), so
/// results are bit-identical; the kernel entry guard identity-checks the
/// global `Math` binding and each used method against the realm's canonical
/// objects (methods are writable — a monkeypatched `Math.max` makes the
/// kernel decline, it never runs the stale intrinsic).
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum KMath {
    Abs,
    Floor,
    Ceil,
    Round,
    Trunc,
    Sign,
    Sqrt,
    Fround,
    Min2,
    Max2,
    Pow2,
    Imul2,
}

impl KMath {
    pub const ALL: [KMath; 12] = [
        KMath::Abs,
        KMath::Floor,
        KMath::Ceil,
        KMath::Round,
        KMath::Trunc,
        KMath::Sign,
        KMath::Sqrt,
        KMath::Fround,
        KMath::Min2,
        KMath::Max2,
        KMath::Pow2,
        KMath::Imul2,
    ];

    pub fn name(self) -> &'static str {
        match self {
            KMath::Abs => "abs",
            KMath::Floor => "floor",
            KMath::Ceil => "ceil",
            KMath::Round => "round",
            KMath::Trunc => "trunc",
            KMath::Sign => "sign",
            KMath::Sqrt => "sqrt",
            KMath::Fround => "fround",
            KMath::Min2 => "min",
            KMath::Max2 => "max",
            KMath::Pow2 => "pow",
            KMath::Imul2 => "imul",
        }
    }

    pub fn from_name(name: &str) -> Option<KMath> {
        KMath::ALL.iter().copied().find(|k| k.name() == name)
    }

    /// Call arity the kernel translates (`Math.min`/`max` are variadic; only
    /// the 2-argument form is kernelized).
    pub fn arity(self) -> usize {
        match self {
            KMath::Min2 | KMath::Max2 | KMath::Pow2 | KMath::Imul2 => 2,
            _ => 1,
        }
    }
}

/// One compiled loop kernel: the register program for a bytecode loop region
/// whose every op is numeric and whose every binding is a `frame.locals` slot.
///
/// Register file layout: registers `0..locals.len()` mirror the mapped frame
/// locals (`regs[r]` ↔ `frame.locals[locals[r]]`); registers above that are
/// the canonical operand-stack slots (`S(d) = locals.len() + d`).
///
/// The runtime contract lives in `Vm::run_kernel`: the kernel runs only when
/// no op budget is installed, and only after verifying every mapped local
/// currently holds a `Number` (the GUARD). A guard failure executes
/// `fallback` — the original loop-header op — so the loop proceeds generically
/// for that iteration and the kernel retries at the next back-edge arrival
/// (late entry: a `let x;` warming to a number on iteration 1 enters the
/// kernel from iteration 2).
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub struct Kernel {
    pub code: Box<[KOp]>,
    /// Numeric slots mirrored into registers `0..locals.len()`: frame locals
    /// (read/write) and UPVALUES (snapshots — no call can run inside a
    /// kernel, so nothing else can write a captured cell mid-activation).
    /// The guard requires `Value::Number` in every one; `Local` slots write
    /// back in loop kernels, and upvalue slots listed in [`Kernel::uv_writes`]
    /// flush back in function kernels. Loop-kernel regions still reject
    /// in-region upvalue writes at translation.
    ///
    /// FUNCTION kernels additionally use `Arg` slots (read-only; the guard
    /// requires the argument present and a `Number`), and their `Local` slots
    /// are pure register scratch — no frame exists, so they are neither
    /// guarded nor written back (translation proves store-before-read on
    /// every path).
    pub locals: Box<[KSlot]>,
    /// `frame.locals` indices statically typed BOOLEAN, mirrored into the
    /// registers right after the numeric ones (as 0.0/1.0). The guard
    /// requires `Value::Bool`; write-back restores `Value::Bool` — a kernel
    /// must never turn a boolean binding into a number (`typeof`).
    pub bool_locals: Box<[u32]>,
    /// `frame.locals` indices of ARRAY BASES (`a` in `a[i]`/`a.length`):
    /// object slot `s` caches that local's `JsObject` at kernel entry. The
    /// guard requires each to hold an object; per-access checks do the rest.
    /// Disjoint from `locals`, and never stored to inside the region.
    pub oslots: Box<[u32]>,
    /// `frame.locals` indices of STRING BASES (`s` in `s.charCodeAt(i)` /
    /// `s.length`): string slot `n` caches that local's `JsString` at kernel
    /// entry. The guard requires each to hold a FLAT ASCII string (unit ==
    /// byte, so every read is O(1)); strings are immutable and the local is
    /// pinned, so no per-access re-checks exist. Disjoint from `locals`.
    pub sslots: Box<[u32]>,
    /// Whether the region calls `charCodeAt` (the entry guard then
    /// identity-checks the canonical `String.prototype.charCodeAt`).
    pub uses_char_code: bool,
    /// Operand-stack shapes for [`KOp::Exit`] (bottom-up).
    pub shapes: Box<[Box<[KShapeSlot]>]>,
    /// Futility latch — a pure performance side effect (never serialized,
    /// never observable; the fallback path is byte-identical). A BAIL exit
    /// (non-empty shape: mid-expression operands to reconstruct) bumps it, a
    /// clean exit (empty shape: a statement-boundary loop exit) decays it;
    /// at [`crate::exec::KERNEL_FUTILITY_LATCH`] the guard stops trying and
    /// the loop runs generically — the pattern of a region whose element
    /// types never match the kernel's speculation (an object-array loop in
    /// glue code bails on EVERY iteration; the guard+enter+bail cycle would
    /// otherwise be paid per iteration forever).
    pub futile: std::cell::Cell<u8>,
    /// Cranelift-compiled native code for this kernel (`jit` feature only;
    /// see `crate::jit`). Empty until the first activation with the tier
    /// enabled; then `Some(None)` when translation declined (an op outside
    /// the scalar subset — the kernel stays on the interpreter tier) or
    /// `Some(Some(_))` with the compiled code. Like `futile` and the inline
    /// caches, a pure performance side effect: never serialized, never
    /// observable — the native code computes bit-identical results, and a
    /// cloned kernel simply compiles again on its own first activation.
    #[cfg(feature = "jit")]
    #[serde(skip)]
    pub native: crate::jit::NativeCache,
    /// Template native code for this kernel (`native` feature; see
    /// `crate::native`). Same contract as `native` above.
    #[cfg(feature = "native")]
    #[serde(skip)]
    pub tmpl: crate::native::TemplateCache,
    /// Synthetic BATCH kernels built around this FUNCTION kernel by the
    /// array-HOF batch driver (`jit` feature; see `crate::jit::BatchCache`),
    /// one per batch mode, each carrying its own `native` cache compiled
    /// against exactly this kernel's proto. Empty for loop kernels and any
    /// function kernel never used as a batchable callback.
    #[cfg(feature = "jit")]
    #[serde(skip)]
    pub batch: crate::jit::BatchCache,
    /// Named-property access classes ([`KOp::LoadProp`]/[`KOp::StoreProp`]),
    /// entry-resolved to raw slot indices. See [`KProp`].
    pub props_used: Box<[KProp]>,
    /// Pinned closure callees ([`KOp::CallKernel`]), entry-verified. See
    /// [`KCallee`].
    pub callee_slots: Box<[KCallee]>,
    /// Math intrinsics this kernel executes: the entry guard identity-checks
    /// the global `Math` binding and each of these methods against the
    /// realm's canonical objects before running.
    pub math_used: Box<[KMath]>,
    /// Total register count (mapped locals + canonical stack slots).
    pub n_regs: u16,
    /// FUNCTION kernels containing [`KOp::SelfCall`]: how the body
    /// references itself and its mutual-recursion partners. `None` for loop
    /// kernels and non-recursive function kernels. See [`KernelRec`].
    pub rec: Option<Box<KernelRec>>,
    /// FUNCTION kernels: the static return type — `true` when every
    /// completing path returns a BOOLEAN (`isEven`-style predicates). A
    /// recursive kernel's translation types every [`KOp::SelfCall`] dst
    /// register by this (mixed-type recursive returns stay generic), and
    /// the mutual-recursion entry guard requires it to AGREE across the
    /// whole resolved call family.
    pub ret_bool: bool,
    /// FUNCTION kernels: 1 + the highest argument index the body consumes
    /// (0 = none). A recursive call must supply at least this many
    /// arguments — a shorter call would need the generic `undefined`
    /// parameter. Self-calls are checked at translation; mutual-recursion
    /// call sites are checked against the RESOLVED callee's value by the
    /// entry guard.
    pub args_used: u32,
    /// NON-RECURSIVE FUNCTION kernels: captured upvalue cells the body
    /// WRITES, as `(register, upvalue index)` pairs (the register is the
    /// cell's `locals` slot). The cell's value lives in the register for the
    /// whole frameless call — nothing else can run mid-kernel — and is
    /// flushed back as `Value::Number` on every completion (return AND the
    /// interrupt unwind), so the cell holds exactly what the generic
    /// write-through path would leave. A conditionally-skipped store flushes
    /// the entry snapshot back: same value, unobservable (plain cells, no
    /// setters). Only `Number` stores translate — a boolean/undefined store
    /// would change the cell's type vs. the generic path and declines.
    /// Non-empty `uv_writes` declines the recursion tier (its entry
    /// resolution assumes cells are activation constants), the prepared
    /// callback paths, and the loop-kernel pinned-callee guard — those run
    /// many calls per guard and snapshot upvalues once. Always empty for
    /// loop kernels.
    pub uv_writes: Box<[(u16, u32)]>,
    /// Whether the code contains a [`KOp::StoreElem`]. A store may CREATE an
    /// element (hole fill / exact append), and the spec's OrdinarySet
    /// consults the prototype chain when the own property is absent — so the
    /// activation entry guard must verify the array bases' chains carry no
    /// reified index entry (`protos_allow_any_index_create`). Read-only
    /// loops skip that walk entirely.
    pub stores_elems: bool,
    /// Whether the code contains a [`KOp::LoadLen`]. A typed-array base
    /// resolves `.length` through a prototype ACCESSOR (unlike a dense
    /// array's own exotic property), so the activation entry guard must
    /// identity-check the canonical getter for any typed-array LoadLen base.
    /// Kernels without a LoadLen skip that scan entirely.
    pub loads_len: bool,
    /// Whether the code contains a [`KOp::ArrayPush`]: the activation entry
    /// must verify the canonical `Array.prototype.push` still backs the
    /// `push` property of the canonical Array prototype.
    pub uses_array_push: bool,
    /// As `uses_array_push`, for [`KOp::ArrayPop`] / `pop`.
    pub uses_array_pop: bool,
    /// The original loop-header op this kernel replaced; executed verbatim
    /// when the guard declines.
    pub fallback: Box<Op>,
}
