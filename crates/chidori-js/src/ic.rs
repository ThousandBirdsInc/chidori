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
    ChainIc, ChainLevel, ChainRest, HintSlot, IcCold, IcEntry, SetIc, SetIcKind, IC_HINTS,
    IC_MAX_DEPTH, IC_MAX_FILLS, IC_WAYS,
};
use crate::value::{
    dict_epoch, is_pending_prototype, FunctionInner, Internal, JsObject, JsString, ObjectData,
    PropertyKey, PropertyKind, Value,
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
        ChainLevel::Shape(s) => shape_level_ok(s, b),
        ChainLevel::Dict(w) => dict_level_ok(w, obj, b),
    }
}

/// [`level_ok`] for a [`ChainLevel::Shape`] (or [`ChainRest::Shape`]).
#[inline(always)]
fn shape_level_ok(s: &Rc<crate::shape::Shape>, b: &ObjectData) -> bool {
    b.own_shape().is_some_and(|c| Rc::ptr_eq(c, s)) && !exotic_lookup(b)
}

/// [`level_ok`] for a [`ChainLevel::Dict`] (or [`ChainRest::Dict`]).
#[inline(always)]
fn dict_level_ok(w: &JsObject, obj: &JsObject, b: &ObjectData) -> bool {
    w.ptr_eq(obj) && b.own_shape().is_none()
}

/// Whether the lone level after the first of an entry with `rest` (a
/// [`ChainRest::Shape`] or [`ChainRest::Dict`]) holds of `obj`.
#[inline(always)]
fn second_level_ok(rest: &ChainRest, obj: &JsObject, b: &ObjectData) -> bool {
    match rest {
        ChainRest::Shape(s) => shape_level_ok(s, b),
        ChainRest::Dict(w) => dict_level_ok(w, obj, b),
        ChainRest::None | ChainRest::Many(_) => false,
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
        None => guarded_read(b, slot),
    }
}

/// [`read_slot`] for a slot the plain read did not find: a
/// [`ChainIc::GUARDED`] one (a function's `prototype`, answered unless it
/// is still pending), or one of a closure's shared starting slots.
/// Anything else misses.
#[cold]
#[inline(never)]
fn guarded_read(b: &ObjectData, slot: u32) -> ChainHit {
    match b.own_kind_at_or_shared((slot & !ChainIc::GUARDED) as usize) {
        Some(PropertyKind::Data { value, .. }) if !is_pending_prototype(value) => {
            ChainHit::Value(value.clone())
        }
        Some(PropertyKind::Accessor(acc)) => match acc.get {
            Some(g) => ChainHit::Getter(Value::Object(g)),
            None => ChainHit::Value(Value::Undefined),
        },
        // Pending: the miss path makes it.
        _ => ChainHit::Miss,
    }
}

/// [`slot_put`] for a slot the plain read did not find (see
/// [`guarded_read`]).
#[cold]
#[inline(never)]
fn guarded_put(b: &ObjectData, slot: u32, out: &mut Value) -> bool {
    match b.own_kind_at_or_shared((slot & !ChainIc::GUARDED) as usize) {
        Some(PropertyKind::Data { value, .. }) if !is_pending_prototype(value) => {
            Value::put_clone(out, value);
            true
        }
        _ => false,
    }
}

/// Consult the read entries of site `ic` for a lookup starting at `start`.
///
/// The entries are searched in order, and one that answers moves a place
/// toward the front: a site that sees many receiver shapes (a field read on
/// every kind of tree node, say) still sees a few of them most of the time,
/// and those end up being the first ones compared. A site whose answers
/// come from deep in the list stops moving them and remembers where each
/// receiver's entry is instead (see [`later_entries`]).
#[inline]
pub(crate) fn chain_lookup(start: &JsObject, ic: &IcEntry) -> ChainHit {
    let Some(cold) = ic.poly() else {
        return ChainHit::Miss;
    };
    // The receiver is borrowed once; most entries are rejected by the
    // pointer compare on their first level.
    let sb = start.borrow();
    let epoch = dict_epoch();
    {
        let first = cold.chain0.borrow();
        let Some(first) = &*first else {
            return ChainHit::Miss;
        };
        match entry_lookup(first, start, &sb, epoch) {
            ChainHit::Miss => {}
            hit => return hit,
        }
    }
    later_entries(start, &sb, cold, epoch)
}

