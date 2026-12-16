//! Polymorphic inline caches: prototype-chain reads and property-adding
//! writes.
//!
//! The monomorphic fields of [`IcEntry`] answer "the receiver's own data
//! property at a known slot". Everything else a property site commonly does
//! is cached here, as a short list of entries per site ([`IcExt`]):
//!
//! - a property found any number of levels up the prototype chain (methods
//!   on instances that have own fields, inherited methods two classes up);
//! - a getter anywhere on that chain;
//! - a key that is absent from the whole chain (`props.key`, `x.then`);
//! - receivers that are not plain objects: functions and constructors
//!   (`Object.keys`, `React.createElement`), arrays, and primitives, whose
//!   lookup starts at the wrapper prototype (`str.replace`, `n.toFixed`);
//! - further receiver shapes at a site that sees more than one;
//! - writes that ADD a property (`this.x = …` in a constructor), as a cached
//!   shape transition.
//!
//! A cached outcome is a fact about KEY LAYOUT only: "walking the chain from
//! the receiver, these levels do not hold the key and this one holds it at
//! slot N". Each level is pinned either by shape identity (a shape is an
//! exact key list, so any object of that shape will do) or, for
//! dictionary-mode objects such as built-in prototypes, by object identity
//! plus the dictionary epoch (`value::dict_epoch`), which moves whenever a
//! watched dictionary object gains or loses a key. A hit re-walks the live
//! chain checking each level, then reads the property's CURRENT kind and
//! value, so value updates, attribute changes and prototype swaps can never
//! produce a stale answer — only a miss, which falls back to the ordinary
//! lookup. Keys with exotic own behavior on some object kind (`length`,
//! array indices, canonical numeric strings) are never cached here, and
//! neither is any chain that passes through a Proxy or a module namespace.

use std::rc::Rc;

use crate::bytecode::{
    ChainIc, ChainLevel, ChainRest, IcEntry, IcExt, ProtoLevels, SetIc, SetIcKind, IC_MAX_DEPTH,
    IC_MAX_FILLS, IC_WAYS, NO_DICT_EPOCH,
};
use crate::value::{
    dict_epoch, Internal, JsObject, JsString, ObjectData, PropertyKey, PropertyKind, Value,
};
use crate::vm::Vm;

/// Outcome of consulting a site's read entries.
pub(crate) enum ChainHit {
    Value(Value),
    /// An accessor: call this getter with the original receiver. Returned
    /// rather than called so no cache borrow spans the (re-entrant) call.
    Getter(Value),
    Miss,
}

/// [`plain_name`] for a key held as a `JsString`: decided from the first byte
/// for the common identifier-like key, without validating it as UTF-8.
#[inline]
fn plain_key(name: &JsString) -> bool {
    if name.is_str("length") {
        return false;
    }
    match name.wtf8_bytes().first() {
        Some(c) if c.is_ascii_digit() || matches!(*c, b'-' | b'I' | b'N') => {
            plain_name(name.as_str())
        }
        _ => true,
    }
}

/// Whether `name` has only ordinary own-property behavior on every object
/// kind (so a chain walk may treat every non-Proxy level as a plain map).
#[inline]
fn plain_name(name: &str) -> bool {
    name != "length"
        && crate::value::canonical_index(name).is_none()
        && !crate::vm::is_canonical_numeric(name)
}

#[inline]
fn exotic_lookup(b: &ObjectData) -> bool {
    matches!(
        b.internal,
        Internal::Proxy(_) | Internal::ModuleNamespace(_)
    )
}

#[inline]
fn level_ok(level: &ChainLevel, obj: &JsObject, b: &ObjectData) -> bool {
    match level {
        ChainLevel::Shape(s) => {
            b.own_shape().is_some_and(|c| Rc::ptr_eq(c, s)) && !exotic_lookup(b)
        }
        ChainLevel::Dict(w) => w.ptr_eq(obj) && b.own_shape().is_none(),
    }
}

