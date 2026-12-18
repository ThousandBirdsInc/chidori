//! Object shapes (hidden classes): shared own-property KEY layout.
//!
//! See docs/js-object-shapes-design.md. A [`Shape`] is one node in a
//! transition tree: the root describes "no own properties (yet)" and each
//! child appends exactly one property key to its parent. Every plain object
//! born shaped holds an `Rc<Shape>` (its current node) plus a flat slot
//! vector; N same-shape objects share ONE key table (the chain) instead of
//! owning N `IndexMap`s and N copies of every key string.
//!
//! Invariants (docs §3.2):
//! - A shape encodes the insertion-ordered key list and each key's
//!   attributes (writable / enumerable / configurable). Whether a property
//!   is a data or an accessor property, and its value, live in the
//!   per-object slots. Changing an attribute moves the object to the shape
//!   with that attribute changed (same keys, same slots). Removing one of
//!   the last few keys moves it to the shape without that key
//!   ([`Shape::without_slot`]); any other key REMOVAL (which would shift
//!   the slot indices of a long tail) demotes to dictionary mode.
//! - Shapes derive purely from program behavior (keys in insertion order):
//!   no addresses, no RNG, nothing serialized — replay determinism is
//!   untouched. Shape identity (`Rc::ptr_eq`) is a pure cache-verification
//!   signal, exactly like the proto-identity inline caches.
//! - Transitions hold `Weak` children (the child holds its parent
//!   STRONGLY). A parent↔child `Rc` cycle would never be reclaimed by the
//!   reference-counting GC; with weak transition edges, a shape subtree dies
//!   with its last object (or literal-site/IC cache entry), and a later
//!   re-transition simply rebuilds the node.

use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::hash::BuildHasherDefault;
use std::rc::{Rc, Weak};

use crate::fxhash::{FxHasher, FxIndexMap};
use crate::value::PropertyKey;

type FxHashMap<K, V> = HashMap<K, V, BuildHasherDefault<FxHasher>>;

/// A shape node's outgoing transition edges (see [`Shape::transitions`]).
#[derive(Default)]
enum Transitions {
    #[default]
    None,
    /// The common linear-chain case, inline (no table allocation).
    One(PropertyKey, u8, Weak<Shape>),
    /// A branching node (two+ successors seen). The same key can lead to
    /// several children that differ in attributes; almost always one.
    Many(FxHashMap<PropertyKey, Vec<(u8, Weak<Shape>)>>),
}

/// Attribute bits of one property, as a shape records them (see
/// [`Shape::flags_at`]).
pub const ATTR_WRITABLE: u8 = 1;
pub const ATTR_ENUMERABLE: u8 = 2;
pub const ATTR_CONFIGURABLE: u8 = 4;
/// Writable, enumerable, configurable: a property made by assignment.
pub const ATTR_DEFAULT: u8 = 7;

/// Chain length at and above which key lookup goes through the per-shape
/// [`Shape::index`] table. Below it, walking the parent chain is cheaper
/// than a hash for the 2–5 key objects that dominate real code.
const INDEX_THRESHOLD: usize = 8;

/// The per-shape index packs a key's attributes above its slot number.
const INDEX_FLAG_SHIFT: u32 = 24;

/// Appending an integer-index key once an object already has this many
/// properties demotes to dictionary mode (docs §3.4): the object is being
/// used as a sparse array / number-keyed map, where per-object dictionary
/// storage beats minting a fresh transition chain per object.
const INDEX_KEY_BOUND: usize = 8;