/// The [`crate::bytecode::IcHints`] slot of a receiver: a hash of what an
/// entry's first level compares (the receiver's shape, by its number
/// [`crate::shape::Shape::id`] so that the spread does not move with the
/// allocator's layout, or the receiver's address in dictionary mode) and of
/// its prototype's address.
/// The prototype is there because a shape is a key list and says nothing of
/// the chain behind it: instances of thirty classes that assign the same
/// fields share one shape, and at a method read each has its own entry.
#[inline(always)]
fn hint_slot(start: &JsObject, sb: &ObjectData) -> usize {
    let pin = match sb.own_shape() {
        Some(s) => u64::from(s.id()),
        None => start.ptr_id() as u64 >> 4,
    };
    let proto = sb.proto.map_or(0, |p| p.ptr_id());
    let mixed = pin ^ (proto as u64).rotate_left(21);
    (mixed.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - IC_HINTS.trailing_zeros())) as usize
}

/// A list position past which an answer is worth a hint table.
const HINT_FROM: usize = 3;

/// [`chain_lookup`] over the entries after the first.
///
/// The entry that answered this receiver last time is tried first (see
/// [`crate::bytecode::IcHints`]); only when it does not answer are the
/// entries compared in order.
#[inline]
fn later_entries(start: &JsObject, sb: &ObjectData, cold: &IcCold, epoch: u64) -> ChainHit {
    let hints = cold.hints.get();
    let slot = hint_slot(start, sb);
    if let Some(t) = hints {
        if let Some(e) = &*t[slot].0.borrow() {
            match entry_lookup(e, start, sb, epoch) {
                ChainHit::Miss => {}
                hit => return hit,
            }
        }
    }
    let mut chain = cold.chain.borrow_mut();
    for (i, e) in chain.iter().enumerate() {
        match entry_lookup(e, start, sb, epoch) {
            ChainHit::Miss => {}
            hit => {
                // With a hint table the entries stay where they are and the
                // receiver's slot takes a copy of this one. Without one, the
                // entry moves a place toward the front.
                if let Some(t) = hints {
                    keep_hint(t, slot, e);
                } else if i >= HINT_FROM {
                    // Every slot starts with the list's first entry, which
                    // is where an unhinted receiver's search would start.
                    let t = cold.hints.get_or_init();
                    for h in t {
                        *h.0.borrow_mut() = Some(chain[0].clone());
                    }
                    keep_hint(t, slot, &chain[i]);
                } else {
                    match i.checked_sub(1) {
                        Some(prev) => chain.swap(prev, i),
                        None => {
                            if let Some(first) = &mut *cold.chain0.borrow_mut() {
                                std::mem::swap(first, &mut chain[0]);
                            }
                        }
                    }
                }
                return hit;
            }
        }
    }
    ChainHit::Miss
}

/// Copy entry `e` into hint slot `slot`.
#[inline(never)]
fn keep_hint(t: &[HintSlot; IC_HINTS], slot: usize, e: &ChainIc) {
    *t[slot].0.borrow_mut() = Some(e.clone());
}

/// [`chain_lookup`] for a register-tier read of object `o`, when the answer
/// is a plain value: the value is stored straight into `regs[dst]`, the
/// destination register, and `true` returned. `false` decides nothing — no
/// entry answers, or one does with a getter to call — leaves the registers
/// untouched, and the caller takes [`Vm::ic_get_prop`].
///
/// The first entry is checked in place for the forms it nearly always has at
/// a site that settled on these entries: a value on the receiver itself (a
/// further receiver shape), or one level up (a method read off the prototype
/// of instances that have own fields), or the key's recorded absence from a
/// chain that short. The checks are [`entry_lookup`]'s. At a site that keeps
/// hints, the entry this receiver was answered from last time is checked the
/// same way, in the same call.
///
/// A site that reads `length` off arrays (see [`IcEntry::ARRAY_LENGTH`]) is
/// answered here as well, from an array that has no reified own properties.
///
/// Storing into the register here, rather than returning the value, keeps
/// the value's bytes from being copied through an `Option` on the way out,
/// and the one call covers what took two (the first entry, then the hinted
/// one) — the register loop's guard calls it only once the site's own
/// cached shape has missed, so nothing it needs stays live across the call.
///
/// On a hit, register `consumed` (when it is a register index: the
/// receiver's own, a temp the read consumes) is left `undefined`.
#[inline(never)]
pub(crate) fn first_entry_into(
    o: JsObject,
    ic: &IcEntry,
    regs: &mut [Value],
    dst: usize,
    consumed: usize,
) -> bool {
    let b = o.borrow();
    if !first_entry_put(&o, &b, ic, &mut regs[dst]) {
        return false;
    }
    drop(b);
    if let Some(r) = regs.get_mut(consumed) {
        Value::put(r, Value::Undefined);
    }
    true
}