#[inline]
fn same_level(a: &ChainLevel, b: &ChainLevel) -> bool {
    match (a, b) {
        (ChainLevel::Shape(x), ChainLevel::Shape(y)) => Rc::ptr_eq(x, y),
        (ChainLevel::Dict(x), ChainLevel::Dict(y)) => x.ptr_eq(y),
        _ => false,
    }
}

#[inline]
fn read_slot(b: &ObjectData, slot: u32) -> ChainHit {
    if slot == ChainIc::ABSENT {
        // The cached chain ended here; it still must.
        return if b.proto.is_none() {
            ChainHit::Value(Value::Undefined)
        } else {
            ChainHit::Miss
        };
    }
    match b.own_kind_at(slot as usize) {
        Some(PropertyKind::Data { value, .. }) => ChainHit::Value(value.clone()),
        Some(PropertyKind::Accessor(acc)) => match acc.get {
            Some(g) => ChainHit::Getter(Value::Object(g)),
            None => ChainHit::Value(Value::Undefined),
        },
        None => ChainHit::Miss,
    }
}

/// Consult the read entries for a lookup starting at `start`.
///
/// The entries are searched in order, and one that answers moves a place
/// toward the front: a site that sees many receiver shapes (a field read on
/// every kind of tree node, say) still sees a few of them most of the time,
/// and those end up being the first ones compared.
#[inline]
pub(crate) fn chain_lookup(start: &JsObject, ext: &mut IcExt) -> ChainHit {
    let Some(first) = &ext.chain0 else {
        return ChainHit::Miss;
    };
    // The receiver is borrowed once; most entries are rejected by the
    // pointer compare on their first level.
    let sb = start.borrow();
    let epoch = dict_epoch();
    match entry_lookup(first, start, &sb, epoch) {
        ChainHit::Miss => {}
        hit => return hit,
    }
    later_entries(start, &sb, ext, epoch)
}

/// [`chain_lookup`] over the entries after the first.
#[inline]
fn later_entries(start: &JsObject, sb: &ObjectData, ext: &mut IcExt, epoch: u64) -> ChainHit {
    for (i, e) in ext.chain.iter().enumerate() {
        match entry_lookup(e, start, sb, epoch) {
            ChainHit::Miss => {}
            hit => {
                match i.checked_sub(1) {
                    Some(prev) => ext.chain.swap(prev, i),
                    None => {
                        if let Some(first) = &mut ext.chain0 {
                            std::mem::swap(first, &mut ext.chain[0]);
                        }
                    }
                }
                return hit;
            }
        }
    }
    ChainHit::Miss
}

/// [`chain_lookup`] for a register-tier read of object `o`, when the answer
/// is a plain value. `None` decides nothing — no entry answers, or one does
/// with a getter to call — and the caller takes [`Vm::ic_get_prop`].
///
/// The first entry is checked in place for the forms it nearly always has at
/// a site that settled on these entries: a value on the receiver itself (a
/// further receiver shape), or one level up (a method read off the prototype
/// of instances that have own fields), or the key's recorded absence from a
/// chain that short. The checks are [`entry_lookup`]'s.
#[inline(never)]
pub(crate) fn first_entry_value(o: &JsObject, ic: &IcEntry) -> Option<Value> {
    let mut ext = ic.ext_reorder()?;
    let b = o.borrow();
    {
        let e = ext.chain0.as_ref()?;
        if level_ok(&e.first, o, &b) && !(e.has_dict && e.epoch != dict_epoch()) {
            match &e.rest {
                ChainRest::None => return slot_value(&b, e.slot),
                ChainRest::One(level) => {
                    if let Some(p) = b.proto {
                        let pb = p.borrow();
                        if level_ok(level, &p, &pb) {
                            return slot_value(&pb, e.slot);
                        }
                    }
                }
                ChainRest::Many(_) => match entry_lookup(e, o, &b, dict_epoch()) {
                    ChainHit::Miss => {}
                    hit => return hit_value(hit),
                },
            }
        }
    }
    if ext.chain.is_empty() {
        return None;
    }
    later_entry_value(o, &b, &mut ext)
}