/// One node in the shape tree. Immutable once created (the interior
/// mutability is memoization only); shared via `Rc`.
///
/// Layout (`repr(C)`): the fields a lookup walk and a cached property add
/// read come first, next to the reference counts that precede the node in
/// its allocation. An add writes those counts (the object lets go of one
/// shape and takes the next) and reads `reach` of both; a walk reads
/// `parent` and `key` at every level, and `slot` and `flags` where it stops.
/// The memo tables behind them are several cache lines that neither touches.
#[repr(C)]
pub struct Shape {
    /// The largest property count any object has reached THROUGH this shape
    /// (its own count until a longer descendant is seen). A sizing hint for
    /// slot buffers only: objects built key by key by the same code end at
    /// the same count, so the buffer can be sized for it instead of grown by
    /// doubling. Never observable and never serialized.
    reach: std::cell::Cell<u32>,
    /// A number for this shape, from a per-thread counter: what the VM's
    /// hashed caches (the string-key lookup and keyed-add tables, the read
    /// sites' hint tables) mix in instead of the shape's address, so their
    /// hit rates do not move with the allocator's layout. Only a hash input — every entry still
    /// confirms its shape by identity — so two shapes may share one (the
    /// counter wraps) and it is never serialized: a loaded image mints new.
    id: u32,
    /// Slot index of `key` in the owning object's slot vector (== depth-1).
    slot: u32,
    /// Parent shape; `None` for the empty root.
    parent: Option<Rc<Shape>>,
    /// The property key this node appends to its parent. For the root this
    /// is an unused sentinel (never compared: lookups stop above the root).
    key: PropertyKey,
    /// The attributes of `key` (`ATTR_*` bits).
    flags: u8,
    /// Every property of the chain has [`ATTR_DEFAULT`] attributes.
    all_default: bool,
    /// Every property of the chain is enumerable.
    all_enumerable: bool,
    /// Set by the first long-chain lookup on this shape; the index is built
    /// on the SECOND. An object grown key-by-key visits each intermediate
    /// shape exactly once (the pre-insert lookup), so eager building there
    /// is O(n²) index churn for a singleton builder (realm setup measured
    /// it); a shape that is looked up twice is stable enough to pay for.
    index_armed: std::cell::Cell<bool>,
    /// Cached "no key of this shape is `toJSON`" — a shape is immutable, so
    /// the answer never changes. Lets `JSON.stringify` skip the per-node
    /// `toJSON` [[Get]] (a miss on plain objects is unobservable) with two
    /// cell reads per level instead of a chain of key comparisons.
    lacks_to_json: OnceCell<bool>,
    /// Cached [`Shape::has_enumerable_str_key`]: a shape is immutable, so
    /// the answer never changes. Every `for-in` asks it of each prototype
    /// on the receiver's chain, and the walk it replaces visits every node
    /// of that prototype's shape.
    enumerable_str: OnceCell<bool>,
    /// key → slot over the whole chain, built lazily once the chain is long
    /// enough that walking beats hashing no more (see [`INDEX_THRESHOLD`]).
    index: OnceCell<FxIndexMap<PropertyKey, u32>>,
    /// key → child shape for the next appended property; weak — see the
    /// module docs. Inline up to one entry: almost every node sits on a
    /// linear chain with exactly one successor, and the inline slot spares
    /// it a heap-allocated table (realm setup alone builds thousands of
    /// chain nodes).
    transitions: RefCell<Transitions>,
    /// Cached for-in key plan: this shape's string keys IN SLOT ORDER, or
    /// `None` when the shape carries an integer-index key (those enumerate
    /// first, ascending, so slot order is not enumeration order). A shape
    /// is immutable, so the list never changes. The plan lists every key,
    /// so a user must first confirm that all of them are enumerable
    /// ([`crate::value::ObjectData::all_own_enumerable`]). Reusing it
    /// spares each `for-in` the chain walk, the per-key `array_index`
    /// digit parse, and the plan allocation.
    forin: OnceCell<Option<Rc<[PropertyKey]>>>,
    /// The last result of [`Shape::without_slot`]: the slot removed and the
    /// shape that leaves. Held STRONGLY, unlike a transition: objects built
    /// alike that later drop the same key pass through the result one at a
    /// time, and it would otherwise be minted (and its key index built)
    /// again for each. No cycle can form — the result has one key fewer, and
    /// a shape's ancestors only ever have fewer still.
    without: RefCell<Option<(u32, Rc<Shape>)>>,
}

impl std::fmt::Debug for Shape {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.keys_in_order()).finish()
    }
}