/// [`first_entry_into`]'s lookup: store the answer into `out`.
#[inline(always)]
fn first_entry_put(o: &JsObject, b: &ObjectData, ic: &IcEntry, out: &mut Value) -> bool {
    if ic.own_slot.get() == IcEntry::ARRAY_LENGTH {
        return match &b.internal {
            Internal::Array(a) if b.own_is_empty() => {
                Value::put(out, Value::Number(a.len() as f64));
                true
            }
            _ => false,
        };
    }
    let Some(cold) = ic.poly() else {
        return false;
    };
    {
        let first = cold.chain0.borrow();
        let Some(first) = first.as_ref() else {
            return false;
        };
        if entry_put(first, o, b, out) {
            return true;
        }
    }
    if let Some(hints) = cold.hints.get() {
        let slot = hint_slot(o, b);
        if let Some(e) = &*hints[slot].0.borrow() {
            if entry_put(e, o, b, out) {
                return true;
            }
        }
    }
    later_entries_into(o, b, cold, out)
}

/// The entries after the first, in order, for [`first_entry_into`].
#[inline(never)]
fn later_entries_into(o: &JsObject, b: &ObjectData, cold: &IcCold, out: &mut Value) -> bool {
    match later_entries(o, b, cold, dict_epoch()) {
        ChainHit::Value(v) => {
            Value::put(out, v);
            true
        }
        ChainHit::Getter(_) | ChainHit::Miss => false,
    }
}

/// Whether entry `e` answers a read of `o` (borrowed as `b`) with a plain
/// value, storing it into `out` if so: [`entry_lookup`] with the two short
/// forms checked in place.
#[inline(always)]
fn entry_put(e: &ChainIc, o: &JsObject, b: &ObjectData, out: &mut Value) -> bool {
    if level_ok(&e.first, o, b) && !(e.has_dict && e.epoch != dict_epoch()) {
        match &e.rest {
            ChainRest::None => return slot_put(b, e.slot, out),
            ChainRest::Shape(s) => {
                if let Some(p) = b.proto {
                    let pb = p.borrow();
                    if shape_level_ok(s, &pb) {
                        return slot_put(&pb, e.slot, out);
                    }
                }
            }
            ChainRest::Dict(w) => {
                if let Some(p) = b.proto {
                    let pb = p.borrow();
                    if dict_level_ok(w, &p, &pb) {
                        return slot_put(&pb, e.slot, out);
                    }
                }
            }
            ChainRest::Many(_) => {
                if let ChainHit::Value(v) = entry_lookup(e, o, b, dict_epoch()) {
                    Value::put(out, v);
                    return true;
                }
            }
        }
    }
    false
}

/// [`read_slot`] for [`first_entry_into`]: the data value at `slot` of the
/// last level, or `undefined` for a recorded absence, stored into `out`.
#[inline(always)]
fn slot_put(b: &ObjectData, slot: u32, out: &mut Value) -> bool {
    if slot == ChainIc::ABSENT {
        if b.proto.is_some() {
            return false;
        }
        Value::put(out, Value::Undefined);
    } else {
        match b.own_kind_at_inline(slot as usize) {
            Some(PropertyKind::Data { value, .. }) => Value::put_clone(out, value),
            _ => return guarded_put(b, slot, out),
        }
    }
    true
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
    let rest = match &e.rest {
        ChainRest::None => return read_slot(sb, e.slot),
        ChainRest::Many(ls) => &***ls,
        one => {
            let Some(p) = sb.proto else {
                return ChainHit::Miss;
            };
            let b = p.borrow();
            if !second_level_ok(one, &p, &b) {
                return ChainHit::Miss;
            }
            return read_slot(&b, e.slot);
        }
    };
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

#[inline(always)]
fn same_proto(a: Option<JsObject>, b: Option<JsObject>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.ptr_eq(&b),
        (None, None) => true,
        _ => false,
    }
}