/// The entries after the first, for [`first_entry_value`].
#[inline(never)]
fn later_entry_value(o: &JsObject, b: &ObjectData, ext: &mut IcExt) -> Option<Value> {
    hit_value(later_entries(o, b, ext, dict_epoch()))
}

#[inline(always)]
fn hit_value(hit: ChainHit) -> Option<Value> {
    match hit {
        ChainHit::Value(v) => Some(v),
        ChainHit::Getter(_) | ChainHit::Miss => None,
    }
}

/// [`read_slot`] for [`first_entry_value`]: the data value at `slot` of the
/// last level, or `undefined` for a recorded absence.
#[inline(always)]
fn slot_value(b: &ObjectData, slot: u32) -> Option<Value> {
    if slot == ChainIc::ABSENT {
        return b.proto.is_none().then_some(Value::Undefined);
    }
    match b.own_kind_at(slot as usize)? {
        PropertyKind::Data { value, .. } => Some(value.clone()),
        PropertyKind::Accessor(_) => None,
    }
}

/// Whether entry `e` answers a lookup starting at `start` (borrowed as
/// `sb`), and with what.
#[inline(always)]
fn entry_lookup(e: &ChainIc, start: &JsObject, sb: &ObjectData, epoch: u64) -> ChainHit {
    if !level_ok(&e.first, start, sb) {
        return ChainHit::Miss;
    }
    if e.has_dict && e.epoch != epoch {
        return ChainHit::Miss;
    }
    let rest = e.rest.as_slice();
    if rest.is_empty() {
        return read_slot(sb, e.slot);
    }
    let Some(mut cur) = sb.proto else {
        return ChainHit::Miss;
    };
    let last = rest.len() - 1;
    for (i, level) in rest.iter().enumerate() {
        let b = cur.borrow();
        if !level_ok(level, &cur, &b) {
            return ChainHit::Miss;
        }
        if i == last {
            return read_slot(&b, e.slot);
        }
        let Some(next) = b.proto else {
            return ChainHit::Miss;
        };
        drop(b);
        cur = next;
    }
    ChainHit::Miss
}

/// Whether the live chain starting at `first` is exactly `levels` and then
/// ends — the "key is absent from every prototype" half of an add entry.
#[inline]
fn protos_match<'a>(
    first: Option<&JsObject>,
    levels: impl Iterator<Item = &'a ChainLevel>,
) -> bool {
    let mut cur = first.cloned();
    for level in levels {
        let Some(c) = cur else { return false };
        let next = {
            let b = c.borrow();
            if !level_ok(level, &c, &b) {
                return false;
            }
            b.proto
        };
        cur = next;
    }
    cur.is_none()
}

/// [`protos_match`] for the inline form of an add entry's levels (`None`
/// only after every `Some`), written out level by level: it runs on every
/// cached property add.
#[inline(always)]
fn protos_match_few(
    first: Option<&JsObject>,
    l0: &Option<ChainLevel>,
    l1: &Option<ChainLevel>,
) -> bool {
    let Some(l0) = l0 else {
        return first.is_none();
    };
    let Some(p0) = first else {
        return false;
    };
    let second = {
        let b = p0.borrow();
        if !level_ok(l0, p0, &b) {
            return false;
        }
        b.proto
    };
    let Some(l1) = l1 else {
        return second.is_none();
    };
    let Some(p1) = second else {
        return false;
    };
    let b = p1.borrow();
    level_ok(l1, &p1, &b) && b.proto.is_none()
}

