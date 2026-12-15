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
//! - A shape encodes ONLY the insertion-ordered key list. Property
//!   attributes/kinds live in the per-object slots, so attribute mutation
//!   never forks the tree and never demotes; only key REMOVAL (which would
//!   shift slot indices) demotes to dictionary mode.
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
    One(PropertyKey, Weak<Shape>),
    /// A branching node (two+ successors seen).
    Many(FxHashMap<PropertyKey, Weak<Shape>>),
}

/// Chain length at and above which key lookup goes through the per-shape
/// [`Shape::index`] table. Below it, walking the parent chain is cheaper
/// than a hash for the 2–5 key objects that dominate real code.
const INDEX_THRESHOLD: usize = 8;

/// Appending an integer-index key once an object already has this many
/// properties demotes to dictionary mode (docs §3.4): the object is being
/// used as a sparse array / number-keyed map, where per-object dictionary
/// storage beats minting a fresh transition chain per object.
const INDEX_KEY_BOUND: usize = 8;

/// One node in the shape tree. Immutable once created (the interior
/// mutability is memoization only); shared via `Rc`.
pub struct Shape {
    /// Parent shape; `None` for the empty root.
    parent: Option<Rc<Shape>>,
    /// The property key this node appends to its parent. For the root this
    /// is an unused sentinel (never compared: lookups stop above the root).
    key: PropertyKey,
    /// Slot index of `key` in the owning object's slot vector (== depth-1).
    slot: u32,
    /// key → child shape for the next appended property; weak — see the
    /// module docs. Inline up to one entry: almost every node sits on a
    /// linear chain with exactly one successor, and the inline slot spares
    /// it a heap-allocated table (realm setup alone builds thousands of
    /// chain nodes).
    transitions: RefCell<Transitions>,
    /// key → slot over the whole chain, built lazily once the chain is long
    /// enough that walking beats hashing no more (see [`INDEX_THRESHOLD`]).
    index: OnceCell<FxIndexMap<PropertyKey, u32>>,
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
    /// Cached for-in key plan: this shape's string keys IN SLOT ORDER, or
    /// `None` when the shape carries an integer-index key (those enumerate
    /// first, ascending, so slot order is not enumeration order). A shape
    /// is immutable, so the list never changes — but ENUMERABILITY lives
    /// per object (attributes never fork the tree), so a user of this plan
    /// must first confirm every slot is an enumerable data property
    /// ([`crate::value::ObjectData::all_own_enumerable`]). Reusing it
    /// spares each `for-in` the chain walk, the per-key `array_index`
    /// digit parse, and the plan allocation.
    forin: OnceCell<Option<Rc<[PropertyKey]>>>,
    /// The largest property count any object has reached THROUGH this shape
    /// (its own count until a longer descendant is seen). A sizing hint for
    /// slot buffers only: objects built key by key by the same code end at
    /// the same count, so the buffer can be sized for it instead of grown by
    /// doubling. Never observable and never serialized.
    reach: std::cell::Cell<u32>,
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
            transitions: RefCell::new(Transitions::None),
            index: OnceCell::new(),
            index_armed: std::cell::Cell::new(false),
            lacks_to_json: OnceCell::new(),
            forin: OnceCell::new(),
            reach: std::cell::Cell::new(0),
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
        self.lookup_full(key).map(|(slot, _)| slot)
    }

    /// Slot and canonical (shape-owned) key for `key`, if present.
    pub fn lookup_full<Q>(&self, key: &Q) -> Option<(u32, &PropertyKey)>
    where
        Q: ?Sized + std::hash::Hash + indexmap::Equivalent<PropertyKey>,
    {
        if self.len() >= INDEX_THRESHOLD && self.index_armed.replace(true) {
            let index = self.index.get_or_init(|| {
                let mut m = FxIndexMap::with_capacity_and_hasher(self.len(), Default::default());
                let mut cur = self;
                while cur.parent.is_some() {
                    m.insert(cur.key.clone(), cur.slot);
                    cur = cur.parent.as_deref().expect("checked");
                }
                m
            });
            return index.get_full(key).map(|(_, k, slot)| (*slot, k));
        }
        let mut cur = self;
        while cur.parent.is_some() {
            if key.equivalent(&cur.key) {
                return Some((cur.slot, &cur.key));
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
    #[expect(
        clippy::mutable_key_type,
        reason = "JsString's interior Cell caches a derived length; Hash/Eq use the immutable bytes"
    )]
    pub fn transition(self: &Rc<Self>, key: PropertyKey) -> Rc<Shape> {
        let mut tr = self.transitions.borrow_mut();
        match &*tr {
            Transitions::None => {}
            Transitions::One(k, w) => {
                if *k == key {
                    if let Some(child) = w.upgrade() {
                        return child;
                    }
                }
            }
            Transitions::Many(m) => {
                if let Some(w) = m.get(&key) {
                    if let Some(child) = w.upgrade() {
                        return child;
                    }
                }
            }
        }
        let child = Rc::new(Shape {
            parent: Some(self.clone()),
            key: key.clone(),
            slot: self.len() as u32,
            transitions: RefCell::new(Transitions::None),
            index: OnceCell::new(),
            index_armed: std::cell::Cell::new(false),
            lacks_to_json: OnceCell::new(),
            forin: OnceCell::new(),
            reach: std::cell::Cell::new(self.len() as u32 + 1),
        });
        let weak = Rc::downgrade(&child);
        match &mut *tr {
            Transitions::None => *tr = Transitions::One(key, weak),
            Transitions::One(k, w) => {
                if *k == key || w.strong_count() == 0 {
                    // Same key (dead child re-minted) or a dead sibling:
                    // reuse the inline slot.
                    *tr = Transitions::One(key, weak);
                } else {
                    let mut m = FxHashMap::default();
                    m.insert(k.clone(), w.clone());
                    m.insert(key, weak);
                    *tr = Transitions::Many(m);
                }
            }
            Transitions::Many(m) => {
                m.insert(key, weak);
            }
        }
        child
    }

    /// `true` when this shape is exactly `parent` + `key` — the O(1) cursor
    /// check of the JSON record-shape cache (parent pointer + key equality,
    /// where interned keys hit the `Rc` fast path).
    #[inline]
    pub fn appends(&self, parent: &Rc<Shape>, key: &PropertyKey) -> bool {
        self.parent.as_ref().is_some_and(|p| Rc::ptr_eq(p, parent)) && self.key == *key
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