/// Whether write entry `e` applies to a receiver at `shape` whose prototype
/// is `proto` (see [`SetIcKind::Add`] for why the prototype's identity and
/// the epoch stand for the whole chain).
#[inline(always)]
fn set_entry_ok(e: &SetIc, shape: &Rc<crate::shape::Shape>, proto: Option<JsObject>) -> bool {
    if !Rc::ptr_eq(&e.from, shape) {
        return false;
    }
    match &e.kind {
        SetIcKind::Own(_) => true,
        SetIcKind::Add {
            proto: p, epoch, ..
        } => same_proto(*p, proto) && *epoch == dict_epoch(),
    }
}

/// Consult the write entries of a site for a plain-object receiver (already
/// mutably borrowed as `b`). `true` means the write was performed.
///
/// The usual write, which the site's first entry answers with a value that
/// needs no out-of-line clone, is done here with no call that anything
/// stays live across (the only ones left release what the write replaced,
/// as the last step), so the function saves few registers. The rest of
/// the first entry's writes are finished out of line, and a receiver the
/// first entry does not apply to goes to [`set_lookup_later`], each called
/// in tail position.
#[inline(never)]
pub(crate) fn set_lookup(b: &mut ObjectData, cold: &IcCold, value: &Value) -> bool {
    let sets = cold.sets.borrow();
    let Some(e) = &sets.set0 else {
        return false;
    };
    let Some(shape) = b.own_shape() else {
        return false;
    };
    // Entries that share `from` differ in the prototype they were recorded
    // against (one constructor body run for several classes).
    if !set_entry_ok(e, shape, b.proto) {
        drop(sets);
        return set_lookup_later(b, cold, value);
    }
    match &e.kind {
        SetIcKind::Own(slot) => {
            // The entry was recorded for a writable data property, and
            // `from` (the object's shape) fixes the attributes.
            let slot = *slot as usize;
            drop(sets);
            b.own_put_cached(slot, value)
        }
        SetIcKind::Add { to, .. } => {
            // `e.from` is the receiver's shape (checked above), which is
            // what both appends require of their caller.
            if let Some(old) = b.own_append_quick(to, value) {
                drop(sets);
                // `e.from` still holds a count of the old shape, so this
                // only lowers it.
                drop(old);
                return true;
            }
            let to = to.clone();
            drop(sets);
            b.own_append_at_from(to, value)
        }
    }
}

/// [`set_lookup`] for a receiver its first write entry does not apply to:
/// the later entries, the one that applies moved to the front.
#[inline(never)]
fn set_lookup_later(b: &mut ObjectData, cold: &IcCold, value: &Value) -> bool {
    let mut sets = cold.sets.borrow_mut();
    let Some(shape) = b.own_shape() else {
        return false;
    };
    if !later_set_entry(&mut sets, shape, b.proto) {
        return false;
    }
    let Some(e) = &sets.set0 else {
        return false;
    };
    match &e.kind {
        SetIcKind::Own(slot) => {
            let slot = *slot as usize;
            drop(sets);
            b.own_put_cached(slot, value)
        }
        SetIcKind::Add { to, .. } => {
            let to = to.clone();
            drop(sets);
            b.own_append_at_from(to, value)
        }
    }
}

/// A named write to a plain object (already mutably borrowed as `b`) whose
/// shape is the site's monomorphic one but which has no property at the
/// site's slot: the site recorded a write that ADDS the property to objects
/// of that shape (see [`Vm::set_add_fill`]), and its write entries say
/// whether this one still may. Called from the register loop's in-place
/// write, so the add a constructor makes on every object it initialises is
/// done without entering [`Vm::ic_set_prop`]. `true` means the write was
/// performed; `false` that nothing was done.
#[inline(never)]
pub(crate) fn mono_add(b: &mut ObjectData, ic: &IcEntry, value: &Value) -> bool {
    match ic.poly() {
        Some(cold) => set_lookup(b, cold, value),
        None => false,
    }
}