/// Whether write entry `e` applies to a receiver at `shape` whose prototype
/// is `proto`.
#[inline(always)]
fn set_entry_ok(e: &SetIc, shape: &Rc<crate::shape::Shape>, proto: Option<&JsObject>) -> bool {
    if !Rc::ptr_eq(&e.from, shape) {
        return false;
    }
    match &e.kind {
        SetIcKind::Own(_) => true,
        SetIcKind::Add { epoch, protos, .. } => {
            (*epoch == NO_DICT_EPOCH || *epoch == dict_epoch())
                && match protos {
                    ProtoLevels::Few([l0, l1]) => protos_match_few(proto, l0, l1),
                    ProtoLevels::Many(l) => protos_match(proto, l.iter()),
                }
        }
    }
}

/// Consult the write entries for a plain-object receiver (already mutably
/// borrowed as `b`). `true` means the write was performed.
#[inline]
pub(crate) fn set_lookup(b: &mut ObjectData, ext: &IcExt, value: &Value) -> bool {
    let Some(first) = &ext.set0 else {
        return false;
    };
    let Some(shape) = b.own_shape() else {
        return false;
    };
    // Entries that share `from` differ in the prototype chain they were
    // recorded against (one constructor body run for several classes).
    let proto = b.proto;
    let e = if set_entry_ok(first, shape, proto.as_ref()) {
        first
    } else {
        match ext
            .sets
            .iter()
            .find(|e| set_entry_ok(e, shape, proto.as_ref()))
        {
            Some(e) => e,
            None => return false,
        }
    };
    match &e.kind {
        SetIcKind::Own(slot) => {
            // The entry was recorded for a writable data property, and
            // `from` (the object's shape) fixes the attributes.
            if let Some(PropertyKind::Data { value: cell }) =
                b.own_shaped_kind_at_mut(*slot as usize)
            {
                *cell = value.clone();
                return true;
            }
            false
        }
        SetIcKind::Add { to, .. } => {
            b.extensible && b.own_append_cached(&e.from, to, value.clone()).is_ok()
        }
    }
}

/// A cached property-ADDING write through a computed string key
/// (`props[name] = value`, the copy loop of an object spread or of an
/// element factory): assigning `key` to a plain object at shape `from`
/// appends it, moving the object to `to`, as long as the prototype chain is
/// still `protos` (none of which holds the key). The per-site caches cannot
/// hold this — one site sees many keys — so these live in one table per VM,
/// indexed by shape and key ([`Vm::keyed_add`]).
pub(crate) struct KeyedAdd {
    from: Rc<crate::shape::Shape>,
    key: JsString,
    to: Rc<crate::shape::Shape>,
    protos: Box<[ChainLevel]>,
    epoch: u64,
    has_dict: bool,
}

/// Entries in the keyed-add table (a power of two).
const KEYED_ADDS: usize = 256;

/// The table index for a write of `key` to an object at `shape`: the shape's
/// address mixed with the key's length and its first and last bytes — cheap,
/// and equal for equal keys however they are stored.
#[inline]
fn keyed_add_index(shape: &Rc<crate::shape::Shape>, key: &JsString) -> usize {
    let bytes = key.wtf8_bytes();
    let n = bytes.len();
    let mut h = n as u64;
    if let (Some(head), Some(tail)) = (bytes.first_chunk::<8>(), bytes.last_chunk::<8>()) {
        h ^= u64::from_le_bytes(*head).rotate_left(7) ^ u64::from_le_bytes(*tail);
    } else {
        for &c in bytes {
            h = (h << 8) | c as u64;
        }
    }
    h ^= (Rc::as_ptr(shape) as usize as u64) >> 4;
    (h.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56) as usize & (KEYED_ADDS - 1)
}

fn same_levels(a: &[ChainLevel], b: &[ChainLevel]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| same_level(x, y))
}