thread_local! {
    /// The root every object on this thread is born under. One tree per
    /// thread (not per realm) so objects created without a realm at hand —
    /// built-in prototypes and constructors, functions, arrays — are shaped
    /// too, and the inline caches can verify a prototype chain by shape
    /// identity alone. A shape is only ever a key list, so sharing the tree
    /// between realms shares nothing observable.
    static THREAD_ROOT: Rc<Shape> = Shape::new_root();

    /// The next [`Shape::id`] on this thread.
    static NEXT_ID: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// A fresh [`Shape::id`].
#[inline]
fn next_id() -> u32 {
    NEXT_ID.with(|n| {
        let id = n.get();
        n.set(id.wrapping_add(1));
        id
    })
}

/// Objects wider than this are stored in dictionary mode: a transition
/// chain per key stops paying for itself (the global object, large
/// namespace tables).
const MAX_SHAPED_KEYS: usize = 128;

impl Shape {
    /// This thread's shared root shape (see [`THREAD_ROOT`]).
    pub fn thread_root() -> Rc<Shape> {
        THREAD_ROOT.with(Rc::clone)
    }

    /// A fresh, private root (tests and tools; the engine uses
    /// [`Shape::thread_root`]).
    pub fn new_root() -> Rc<Shape> {
        Rc::new(Shape {
            parent: None,
            key: PropertyKey::Str(crate::value::JsString::new("")),
            slot: 0,
            flags: ATTR_DEFAULT,
            all_default: true,
            all_enumerable: true,
            transitions: RefCell::new(Transitions::None),
            index: OnceCell::new(),
            index_armed: std::cell::Cell::new(false),
            lacks_to_json: OnceCell::new(),
            enumerable_str: OnceCell::new(),
            forin: OnceCell::new(),
            without: RefCell::new(None),
            reach: std::cell::Cell::new(0),
            id: next_id(),
        })
    }

    /// Record that an object moved from `self` to its child `to`, and return
    /// the property count objects taking that step are known to reach.
    #[inline]
    pub fn note_step(&self, to: &Shape) -> usize {
        let r = to.reach.get();
        if self.reach.get() < r {
            self.reach.set(r);
        }
        r as usize
    }

    /// This shape's hash number (see the field).
    #[inline(always)]
    pub(crate) fn id(&self) -> u32 {
        self.id
    }

    /// Number of properties an object of this shape has (== its slot count).
    #[inline]
    pub fn len(&self) -> usize {
        if self.parent.is_none() {
            0
        } else {
            self.slot as usize + 1
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.parent.is_none()
    }

    /// Slot of `key`, if present in this shape.
    #[inline]
    pub fn lookup<Q>(&self, key: &Q) -> Option<u32>
    where
        Q: ?Sized + std::hash::Hash + indexmap::Equivalent<PropertyKey>,
    {
        self.find(key).map(|(slot, _, _)| slot)
    }

    /// Slot and canonical (shape-owned) key for `key`, if present.
    #[inline]
    pub fn lookup_full<Q>(&self, key: &Q) -> Option<(u32, &PropertyKey)>
    where
        Q: ?Sized + std::hash::Hash + indexmap::Equivalent<PropertyKey>,
    {
        self.find(key).map(|(slot, k, _)| (slot, k))
    }

    /// Slot, canonical (shape-owned) key and attributes for `key`, if
    /// present.
    pub fn find<Q>(&self, key: &Q) -> Option<(u32, &PropertyKey, u8)>
    where
        Q: ?Sized + std::hash::Hash + indexmap::Equivalent<PropertyKey>,
    {
        if self.len() >= INDEX_THRESHOLD && self.index_armed.replace(true) {
            let index = self.index.get_or_init(|| {
                let mut m = FxIndexMap::with_capacity_and_hasher(self.len(), Default::default());
                let mut cur = self;
                while cur.parent.is_some() {
                    m.insert(
                        cur.key.clone(),
                        cur.slot | (cur.flags as u32) << INDEX_FLAG_SHIFT,
                    );
                    cur = cur.parent.as_deref().expect("checked");
                }
                m
            });
            return index.get_full(key).map(|(_, k, packed)| {
                (
                    *packed & ((1 << INDEX_FLAG_SHIFT) - 1),
                    k,
                    (*packed >> INDEX_FLAG_SHIFT) as u8,
                )
            });
        }
        let mut cur = self;
        while cur.parent.is_some() {
            if key.equivalent(&cur.key) {
                return Some((cur.slot, &cur.key, cur.flags));
            }
            cur = cur.parent.as_deref().expect("checked");
        }
        None
    }

    /// Whether NO key of this shape is `"toJSON"` (cached; see the field
    /// doc). The first call per shape pays one ordinary lookup.
    pub fn lacks_to_json(&self) -> bool {
        *self
            .lacks_to_json
            .get_or_init(|| self.lookup(&PropertyKey::str("toJSON")).is_none())
    }

    /// This shape's for-in key plan — its string keys in slot order, so
    /// `plan[i]` is the key at slot `i` — or `None` when an integer-index
    /// key makes slot order differ from enumeration order. See the field
    /// doc for the enumerability check every caller still owes.
    pub fn forin_plan(&self) -> Option<&Rc<[PropertyKey]>> {
        self.forin
            .get_or_init(|| {
                let mut keys: Vec<PropertyKey> = Vec::with_capacity(self.len());
                let mut cur = self;
                while cur.parent.is_some() {
                    // An index key (or a symbol) takes the generic walk.
                    match &cur.key {
                        PropertyKey::Str(_) if cur.key.array_index().is_none() => {}
                        _ => return None,
                    }
                    keys.push(cur.key.clone());
                    cur = cur.parent.as_deref().expect("checked");
                }
                keys.reverse();
                Some(keys.into())
            })
            .as_ref()
    }

    /// The key stored at slot `i`, if in range. O(len - i) parent hops —
    /// callers indexing hot (the pre-Phase-3 IC verification) sit on 2–5 key
    /// objects where this is a couple of pointer chases.
    pub fn key_at(&self, i: u32) -> Option<&PropertyKey> {
        let len = self.len() as u32;
        if i >= len {
            return None;
        }
        let mut cur = self;
        for _ in 0..(len - 1 - i) {
            cur = cur.parent.as_deref().expect("depth checked");
        }
        Some(&cur.key)
    }

    /// The attributes of the key at slot `i` (`ATTR_*` bits). One load for a
    /// chain of all-default properties, otherwise a walk as in
    /// [`Shape::key_at`]. `i` must be in range.
    #[inline]
    pub fn flags_at(&self, i: u32) -> u8 {
        if self.all_default {
            return ATTR_DEFAULT;
        }
        self.flags_at_walk(i)
    }

    fn flags_at_walk(&self, i: u32) -> u8 {
        let mut cur = self;
        while cur.slot > i {
            match cur.parent.as_deref() {
                Some(p) => cur = p,
                None => break,
            }
        }
        cur.flags
    }

    /// The attributes of this shape's last key.
    #[inline]
    pub fn last_flags(&self) -> u8 {
        self.flags
    }

    /// Whether every property has default attributes.
    #[inline]
    pub fn all_default(&self) -> bool {
        self.all_default
    }

    /// Whether every property is enumerable.
    #[inline]
    pub fn all_enumerable(&self) -> bool {
        self.all_enumerable
    }

    /// Whether some property is enumerable and string-keyed (cached; the
    /// first call per shape walks the chain).
    pub fn has_enumerable_str_key(&self) -> bool {
        *self
            .enumerable_str
            .get_or_init(|| self.has_enumerable_str_key_walk())
    }

    fn has_enumerable_str_key_walk(&self) -> bool {
        let mut cur = self;
        while cur.parent.is_some() {
            if cur.flags & ATTR_ENUMERABLE != 0 && matches!(cur.key, PropertyKey::Str(_)) {
                return true;
            }
            cur = cur.parent.as_deref().expect("checked");
        }
        false
    }

    /// The shape with the same keys in the same order whose key at `slot`
    /// has attributes `flags` instead: the path is re-walked from the
    /// ancestor below `slot`. Attribute changes are rare next to reads, and
    /// the result is memoized in the transition tables like any other step.
    pub fn with_flags_at(self: &Rc<Self>, slot: u32, flags: u8) -> Rc<Shape> {
        let mut tail: Vec<(&PropertyKey, u8)> = Vec::new();
        let mut cur: &Rc<Shape> = self;
        while cur.parent.is_some() && cur.slot >= slot {
            tail.push((&cur.key, if cur.slot == slot { flags } else { cur.flags }));
            cur = cur.parent.as_ref().expect("checked");
        }
        let mut out = cur.clone();
        for (k, f) in tail.into_iter().rev() {
            out = out.transition_with(k.clone(), f);
        }
        out
    }

    /// The shape with the key at `slot` (in range) removed and every later
    /// key one slot down, in the same order with the same attributes: the
    /// keys after `slot` are re-appended to the shape before it. Each step
    /// is memoized like any other transition, and the result is remembered
    /// here, so objects that drop the same key from the same layout share
    /// it.
    pub fn without_slot(self: &Rc<Self>, slot: u32) -> Rc<Shape> {
        if let Some((s, shape)) = &*self.without.borrow() {
            if *s == slot {
                return shape.clone();
            }
        }
        let out = self.without_slot_walk(slot);
        *self.without.borrow_mut() = Some((slot, out.clone()));
        out
    }

    fn without_slot_walk(self: &Rc<Self>, slot: u32) -> Rc<Shape> {
        let mut tail: Vec<(&PropertyKey, u8)> = Vec::new();
        let mut cur: &Rc<Shape> = self;
        while cur.slot > slot {
            tail.push((&cur.key, cur.flags));
            match &cur.parent {
                Some(p) => cur = p,
                None => break,
            }
        }
        let mut out = match &cur.parent {
            Some(p) => p.clone(),
            None => return self.clone(),
        };
        for (k, f) in tail.into_iter().rev() {
            out = out.transition_with(k.clone(), f);
        }
        out
    }

    /// The key stored at slot `i` and its attributes, if in range (one walk,
    /// as [`Shape::key_at`]).
    pub fn entry_at(&self, i: u32) -> Option<(&PropertyKey, u8)> {
        let len = self.len() as u32;
        if i >= len {
            return None;
        }
        let mut cur = self;
        for _ in 0..(len - 1 - i) {
            cur = cur.parent.as_deref().expect("depth checked");
        }
        Some((&cur.key, cur.flags))
    }

    /// All keys with their attributes, insertion order (slot order).
    pub fn entries_in_order(&self) -> Vec<(&PropertyKey, u8)> {
        let mut keys = Vec::with_capacity(self.len());
        let mut cur = self;
        while cur.parent.is_some() {
            keys.push((&cur.key, cur.flags));
            cur = cur.parent.as_deref().expect("checked");
        }
        keys.reverse();
        keys
    }

    /// All keys, insertion order (slot order).
    pub fn keys_in_order(&self) -> Vec<&PropertyKey> {
        let mut keys = Vec::with_capacity(self.len());
        let mut cur = self;
        while cur.parent.is_some() {
            keys.push(&cur.key);
            cur = cur.parent.as_deref().expect("checked");
        }
        keys.reverse();
        keys
    }

    /// The root of this shape's tree (for resetting an emptied object).
    pub fn root(self: &Rc<Self>) -> Rc<Shape> {
        let mut cur = self.clone();
        while let Some(p) = &cur.parent {
            let p = p.clone();
            cur = p;
        }
        cur
    }

    /// The child shape appending `key`, memoized in the transition table.
    // `PropertyKey` trips clippy's `mutable_key_type` via `JsString`'s
    // interior length cache — a memoized DERIVED value; `Hash`/`Eq` read
    // only the string bytes, so the key is stable (the engine's property
    // maps use the same key type; the lint cannot see through `IndexMap`).
    #[inline]
    pub fn transition(self: &Rc<Self>, key: PropertyKey) -> Rc<Shape> {
        self.transition_with(key, ATTR_DEFAULT)
    }

    /// As [`Shape::transition`], for a key with attributes `flags`.
    #[expect(
        clippy::mutable_key_type,
        reason = "JsString's interior Cell caches a derived length; Hash/Eq use the immutable bytes"
    )]
    pub fn transition_with(self: &Rc<Self>, key: PropertyKey, flags: u8) -> Rc<Shape> {
        let mut tr = self.transitions.borrow_mut();
        match &*tr {
            Transitions::None => {}
            Transitions::One(k, f, w) => {
                if *f == flags && *k == key {
                    if let Some(child) = w.upgrade() {
                        return child;
                    }
                }
            }
            Transitions::Many(m) => {
                if let Some(ws) = m.get(&key) {
                    if let Some(child) = ws
                        .iter()
                        .find(|(f, _)| *f == flags)
                        .and_then(|(_, w)| w.upgrade())
                    {
                        return child;
                    }
                }
            }
        }
        let child = Rc::new(Shape {
            parent: Some(self.clone()),
            key: key.clone(),
            slot: self.len() as u32,
            flags,
            all_default: self.all_default && flags == ATTR_DEFAULT,
            all_enumerable: self.all_enumerable && flags & ATTR_ENUMERABLE != 0,
            transitions: RefCell::new(Transitions::None),
            index: OnceCell::new(),
            index_armed: std::cell::Cell::new(false),
            lacks_to_json: OnceCell::new(),
            enumerable_str: OnceCell::new(),
            forin: OnceCell::new(),
            without: RefCell::new(None),
            reach: std::cell::Cell::new(self.len() as u32 + 1),
            id: next_id(),
        });
        let weak = Rc::downgrade(&child);
        match &mut *tr {
            Transitions::None => *tr = Transitions::One(key, flags, weak),
            Transitions::One(k, f, w) => {
                if (*k == key && *f == flags) || w.strong_count() == 0 {
                    // Same step (dead child re-minted) or a dead sibling:
                    // reuse the inline slot.
                    *tr = Transitions::One(key, flags, weak);
                } else {
                    let mut m: FxHashMap<PropertyKey, Vec<(u8, Weak<Shape>)>> =
                        FxHashMap::default();
                    m.entry(k.clone()).or_default().push((*f, w.clone()));
                    m.entry(key).or_default().push((flags, weak));
                    *tr = Transitions::Many(m);
                }
            }
            Transitions::Many(m) => {
                let ws = m.entry(key).or_default();
                ws.retain(|(f, w)| *f != flags && w.strong_count() > 0);
                ws.push((flags, weak));
            }
        }
        child
    }

    /// `true` when this shape is exactly `parent` + `key` — the O(1) cursor
    /// check of the JSON record-shape cache (parent pointer + key equality,
    /// where interned keys hit the `Rc` fast path).
    #[inline]
    pub fn appends(&self, parent: &Rc<Shape>, key: &PropertyKey) -> bool {
        self.flags == ATTR_DEFAULT
            && self.parent.as_ref().is_some_and(|p| Rc::ptr_eq(p, parent))
            && self.key == *key
    }

    /// The chain from the first appended key down to this shape (root
    /// excluded), i.e. `path[i]` has `i + 1` properties.
    pub fn path_from_root(self: &Rc<Self>) -> Vec<Rc<Shape>> {
        let mut path = Vec::with_capacity(self.len());
        let mut cur = self.clone();
        while cur.parent.is_some() {
            path.push(cur.clone());
            let p = cur.parent.clone().expect("checked");
            cur = p;
        }
        path.reverse();
        path
    }

    /// Whether appending `key` to a shaped object with `len` properties
    /// keeps it shaped (docs §3.4: integer-index spam past a small bound is
    /// an object used as a sparse array — dictionary mode fits better).
    #[inline]
    pub fn can_append(key: &PropertyKey, len: usize) -> bool {
        len < MAX_SHAPED_KEYS && (len < INDEX_KEY_BOUND || key.array_index().is_none())
    }
}