/// For [`set_lookup`]: find the write entry after the first that applies,
/// and swap it with the first, so that a site that writes to one kind of
/// receiver for a while answers from its first entry, without reading the
/// list. `false` when none applies.
#[inline(never)]
fn later_set_entry(
    sets: &mut crate::bytecode::SetExt,
    shape: &Rc<crate::shape::Shape>,
    proto: Option<JsObject>,
) -> bool {
    let Some(i) = sets.more.iter().position(|e| set_entry_ok(e, shape, proto)) else {
        return false;
    };
    if let Some(first) = &mut sets.set0 {
        std::mem::swap(first, &mut sets.more[i]);
    }
    true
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
    proto: Option<JsObject>,
    epoch: u64,
}

/// Entries in the keyed-add table (a power of two). An entry is found by
/// shape and key alone, so two transitions that land on one index evict
/// each other on every write, and each eviction is a full `[[Set]]` plus a
/// walk of the prototype chain. The copy loops of a UI render keep a few
/// hundred transitions live at once; at 256 entries they collided often
/// enough that one write in five took that path.
const KEYED_ADDS: usize = 1024;

/// The prototype chain an add plan checked: at most [`IC_MAX_DEPTH`]
/// objects, held in place.
type AddChain = smallvec::SmallVec<[JsObject; IC_MAX_DEPTH]>;

/// The table index for a write of `key` to an object at `shape`: the shape's
/// number ([`crate::shape::Shape::id`], not its address, so the spread does
/// not depend on the allocator) mixed with the key's length and its first
/// and last bytes — cheap, and equal for equal keys however they are stored.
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
    h ^= u64::from(shape.id()) << 32;
    (h.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - KEYED_ADDS.trailing_zeros())) as usize
        & (KEYED_ADDS - 1)
}

/// A remembered answer to "does an object at `shape` own the string key
/// `key`, and where": a computed-key read, write or `hasOwnProperty` on a
/// plain object otherwise walks the shape's keys comparing each one. A
/// shape's key list never changes, so an answer stays true for as long as
/// the shape exists, and the entry keeps it (and the key) alive: neither
/// address can be reused while it is here. One table per VM, indexed by
/// shape and key ([`Vm::find_str`]).
pub(crate) struct StrFind {
    shape: Rc<crate::shape::Shape>,
    key: JsString,
    /// Slot and attribute bits as [`pack_found`] packs them.
    found: u32,
}

/// Entries in the string-key lookup table (a power of two).
pub(crate) const STR_FINDS: usize = 2048;

/// [`StrFind::found`] for a key the shape does not hold.
const NOT_FOUND: u32 = u32::MAX;

/// Attribute bits sit above the slot number, as in a shape's own index.
const FOUND_FLAG_SHIFT: u32 = 24;

#[inline(always)]
fn pack_found(found: Option<(u32, u8)>) -> u32 {
    match found {
        Some((slot, flags)) if slot < 1 << FOUND_FLAG_SHIFT => {
            slot | u32::from(flags) << FOUND_FLAG_SHIFT
        }
        _ => NOT_FOUND,
    }
}

#[inline(always)]
fn unpack_found(found: u32) -> Option<(u32, u8)> {
    (found != NOT_FOUND).then_some((
        found & ((1 << FOUND_FLAG_SHIFT) - 1),
        (found >> FOUND_FLAG_SHIFT) as u8,
    ))
}

impl Vm {
    /// The slot and attribute bits of string key `key` in `shape`, if the
    /// shape holds it: [`crate::shape::Shape::find`], answered from the
    /// table when this shape was asked about this very string before.
    #[inline]
    pub(crate) fn find_str(
        &mut self,
        shape: &Rc<crate::shape::Shape>,
        key: &JsString,
    ) -> Option<(u32, u8)> {
        let Some(word) = key.stored_word() else {
            return shape
                .find(&crate::value::StrKey(key))
                .map(|(slot, _, flags)| (slot, flags));
        };
        let mixed = word ^ (u64::from(shape.id()) << 32);
        let at = (mixed.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 48) as usize & (STR_FINDS - 1);
        if let Some(e) = &self.str_finds[at] {
            if Rc::ptr_eq(&e.shape, shape) && e.key.same_stored(key) {
                return unpack_found(e.found);
            }
        }
        self.find_str_fill(at, shape, key)
    }