/// Run `f` on the site's extension if it may still take new entries.
fn with_fillable(ic: &IcEntry, f: impl FnOnce(&mut IcExt)) {
    let mut ext = ic.ext_mut();
    if ext.fills >= IC_MAX_FILLS {
        return;
    }
    ext.fills += 1;
    if ext.fills == IC_MAX_FILLS {
        // Megamorphic: stop paying for entries that keep missing.
        ext.chain0 = None;
        ext.chain = Vec::new();
        ext.set0 = None;
        ext.sets = Vec::new();
        return;
    }
    f(&mut ext);
}

fn fillable(ic: &IcEntry) -> bool {
    ic.ext().is_none_or(|e| e.fills < IC_MAX_FILLS)
}

fn push_chain(ic: &IcEntry, entry: ChainIc) {
    with_fillable(ic, |ext| {
        let same = |o: &ChainIc| {
            same_level(&o.first, &entry.first)
                && same_levels(o.rest.as_slice(), entry.rest.as_slice())
        };
        if let Some(old) = ext
            .chain0
            .iter_mut()
            .chain(ext.chain.iter_mut())
            .find(|o| same(o))
        {
            *old = entry;
        } else if ext.chain0.is_none() {
            ext.chain0 = Some(entry);
        } else if ext.chain.len() + 1 < IC_WAYS {
            ext.chain.push(entry);
        } else if let Some(last) = ext.chain.last_mut() {
            // Full: hits move entries toward the front, so the last one is
            // the one that has gone longest without answering.
            *last = entry;
        }
    });
}

fn push_set(ic: &IcEntry, entry: SetIc) {
    with_fillable(ic, |ext| {
        let same = |o: &SetIc| {
            Rc::ptr_eq(&o.from, &entry.from)
                && match (&o.kind, &entry.kind) {
                    (SetIcKind::Add { protos: a, .. }, SetIcKind::Add { protos: b, .. }) => {
                        let (a, b) = (a.to_vec(), b.to_vec());
                        a.len() == b.len() && a.iter().zip(&b).all(|(x, y)| same_level(x, y))
                    }
                    _ => true,
                }
        };
        if let Some(old) = ext
            .set0
            .iter_mut()
            .chain(ext.sets.iter_mut())
            .find(|o| same(o))
        {
            *old = entry;
        } else if ext.set0.is_none() {
            ext.set0 = Some(entry);
        } else if ext.sets.len() + 1 < IC_WAYS {
            ext.sets.push(entry);
        } else {
            // Full: replace the entries in turn, the inline one included.
            let v = ext.victim as usize % IC_WAYS;
            ext.victim = ext.victim.wrapping_add(1);
            match v.checked_sub(1) {
                Some(i) => ext.sets[i] = entry,
                None => ext.set0 = Some(entry),
            }
        }
    });
}

/// Record `obj` as a chain level. Dictionary objects are collected in
/// `dicts` to be watched once the walk holds no borrow.
fn record_level(
    obj: &JsObject,
    b: &ObjectData,
    levels: &mut Vec<ChainLevel>,
    dicts: &mut Vec<JsObject>,
) {
    match b.own_shape() {
        Some(s) => levels.push(ChainLevel::Shape(s.clone())),
        None => {
            levels.push(ChainLevel::Dict(*obj));
            dicts.push(*obj);
        }
    }
}

impl Vm {
    /// The object a named lookup on `base` starts at: the object itself, or
    /// a primitive's wrapper prototype. `None` for values with no properties
    /// (the caller's ordinary path raises the TypeError).
    #[inline]
    pub(crate) fn lookup_start(&self, base: &Value) -> Option<JsObject> {
        Some(match base {
            Value::Object(o) => *o,
            Value::String(_) => self.realm.string_proto,
            Value::Number(_) => self.realm.number_proto,
            Value::Bool(_) => self.realm.boolean_proto,
            _ => return None,
        })
    }

    /// Read-miss path: perform the lookup for `name` starting at `start`,
    /// and cache its layout when it is cacheable.
    #[cold]
    #[inline(never)]
    pub(crate) fn chain_get_fill(
        &mut self,
        start: &JsObject,
        receiver: &Value,
        name: &JsString,
        ic: &IcEntry,
    ) -> Result<Value, Value> {
        let key = PropertyKey::Str(name.clone());
        if !plain_key(name) || !fillable(ic) {
            return self.get_prop(receiver, &key);
        }
        let mut levels = Vec::new();
        let mut dicts = Vec::new();
        let mut cur = *start;
        let (slot, hit) = loop {
            let next = {
                let b = cur.borrow();
                if exotic_lookup(&b) || levels.len() >= IC_MAX_DEPTH {
                    drop(b);
                    return self.get_prop(receiver, &key);
                }
                // A dictionary-mode RECEIVER is an object being used as a map
                // (it was demoted by a delete or by index keys): watching it
                // would move the epoch on every insert and evict every
                // entry that leans on a dictionary prototype.
                // A primitive's lookup starts at its wrapper prototype, which
                // is a built-in dictionary like any other chain level.
                if levels.is_empty()
                    && b.own_shape().is_none()
                    && matches!(receiver, Value::Object(_))
                {
                    drop(b);
                    return self.get_prop(receiver, &key);
                }
                record_level(&cur, &b, &mut levels, &mut dicts);
                if let Some((idx, _, prop)) = b.own_get_full(&key) {
                    let hit = match &prop.kind {
                        PropertyKind::Data { value, .. } => ChainHit::Value(value.clone()),
                        PropertyKind::Accessor(acc) => match acc.get {
                            Some(g) => ChainHit::Getter(Value::Object(g)),
                            None => ChainHit::Value(Value::Undefined),
                        },
                    };
                    break (idx as u32, hit);
                }
                match &b.proto {
                    Some(p) => *p,
                    None => break (ChainIc::ABSENT, ChainHit::Value(Value::Undefined)),
                }
            };
            cur = next;
        };
        let has_dict = !dicts.is_empty();
        for d in &dicts {
            d.borrow_mut().watch_for_ic();
        }
        push_chain(ic, ChainIc::new(levels, slot, dict_epoch(), has_dict));
        match hit {
            ChainHit::Value(v) => Ok(v),
            ChainHit::Getter(g) => self.call(g, receiver.clone(), &[]),
            ChainHit::Miss => unreachable!("the walk resolves or returns"),
        }
    }

    /// Remember that plain-object receivers of shape `from` own `name` at
    /// `slot` (a further shape at a site whose monomorphic cache is taken).
    pub(crate) fn set_own_fill(ic: &IcEntry, from: Rc<crate::shape::Shape>, slot: u32) {
        push_set(
            ic,
            SetIc {
                from,
                kind: SetIcKind::Own(slot),
            },
        );
    }

    /// Write-miss path for a property the receiver does not own: perform the
    /// ordinary `[[Set]]`, and when it turned out to be a plain append with
    /// nothing on the prototype chain to consult, cache the transition.
    #[cold]
    #[inline(never)]
    pub(crate) fn set_add_fill(
        &mut self,
        o: &JsObject,
        name: &JsString,
        value: Value,
        strict: bool,
        ic: &IcEntry,
    ) -> Result<(), Value> {
        let key = PropertyKey::Str(name.clone());
        let base = Value::Object(*o);
        let plan = self.set_add_plan(o, &key, Some(ic));
        if strict {
            self.set_prop_strict(&base, &key, value)?;
        } else {
            self.set_prop(&base, &key, value)?;
        }
        if let Some((from, protos, dicts)) = plan {
            let to = match o.borrow().own_shape() {
                Some(s) if s.appends(&from, &key) => s.clone(),
                _ => return Ok(()),
            };
            let has_dict = !dicts.is_empty();
            for d in &dicts {
                d.borrow_mut().watch_for_ic();
            }
            push_set(
                ic,
                SetIc {
                    from,
                    kind: SetIcKind::Add {
                        to,
                        epoch: if has_dict {
                            dict_epoch()
                        } else {
                            NO_DICT_EPOCH
                        },
                        protos: ProtoLevels::new(protos),
                    },
                },
            );
        }
        Ok(())
    }