    /// The miss path of [`Vm::find_str`]: walk the shape and remember.
    #[inline(never)]
    fn find_str_fill(
        &mut self,
        at: usize,
        shape: &Rc<crate::shape::Shape>,
        key: &JsString,
    ) -> Option<(u32, u8)> {
        let found = shape
            .find(&crate::value::StrKey(key))
            .map(|(slot, _, flags)| (slot, flags));
        let packed = pack_found(found);
        // A slot number too large to pack is simply not remembered.
        if found.is_none() || packed != NOT_FOUND {
            self.str_finds[at] = Some(StrFind {
                shape: shape.clone(),
                key: key.clone(),
                found: packed,
            });
        }
        found
    }
}

/// Whether two entries walk the same levels after the first.
fn same_rest(a: &ChainRest, b: &ChainRest) -> bool {
    match (a, b) {
        (ChainRest::None, ChainRest::None) => true,
        (ChainRest::Shape(x), ChainRest::Shape(y)) => Rc::ptr_eq(x, y),
        (ChainRest::Dict(x), ChainRest::Dict(y)) => x.ptr_eq(y),
        (ChainRest::Many(a), ChainRest::Many(b)) => {
            a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| same_level(x, y))
        }
        _ => false,
    }
}

/// Run `f` on the site's polymorphic caches if they may still take new
/// entries.
fn with_fillable(ic: &IcEntry, f: impl FnOnce(&IcCold)) {
    let cold = ic.poly_or_init();
    let fills = cold.fills.get();
    if fills >= IC_MAX_FILLS {
        return;
    }
    cold.fills.set(fills + 1);
    if fills + 1 == IC_MAX_FILLS {
        // Megamorphic: stop paying for entries that keep missing.
        *cold.chain0.borrow_mut() = None;
        *cold.chain.borrow_mut() = Vec::new();
        if let Some(t) = cold.hints.get() {
            for h in t {
                *h.0.borrow_mut() = None;
            }
        }
        *cold.sets.borrow_mut() = Default::default();
        return;
    }
    f(cold);
}

fn fillable(ic: &IcEntry) -> bool {
    ic.poly().is_none_or(|c| c.fills.get() < IC_MAX_FILLS)
}

fn push_chain(ic: &IcEntry, entry: ChainIc) {
    with_fillable(ic, |cold| {
        let same =
            |o: &ChainIc| same_level(&o.first, &entry.first) && same_rest(&o.rest, &entry.rest);
        let mut chain0 = cold.chain0.borrow_mut();
        let mut chain = cold.chain.borrow_mut();
        if let Some(old) = chain0.iter_mut().chain(chain.iter_mut()).find(|o| same(o)) {
            *old = entry;
        } else if chain0.is_none() {
            *chain0 = Some(entry);
        } else if chain.len() + 1 < IC_WAYS {
            chain.push(entry);
        } else if cold.hints.get().is_some() {
            // Full, and the entries no longer move (see `later_entries`):
            // they are replaced in turn, so that no receiver is the one
            // that always loses its entry.
            let v = cold.victim.get() as usize % chain.len();
            cold.victim.set(cold.victim.get().wrapping_add(1));
            chain[v] = entry;
        } else if let Some(last) = chain.last_mut() {
            // Full: hits move entries toward the front, so the last one is
            // the one that has gone longest without answering.
            *last = entry;
        }
    });
}

/// Whether `a` and `b` describe the same write: one of them replaces the
/// other at a site.
fn same_set(a: &SetIc, b: &SetIc) -> bool {
    Rc::ptr_eq(&a.from, &b.from)
        && match (&a.kind, &b.kind) {
            (SetIcKind::Add { proto: x, .. }, SetIcKind::Add { proto: y, .. }) => {
                same_proto(*x, *y)
            }
            _ => true,
        }
}