    /// `o[name] = value` for a plain object `o`, already mutably borrowed as
    /// `b`, when a cached entry says the write appends the property.
    /// `false` (nothing done) sends the write to [`Vm::keyed_add_fill`].
    #[inline]
    pub(crate) fn keyed_add(&self, b: &mut ObjectData, name: &JsString, value: &Value) -> bool {
        if self.keyed_adds.is_empty() || !b.extensible {
            return false;
        }
        let Some(shape) = b.own_shape() else {
            return false;
        };
        let Some(e) = &self.keyed_adds[keyed_add_index(shape, name)] else {
            return false;
        };
        Rc::ptr_eq(&e.from, shape)
            && e.key == *name
            && (!e.has_dict || e.epoch == dict_epoch())
            && protos_match(b.proto.as_ref(), e.protos.iter())
            && b.own_append_cached(&e.from, &e.to, value.clone()).is_ok()
    }

    /// The miss path of [`Vm::keyed_add`]: perform the ordinary `[[Set]]`,
    /// and when it turned out to be a plain append with nothing on the
    /// prototype chain to consult, remember the transition.
    #[cold]
    #[inline(never)]
    pub(crate) fn keyed_add_fill(
        &mut self,
        o: &JsObject,
        name: &JsString,
        value: Value,
        strict: bool,
    ) -> Result<(), Value> {
        let key = PropertyKey::Str(name.clone());
        let base = Value::Object(*o);
        let plan = self.set_add_plan(o, &key, None);
        if strict {
            self.set_prop_strict(&base, &key, value)?;
        } else {
            self.set_prop(&base, &key, value)?;
        }
        if let Some((from, protos, dicts)) = plan {
            let to = match o.borrow().own_shape() {
                Some(s) if s.appends(&from, &key) => s.clone(),
                _ => return Ok(()),
            };
            let has_dict = !dicts.is_empty();
            for d in &dicts {
                d.borrow_mut().watch_for_ic();
            }
            if self.keyed_adds.is_empty() {
                self.keyed_adds.resize_with(KEYED_ADDS, || None);
            }
            let at = keyed_add_index(&from, name);
            self.keyed_adds[at] = Some(KeyedAdd {
                from,
                key: name.clone(),
                to,
                protos: protos.into_boxed_slice(),
                epoch: dict_epoch(),
                has_dict,
            });
        }
        Ok(())
    }

    /// The cacheable description of "assigning `key` to `o` appends an own
    /// property": the receiver's current shape and its prototype chain, none
    /// of whose levels holds the key. `None` when the write is anything else.
    fn set_add_plan(
        &self,
        o: &JsObject,
        key: &PropertyKey,
        ic: Option<&IcEntry>,
    ) -> Option<(Rc<crate::shape::Shape>, Vec<ChainLevel>, Vec<JsObject>)> {
        let plain = match key {
            PropertyKey::Str(name) => plain_key(name),
            PropertyKey::Sym(_) => false,
        };
        if !plain || !ic.is_none_or(fillable) {
            return None;
        }
        let (from, mut cur) = {
            let b = o.borrow();
            if !matches!(b.internal, Internal::Ordinary) || !b.extensible {
                return None;
            }
            let from = b.own_shape()?.clone();
            if from.lookup(key).is_some() {
                return None;
            }
            (from, b.proto)
        };
        let mut levels = Vec::new();
        let mut dicts = Vec::new();
        while let Some(c) = cur {
            let next = {
                let b = c.borrow();
                if exotic_lookup(&b) || levels.len() >= IC_MAX_DEPTH || b.own_contains_key(key) {
                    return None;
                }
                record_level(&c, &b, &mut levels, &mut dicts);
                b.proto
            };
            cur = next;
        }
        Some((from, levels, dicts))
    }
}