fn push_set(ic: &IcEntry, entry: SetIc) {
    // An entry whose epoch moved is recorded again as it was (the collector
    // moves the epoch every time it frees something). That is a refresh and
    // not a further outcome of the site, so it is not counted towards the
    // site's fill budget: a long-running program would otherwise turn every
    // one of its property-adding sites megamorphic.
    if let Some(cold) = ic.poly() {
        let mut sets = cold.sets.borrow_mut();
        let sets = &mut *sets;
        if let Some(old) = sets
            .set0
            .iter_mut()
            .chain(sets.more.iter_mut())
            .find(|o| same_set(o, &entry))
        {
            *old = entry;
            return;
        }
    }
    with_fillable(ic, |cold| {
        let mut sets = cold.sets.borrow_mut();
        if sets.set0.is_none() {
            sets.set0 = Some(entry);
        } else if sets.more.len() + 1 < IC_WAYS {
            sets.more.push(entry);
        } else {
            // Full: replace the entries in turn, the inline one included.
            let v = cold.victim.get() as usize % IC_WAYS;
            cold.victim.set(cold.victim.get().wrapping_add(1));
            match v.checked_sub(1) {
                Some(i) => sets.more[i] = entry,
                None => sets.set0 = Some(entry),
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
                        // A pending function `prototype`: make it and take
                        // the ordinary path, caching nothing this time (the
                        // next miss here sees the made object and caches).
                        PropertyKind::Data { value, .. } if is_pending_prototype(value) => {
                            drop(b);
                            self.materialize_prototype(&cur);
                            return self.get_prop(receiver, &key);
                        }
                        PropertyKind::Data { value, .. } => ChainHit::Value(value.clone()),
                        PropertyKind::Accessor(acc) => match acc.get {
                            Some(g) => ChainHit::Getter(Value::Object(g)),
                            None => ChainHit::Value(Value::Undefined),
                        },
                    };
                    // A bytecode function's `prototype` may be pending in
                    // another function of this shape: the entry checks.
                    let guarded = name.as_str() == "prototype"
                        && matches!(b.internal, Internal::Function(FunctionInner::Bytecode(_)));
                    let slot = if guarded {
                        idx as u32 | ChainIc::GUARDED
                    } else {
                        idx as u32
                    };
                    break (slot, hit);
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
        if let Some((from, chain)) = plan {
            let to = match o.borrow().own_shape() {
                Some(s) if s.appends(&from, &key) => s.clone(),
                _ => return Ok(()),
            };
            for level in &chain {
                level.borrow_mut().watch_chain_level();
            }
            // A site that has cached nothing else takes the starting shape
            // as its monomorphic one, with no slot (`IcEntry::ADDS`): the
            // register loop's in-place write finds the shape but no property
            // to overwrite, and goes to [`mono_add`] instead (see there).
            if ic.own_id.get() == 0 {
                ic.own_slot.set(IcEntry::ADDS);
                ic.set_own_shape(Some(from.clone()));
            }
            push_set(
                ic,
                SetIc {
                    from,
                    kind: SetIcKind::Add {
                        to,
                        proto: chain.first().copied(),
                        epoch: dict_epoch(),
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
            && e.epoch == dict_epoch()
            && same_proto(e.proto, b.proto)
            && match b.own_append_quick(&e.to, value) {
                // The entry still holds a count of the old shape (`e.from`).
                Some(old) => {
                    drop(old);
                    true
                }
                None => b.own_append_cached(&e.from, &e.to, value.clone()).is_ok(),
            }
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
        if let Some((from, chain)) = plan {
            let to = match o.borrow().own_shape() {
                Some(s) if s.appends(&from, &key) => s.clone(),
                _ => return Ok(()),
            };
            for level in &chain {
                level.borrow_mut().watch_chain_level();
            }
            if self.keyed_adds.is_empty() {
                self.keyed_adds.resize_with(KEYED_ADDS, || None);
            }
            let at = keyed_add_index(&from, name);
            self.keyed_adds[at] = Some(KeyedAdd {
                from,
                key: name.clone(),
                to,
                proto: chain.first().copied(),
                epoch: dict_epoch(),
            });
        }
        Ok(())
    }

    /// The cacheable description of "assigning `key` to `o` appends an own
    /// property": the receiver's current shape and the objects of its
    /// prototype chain, none of which holds the key. `None` when the write
    /// is anything else.
    fn set_add_plan(
        &self,
        o: &JsObject,
        key: &PropertyKey,
        ic: Option<&IcEntry>,
    ) -> Option<(Rc<crate::shape::Shape>, AddChain)> {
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
        let mut chain = AddChain::new();
        while let Some(c) = cur {
            let next = {
                let b = c.borrow();
                if exotic_lookup(&b) || chain.len() >= IC_MAX_DEPTH || b.own_contains_key(key) {
                    return None;
                }
                b.proto
            };
            chain.push(c);
            cur = next;
        }
        Some((from, chain))
    }
}
