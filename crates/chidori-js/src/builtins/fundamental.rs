//! Object, Function, Symbol, Error hierarchy, and Boolean.

use super::arg;
use crate::regexp::is_regexp;
use crate::value::*;
use crate::vm::{ErrorKind, Vm};

pub fn install(vm: &mut Vm) {
    install_object(vm);
    install_object_extra(vm);
    install_function(vm);
    install_symbol(vm);
    install_boolean(vm);
    install_errors(vm);

    // Engine-private introspection for Node's util.inspect: the constructor
    // name captured when an object's prototype was nulled (see
    // `ordinary_set_prototype_of`), or undefined when none was recorded.
    let global = vm.realm.global;
    vm.define_method(&global, "__chidori_ctor_hint", 1, |_vm, _t, args| {
        Ok(match args.first() {
            Some(Value::Object(o)) => o
                .borrow()
                .privates
                .as_ref()
                .and_then(|p| p.get(&CTOR_HINT_PRIVATE_ID))
                .and_then(|el| match el {
                    PrivateElement::Field(v) => Some(v.clone()),
                    _ => None,
                })
                .unwrap_or(Value::Undefined),
            _ => Value::Undefined,
        })
    });
}

fn this_object(vm: &mut Vm, this: &Value) -> Result<JsObject, Value> {
    vm.to_object(this)
}

/// The name part of the `NativeFunction` form returned by
/// `Function.prototype.toString` for a function with no [[SourceText]].
///
/// The grammar is `function NativeFunctionAccessor_opt IdentifierName_opt (
/// FormalParameters ) { [ native code ] }`, so only an *IdentifierName* (or a
/// bracketed symbol description, which engines conventionally emit for
/// symbol-keyed built-ins) may appear, optionally behind `get `/`set `. Any
/// other `name` — `bound f`, a private `#f`, a string with spaces — would make
/// the output unparsable, so it is dropped.
fn native_function_name(name: &str) -> &str {
    fn is_identifier_name(s: &str) -> bool {
        let mut chars = s.chars();
        match chars.next() {
            Some(c) if c == '_' || c == '$' || c.is_alphabetic() => {}
            _ => return false,
        }
        chars.all(|c| c == '_' || c == '$' || c.is_alphanumeric())
    }
    let bare = name
        .strip_prefix("get ")
        .or_else(|| name.strip_prefix("set "))
        .unwrap_or(name);
    let ok = is_identifier_name(bare)
        || (bare.starts_with('[') && bare.ends_with(']') && !bare[1..].contains('['));
    if ok {
        name
    } else {
        ""
    }
}

// =========================================================================
// Property-descriptor parsing and the OrdinaryDefineOwnProperty algorithm.
// =========================================================================

/// A parsed property descriptor (ToPropertyDescriptor). `None` fields mean the
/// field was absent (used for partial-descriptor merging).
#[derive(Clone, Default)]
pub(crate) struct PropDesc {
    value: Option<Value>,
    writable: Option<bool>,
    get: Option<Value>, // present field; the value may be Value::Undefined
    set: Option<Value>,
    has_get: bool,
    has_set: bool,
    enumerable: Option<bool>,
    configurable: Option<bool>,
}

impl PropDesc {
    /// The `{ [[Value]]: v }` partial descriptor an `OrdinarySet` hands to
    /// `[[DefineOwnProperty]]`.
    pub(crate) fn value_only(v: Value) -> PropDesc {
        PropDesc {
            value: Some(v),
            ..Default::default()
        }
    }
    fn is_accessor(&self) -> bool {
        self.has_get || self.has_set
    }
    fn is_data(&self) -> bool {
        self.value.is_some() || self.writable.is_some()
    }
    fn is_generic(&self) -> bool {
        !self.is_accessor() && !self.is_data()
    }
}

/// ToPropertyDescriptor (spec 6.2.6.5). Validates the shape: `Desc` must be an
/// object, `get`/`set` must be callable or undefined.
pub(crate) fn to_property_descriptor(vm: &mut Vm, desc: &Value) -> Result<PropDesc, Value> {
    if !matches!(desc, Value::Object(_)) {
        return Err(vm.throw_type("Property description must be an object"));
    }
    let mut d = PropDesc::default();

    if vm.has_prop(desc, &PropertyKey::str("enumerable"))? {
        let v = vm.get_prop(desc, &PropertyKey::str("enumerable"))?;
        d.enumerable = Some(vm.to_boolean(&v));
    }
    if vm.has_prop(desc, &PropertyKey::str("configurable"))? {
        let v = vm.get_prop(desc, &PropertyKey::str("configurable"))?;
        d.configurable = Some(vm.to_boolean(&v));
    }
    if vm.has_prop(desc, &PropertyKey::str("value"))? {
        d.value = Some(vm.get_prop(desc, &PropertyKey::str("value"))?);
    }
    if vm.has_prop(desc, &PropertyKey::str("writable"))? {
        let v = vm.get_prop(desc, &PropertyKey::str("writable"))?;
        d.writable = Some(vm.to_boolean(&v));
    }
    if vm.has_prop(desc, &PropertyKey::str("get"))? {
        let g = vm.get_prop(desc, &PropertyKey::str("get"))?;
        if !g.is_undefined() && !vm.is_callable(&g) {
            return Err(vm.throw_type("Getter must be a function or undefined"));
        }
        d.has_get = true;
        d.get = Some(g);
    }
    if vm.has_prop(desc, &PropertyKey::str("set"))? {
        let s = vm.get_prop(desc, &PropertyKey::str("set"))?;
        if !s.is_undefined() && !vm.is_callable(&s) {
            return Err(vm.throw_type("Setter must be a function or undefined"));
        }
        d.has_set = true;
        d.set = Some(s);
    }
    if d.is_accessor() && d.is_data() {
        return Err(
            vm.throw_type("Invalid property descriptor. Cannot both specify accessors and a value or writable attribute")
        );
    }
    Ok(d)
}

/// CompletePropertyDescriptor-ish conversion to a concrete `Property` for a
/// brand-new property (absent fields default to false / undefined).
fn complete_to_property(d: &PropDesc) -> Property {
    if d.is_accessor() {
        Property {
            kind: PropertyKind::accessor(
                d.get.as_ref().and_then(crate::value::accessor_fn),
                d.set.as_ref().and_then(crate::value::accessor_fn),
            ),
            writable: false,
            enumerable: d.enumerable.unwrap_or(false),
            configurable: d.configurable.unwrap_or(false),
        }
    } else {
        Property {
            kind: PropertyKind::Data {
                value: d.value.clone().unwrap_or(Value::Undefined),
            },
            writable: d.writable.unwrap_or(false),
            enumerable: d.enumerable.unwrap_or(false),
            configurable: d.configurable.unwrap_or(false),
        }
    }
}

/// Reify an array's exotic own index/length property into a real `Property`
/// (so it can participate in the ordinary define-own algorithm). Returns the
/// current descriptor or `None` if absent.
/// String exotic object: the virtual index/length properties (spec 10.4.3.5
/// StringGetOwnProperty) that back [[DefineOwnProperty]] validation — a
/// redefinition of an in-range index must validate against the
/// non-writable, non-configurable character property, not "absent".
fn string_exotic_current(b: &ObjectData, key: &PropertyKey) -> Option<Property> {
    let Internal::StringObj(s) = &b.internal else {
        return None;
    };
    if key.is_str("length") {
        return Some(Property {
            kind: PropertyKind::Data {
                value: Value::Number(s.len_utf16() as f64),
            },
            writable: false,
            enumerable: false,
            configurable: false,
        });
    }
    let idx = key.array_index()? as usize;
    let units = s.to_utf16_vec();
    let unit = units.get(idx)?;
    Some(Property {
        kind: PropertyKind::Data {
            value: Value::String(crate::value::JsString::from_code_units(
                std::slice::from_ref(unit),
            )),
        },
        writable: false,
        enumerable: true,
        configurable: false,
    })
}

fn array_exotic_current(b: &ObjectData, key: &PropertyKey) -> Option<Property> {
    if let Internal::Array(arr) = &b.internal {
        if key.is_str("length") {
            return Some(Property {
                kind: PropertyKind::Data {
                    value: Value::Number(b.array_length() as f64),
                },
                // length is writable unless the props map records otherwise.
                writable: b.own_get(key).map(|p| p.writable).unwrap_or(true),
                enumerable: false,
                configurable: false,
            });
        }
        if let Some(idx) = key.array_index() {
            if let Some(v) = arr.get(idx as usize) {
                return Some(Property {
                    kind: PropertyKind::Data { value: v.clone() },
                    writable: true,
                    enumerable: true,
                    configurable: true,
                });
            }
        }
    }
    None
}

/// OrdinaryDefineOwnProperty + ValidateAndApplyPropertyDescriptor (spec
/// 10.1.6). Returns `Ok(true)` on success; throws on the configurable
/// invariants when `throw_on_fail` is set, otherwise returns `Ok(false)`.
pub(crate) fn define_own_property(
    vm: &mut Vm,
    obj: &JsObject,
    key: &PropertyKey,
    d: &PropDesc,
    throw_on_fail: bool,
) -> Result<bool, Value> {
    // [[DefineOwnProperty]] validates against the CURRENT descriptor, so a
    // lazy section stub must give way to its real binding first — both for
    // correct validation and so a later sibling-name materialization can
    // never clobber what was defined here.
    super::materialize_lazy_for_key(vm, obj, key);
    let args_index = if matches!(obj.borrow().internal, Internal::Arguments(_)) {
        key.array_index()
    } else {
        None
    };
    let ok = define_own_property_inner(vm, obj, key, d, throw_on_fail)?;
    // Arguments exotic [[DefineOwnProperty]] (10.4.4.2) post-steps on a MAPPED
    // index: a value redefinition writes through to the parameter cell; an
    // accessor redefinition or `writable: false` severs the alias.
    if ok {
        if let Some(idx) = args_index {
            // When `writable: false` severs the alias WITHOUT a new value,
            // the stored property must capture the parameter's CURRENT value
            // (writes via the binding since the define are visible).
            let mut sync_value: Option<Value> = None;
            let mut b = obj.borrow_mut();
            if let Internal::Arguments(map) = &mut b.internal {
                if let Some(slot) = map.get_mut(idx as usize) {
                    if d.is_accessor() {
                        *slot = None;
                    } else {
                        if let (Some(v), Some(cell)) = (&d.value, slot.as_ref()) {
                            *cell.borrow_mut() = v.clone();
                        }
                        if d.writable == Some(false) {
                            if d.value.is_none() {
                                sync_value = slot.as_ref().map(|cell| cell.borrow().clone());
                            }
                            *slot = None;
                        }
                    }
                }
            }
            if let Some(v) = sync_value {
                let k = PropertyKey::from_index(idx);
                if let Some(p) = b.own_get_mut(&k) {
                    if let PropertyKind::Data { value, .. } = p.kind {
                        *value = v;
                    }
                }
            }
        }
    }
    Ok(ok)
}

fn define_own_property_inner(
    vm: &mut Vm,
    obj: &JsObject,
    key: &PropertyKey,
    d: &PropDesc,
    throw_on_fail: bool,
) -> Result<bool, Value> {
    // Integer-indexed exotic [[DefineOwnProperty]] (spec 10.4.5.3): a canonical
    // numeric index on a TypedArray is validated and written through the element
    // setter; it never becomes an ordinary `props` entry.
    if vm.ta_kind(obj).is_some() {
        if let Some(n) = canonical_numeric_index(key) {
            return define_typed_array_index(vm, obj, n, d, throw_on_fail);
        }
    }
    // Module Namespace exotic [[DefineOwnProperty]] (spec 10.4.6.6): only a
    // no-op redefinition of an existing export succeeds (data, writable,
    // enumerable, non-configurable, same value); everything else is refused.
    {
        let verdict = match &obj.borrow().internal {
            Internal::ModuleNamespace(ns) => match key {
                PropertyKey::Str(s) => Some(match ns.exports.get(s) {
                    None => false,
                    Some(cell) => {
                        !d.is_accessor()
                            && d.writable != Some(false)
                            && d.enumerable != Some(false)
                            && d.configurable != Some(true)
                            && d.value
                                .as_ref()
                                .map(|v| same_value(v, &cell.borrow()))
                                .unwrap_or(true)
                    }
                }),
                PropertyKey::Sym(_) => None, // ordinary path (@@toStringTag)
            },
            _ => None,
        };
        if let Some(ok) = verdict {
            if ok {
                return Ok(true);
            }
            if throw_on_fail {
                return Err(vm.throw_type("Cannot redefine a module namespace property"));
            }
            return Ok(false);
        }
    }
    // ArraySetLength coercion (steps 3–5) runs BEFORE any descriptor validation:
    // `ToUint32` then `ToNumber` can invoke a user `valueOf` that itself redefines
    // `length`, and a newLen≠numberLen mismatch is a RangeError that must precede
    // the configurable/writable checks. Substitute the coerced value, then snapshot
    // `current` afterwards so post-valueOf state is what gets validated.
    let obj_is_array = matches!(obj.borrow().internal, Internal::Array(_));
    let mut coerced_desc;
    let d: &PropDesc = if let Some(v) = d
        .value
        .as_ref()
        .filter(|_| obj_is_array && key.is_str("length"))
    {
        let new_len = vm.to_uint32(v)?;
        let number_len = vm.to_number(v)?;
        if (new_len as f64) != number_len {
            return Err(vm.throw_range("Invalid array length"));
        }
        coerced_desc = d.clone();
        coerced_desc.value = Some(Value::Number(new_len as f64));
        &coerced_desc
    } else {
        d
    };
    // A pending function `prototype` is made before it is validated
    // against (a non-writable one compares by SameValue) or merged into.
    if key.is_str("prototype") {
        vm.materialize_prototype(obj);
    }
    // Snapshot current state without holding the borrow across vm.* calls.
    let (current, extensible, is_array) = {
        let b = obj.borrow();
        let cur = match b.own_get(key) {
            Some(p) => Some(p.to_property()),
            None => array_exotic_current(&b, key).or_else(|| string_exotic_current(&b, key)),
        };
        (cur, b.extensible, matches!(b.internal, Internal::Array(_)))
    };

    let fail = |vm: &Vm| -> Result<bool, Value> {
        if throw_on_fail {
            Err(vm.throw_type("Cannot redefine property"))
        } else {
            Ok(false)
        }
    };

    // Array exotic [[DefineOwnProperty]] for an index: growing the array past
    // a non-writable `length` is rejected (ArraySetLength step 2.c — the
    // non-writable marker entry records that state).
    if is_array {
        if let Some(idx) = key.array_index() {
            let blocked = {
                let b = obj.borrow();
                let len = b.array_length();
                idx >= len
                    && matches!(
                        b.own_get(&PropertyKey::str("length")),
                        Some(PropRef {
                            kind: PropertyKind::Data { .. },
                            writable: false,
                            ..
                        })
                    )
            };
            if blocked {
                return fail(vm);
            }
        }
    }

    let current = match current {
        None => {
            // New property: require extensibility.
            if !extensible {
                return fail(vm);
            }
            let prop = complete_to_property(d);
            store_property(vm, obj, key, prop, is_array)?;
            return Ok(true);
        }
        Some(c) => c,
    };

    // Every field of d is absent => no-op success.
    if d.value.is_none()
        && d.writable.is_none()
        && !d.has_get
        && !d.has_set
        && d.enumerable.is_none()
        && d.configurable.is_none()
    {
        return Ok(true);
    }

    let cur_configurable = current.configurable;
    let cur_enumerable = current.enumerable;
    let cur_is_accessor = matches!(current.kind, PropertyKind::Accessor(_));

    // Non-configurable invariants.
    if !cur_configurable {
        if d.configurable == Some(true) {
            return fail(vm);
        }
        if let Some(e) = d.enumerable {
            if e != cur_enumerable {
                return fail(vm);
            }
        }
    }

    if d.is_generic() {
        // Only enumerable/configurable changes; already validated above.
    } else if cur_is_accessor != d.is_accessor() {
        // Changing the category (data<->accessor) requires configurable.
        if !cur_configurable {
            return fail(vm);
        }
    } else if !cur_is_accessor {
        // Both data descriptors.
        if !cur_configurable {
            let cur_writable = current.writable;
            if !cur_writable {
                if d.writable == Some(true) {
                    return fail(vm);
                }
                if let Some(nv) = &d.value {
                    let cur_val = match &current.kind {
                        PropertyKind::Data { value, .. } => value.clone(),
                        _ => Value::Undefined,
                    };
                    if !same_value(nv, &cur_val) {
                        return fail(vm);
                    }
                }
            }
        }
    } else {
        // Both accessor descriptors.
        if !cur_configurable {
            let (cur_get, cur_set) = match &current.kind {
                PropertyKind::Accessor(acc) => (acc.get, acc.set),
                _ => (None, None),
            };
            if d.has_set {
                let new_set = d.set.clone().unwrap_or(Value::Undefined);
                let cur_set_v = cur_set.map_or(Value::Undefined, Value::Object);
                if !same_value(&new_set, &cur_set_v) {
                    return fail(vm);
                }
            }
            if d.has_get {
                let new_get = d.get.clone().unwrap_or(Value::Undefined);
                let cur_get_v = cur_get.map_or(Value::Undefined, Value::Object);
                if !same_value(&new_get, &cur_get_v) {
                    return fail(vm);
                }
            }
        }
    }

    // ArraySetLength: reducing an array's `length` past a non-configurable
    // element is not allowed. Shrink only down to the highest such index + 1
    // (dropping the deletable tail) and then report failure.
    if is_array && key.is_str("length") {
        if let Some(v) = &d.value {
            let n = vm.to_number(v)?;
            let new_len = n as u32;
            if (new_len as f64) != n || n < 0.0 {
                return Err(vm.throw_range("Invalid array length"));
            }
            let block = {
                let b = obj.borrow();
                let cur_len = b.array_length();
                let mut block: Option<u32> = None;
                if new_len < cur_len {
                    for (k, p) in b.own_iter() {
                        if let Some(idx) = k.array_index() {
                            if idx >= new_len && idx < cur_len && !p.configurable {
                                block = Some(block.map_or(idx, |b: u32| b.max(idx)));
                            }
                        }
                    }
                }
                block
            };
            if let Some(k) = block {
                let mut b = obj.borrow_mut();
                // Shrink only down to the highest non-configurable index + 1,
                // keeping `length` writable unless the define also asked to
                // clear it (ArraySetLength steps 19.d.i-ii: a deferred
                // `writable: false` still applies even though the define FAILS).
                b.array_set_length(k + 1, d.writable != Some(false));
                drop(b);
                return fail(vm);
            }
        }
    }

    // Apply: build the merged property from current + provided fields.
    let merged = merge_descriptor(&current, d);
    store_property(vm, obj, key, merged, is_array)?;
    Ok(true)
}

/// The canonical numeric index value for a property key, if it is one: an array
/// index key, or a string key that round-trips through `Number→String`
/// (including `"-0"`, `"NaN"`, `"Infinity"`). Used for the TypedArray exotics.
pub(crate) fn canonical_numeric_index(key: &PropertyKey) -> Option<f64> {
    if let Some(idx) = key.array_index() {
        return Some(idx as f64);
    }
    let s = key.as_str()?;
    if crate::vm::is_canonical_numeric(s) {
        s.parse::<f64>().ok()
    } else {
        None
    }
}

/// Integer-indexed exotic [[DefineOwnProperty]] for a TypedArray element index.
fn define_typed_array_index(
    vm: &mut Vm,
    obj: &JsObject,
    n: f64,
    d: &PropDesc,
    throw_on_fail: bool,
) -> Result<bool, Value> {
    let fail = |vm: &Vm| -> Result<bool, Value> {
        if throw_on_fail {
            Err(vm.throw_type("Cannot redefine typed array index"))
        } else {
            Ok(false)
        }
    };
    if !vm.ta_valid_index(obj, n)
        || d.configurable == Some(false)
        || d.enumerable == Some(false)
        || d.is_accessor()
        || d.writable == Some(false)
    {
        return fail(vm);
    }
    if let Some(v) = d.value.clone() {
        vm.ta_write(obj, n as usize, &v)?;
    }
    Ok(true)
}

/// `CreateDataPropertyOrThrow(O, ToString(idx), V)` specialized for integer
/// keys — how every array-producing builtin (map/filter/from/...) fills its
/// result. For a plain dense array with no reified props, an in-bounds write
/// (including a HOLE fill: [[DefineOwnProperty]] never consults the
/// prototype, the receiver is extensible, and an in-bounds index leaves
/// `length` untouched — so defining over an absent slot IS the plain dense
/// store; `ArrayCreate(len)`-pre-sized results like map's land here) or an
/// exact append IS the defined default data property; anything else (gaps,
/// proxies, frozen/sealed, shadowed) takes the spec path.
pub(crate) fn create_data_index(
    vm: &mut Vm,
    obj: &JsObject,
    idx: u32,
    value: Value,
) -> Result<(), Value> {
    {
        let mut b = obj.borrow_mut();
        if b.extensible && b.own_is_empty() {
            if let Internal::Array(arr) = &mut b.internal {
                let i = idx as usize;
                match i.cmp(&arr.len()) {
                    std::cmp::Ordering::Less => {
                        arr[i] = value;
                        return Ok(());
                    }
                    std::cmp::Ordering::Equal => {
                        if i < crate::value::MAX_DENSE_ARRAY {
                            arr.push(value);
                            return Ok(());
                        }
                    }
                    std::cmp::Ordering::Greater => {}
                }
            }
        }
    }
    create_data_property_or_throw(vm, obj, &PropertyKey::from_index(idx), value)
}

/// `CreateDataPropertyOrThrow(O, P, V)`: define a default data property (all
/// attributes true) via [[DefineOwnProperty]], throwing TypeError if it fails.
pub(crate) fn create_data_property_or_throw(
    vm: &mut Vm,
    obj: &JsObject,
    key: &PropertyKey,
    value: Value,
) -> Result<(), Value> {
    let ok = if vm.is_proxy(obj) {
        let desc = vm.new_object();
        vm.set_prop(&Value::Object(desc), &PropertyKey::str("value"), value)?;
        let t = Value::Bool(true);
        vm.set_prop(
            &Value::Object(desc),
            &PropertyKey::str("writable"),
            t.clone(),
        )?;
        vm.set_prop(
            &Value::Object(desc),
            &PropertyKey::str("enumerable"),
            t.clone(),
        )?;
        vm.set_prop(&Value::Object(desc), &PropertyKey::str("configurable"), t)?;
        vm.proxy_define_property(obj, key, Value::Object(desc))?
    } else {
        let d = PropDesc {
            value: Some(value),
            writable: Some(true),
            enumerable: Some(true),
            configurable: Some(true),
            ..Default::default()
        };
        define_own_property(vm, obj, key, &d, false)?
    };
    if !ok {
        return Err(vm.throw_type("Cannot create property"));
    }
    Ok(())
}

/// Merge a partial descriptor `d` onto an existing `Property`.
fn merge_descriptor(current: &Property, d: &PropDesc) -> Property {
    let enumerable = d.enumerable.unwrap_or(current.enumerable);
    let configurable = d.configurable.unwrap_or(current.configurable);

    let (kind, writable) = if d.is_accessor() {
        // Result is an accessor; keep current accessor fields when absent, but
        // if current was a data property those default to undefined.
        let (cur_get, cur_set) = match &current.kind {
            PropertyKind::Accessor(acc) => (acc.get, acc.set),
            _ => (None, None),
        };
        let get = if d.has_get {
            d.get.as_ref().and_then(crate::value::accessor_fn)
        } else {
            cur_get
        };
        let set = if d.has_set {
            d.set.as_ref().and_then(crate::value::accessor_fn)
        } else {
            cur_set
        };
        (PropertyKind::accessor(get, set), false)
    } else if d.is_data() {
        // Result is a data property.
        let (cur_val, cur_writable) = match &current.kind {
            PropertyKind::Data { value } => (value.clone(), current.writable),
            // Converting accessor -> data: absent value/writable default to
            // undefined/false.
            _ => (Value::Undefined, false),
        };
        (
            PropertyKind::Data {
                value: d.value.clone().unwrap_or(cur_val),
            },
            d.writable.unwrap_or(cur_writable),
        )
    } else {
        // Generic: keep current kind unchanged.
        (current.kind.clone(), current.writable)
    };

    Property {
        kind,
        writable,
        enumerable,
        configurable,
    }
}

/// Write a fully-formed `Property` into an object, routing array index/length
/// writes through the dense backing store when possible.
fn store_property(
    vm: &mut Vm,
    obj: &JsObject,
    key: &PropertyKey,
    prop: Property,
    is_array: bool,
) -> Result<(), Value> {
    if is_array {
        // Array length: a plain writable data length just resizes the backing
        // store; a non-default attribute set is recorded in props as a marker.
        if key.is_str("length") {
            if let PropertyKind::Data { value } = &prop.kind {
                let n = vm.to_number(value)?;
                let len = n as u32;
                if (len as f64) != n || n < 0.0 {
                    return Err(vm.throw_range("Invalid array length"));
                }
                // Resize the dense store, drop the index properties at or past
                // the new length, and record the length/writable state (a
                // length past the dense ceiling keeps a sparse tail).
                obj.borrow_mut().array_set_length(len, prop.writable);
                return Ok(());
            }
        }
        // Array index with a plain default data descriptor -> dense store. A
        // non-default attribute set falls through to be reified into `props`
        // below; vm.rs get/set/delete consult that entry, shadowing the dense slot.
        if let Some(index) = key.array_index() {
            if let PropertyKind::Data { value } = &prop.kind {
                if prop.writable
                    && prop.enumerable
                    && prop.configurable
                    && (index as usize) < crate::value::MAX_DENSE_ARRAY
                {
                    let idx = index as usize;
                    let mut b = obj.borrow_mut();
                    let is_arr = matches!(b.internal, Internal::Array(_));
                    if is_arr {
                        if let Internal::Array(arr) = &mut b.internal {
                            if idx >= arr.len() {
                                // Growing past length introduces HOLES at the
                                // intermediate indices (absent, not undefined).
                                arr.resize(idx + 1, Value::Hole);
                            }
                            arr[idx] = value.clone();
                        }
                        b.own_remove(key);
                        b.array_grow_length(index + 1);
                        return Ok(());
                    }
                }
            }
        }
    }
    // Array exotic [[DefineOwnProperty]]: defining an own index property at or
    // past `length` must update `length` to index+1. Below the dense ceiling
    // the backing vec grows with holes so `length == arr.len()` still holds;
    // past it the property IS the element (the sparse tail) and only `length`
    // moves. Either way the `props` entry inserted below wins at this index.
    if is_array {
        if let Some(index) = key.array_index() {
            let idx = index as usize;
            let mut b = obj.borrow_mut();
            if idx < crate::value::MAX_DENSE_ARRAY {
                if let Internal::Array(arr) = &mut b.internal {
                    if idx >= arr.len() {
                        arr.resize(idx + 1, Value::Hole);
                    }
                }
            }
            b.own_insert(key.clone(), prop);
            b.array_grow_length(index.saturating_add(1));
            return Ok(());
        }
    }
    obj.borrow_mut().own_insert(key.clone(), prop);
    Ok(())
}

/// `Object.prototype.hasOwnProperty` for a plain object asked about a
/// string key — the guard of every `for (k in o)` copy loop — which has
/// nothing to convert and no exotic own property to consider: the answer
/// is one probe of its own keys. `None` for any other receiver or key,
/// which the full algorithm answers.
#[inline(always)]
pub(crate) fn has_own_plain(vm: &mut Vm, this: &Value, args: &[Value]) -> Option<bool> {
    if let (Value::Object(o), Some(Value::String(s))) = (this, args.first()) {
        let b = o.borrow();
        if matches!(b.internal, Internal::Ordinary) {
            return Some(match b.own_shape() {
                Some(shape) => vm.find_str(shape, s).is_some(),
                None => b.own_contains_key(&crate::value::StrKey(s)),
            });
        }
    }
    None
}

fn install_object(vm: &mut Vm) {
    let proto = vm.realm.object_proto;

    vm.define_method(&proto, "hasOwnProperty", 1, |vm, this, args| {
        if let Some(has) = has_own_plain(vm, &this, args) {
            return Ok(Value::Bool(has));
        }
        let key = vm.to_property_key(&arg(args, 0))?;
        let o = this_object(vm, &this)?;
        // A Proxy receiver dispatches [[GetOwnProperty]] (the trap, or the
        // target's own property when there is none).
        if vm.is_proxy(&o) {
            let desc = vm.proxy_get_own_descriptor(&o, &key)?;
            return Ok(Value::Bool(matches!(desc, Value::Object(_))));
        }
        ns_tdz_check(vm, &o, &key)?;
        let has = own_property_exists(&o, &key);
        Ok(Value::Bool(has))
    });
    vm.set_native_kind(&proto, "hasOwnProperty", NativeKind::HasOwnProperty);

    vm.define_method(&proto, "isPrototypeOf", 1, |vm, this, args| {
        // A non-object argument returns false BEFORE ToObject(this) (so a
        // nullish receiver with a primitive arg does not throw); an object
        // argument with a nullish receiver does throw via ToObject.
        let v = arg(args, 0);
        if !matches!(v, Value::Object(_)) {
            return Ok(Value::Bool(false));
        }
        let target = this_object(vm, &this)?;
        let mut cur = v;
        // Walk the chain via [[GetPrototypeOf]] so a proxy in the chain
        // consults its trap (its own `proto` is None).
        loop {
            let proto = match &cur {
                Value::Object(o) => vm.proxy_or_ordinary_get_prototype_of(&o.clone())?,
                _ => return Ok(Value::Bool(false)),
            };
            match proto {
                Value::Object(p) => {
                    if p.same(&target) {
                        return Ok(Value::Bool(true));
                    }
                    cur = Value::Object(p);
                }
                _ => return Ok(Value::Bool(false)),
            }
        }
    });

    vm.define_method(&proto, "propertyIsEnumerable", 1, |vm, this, args| {
        let key = vm.to_property_key(&arg(args, 0))?;
        let o = this_object(vm, &this)?;
        // A Proxy receiver dispatches [[GetOwnProperty]].
        if vm.is_proxy(&o) {
            let desc = vm.proxy_get_own_descriptor(&o, &key)?;
            if matches!(&desc, Value::Object(_)) {
                let e = vm.get_prop(&desc, &PropertyKey::str("enumerable"))?;
                return Ok(Value::Bool(vm.to_boolean(&e)));
            }
            return Ok(Value::Bool(false));
        }
        ns_tdz_check(vm, &o, &key)?;
        let b = o.borrow();
        let e = match b.own_get(&key) {
            Some(p) => p.enumerable,
            None => match &b.internal {
                Internal::Array(arr) => key
                    .array_index()
                    .and_then(|i| arr.get(i as usize))
                    .map(|v| !matches!(v, Value::Hole))
                    .unwrap_or(false),
                Internal::StringObj(s) => key
                    .array_index()
                    .map(|i| (i as usize) < s.len_utf16())
                    .unwrap_or(false),
                // Module Namespace exports are {enumerable: true} data props.
                Internal::ModuleNamespace(ns) => match &key {
                    PropertyKey::Str(s) => ns.exports.contains_key(s),
                    PropertyKey::Sym(_) => false,
                },
                _ => false,
            },
        };
        Ok(Value::Bool(e))
    });

    vm.define_method(&proto, "valueOf", 0, |vm, this, _args| {
        Ok(Value::Object(this_object(vm, &this)?))
    });

    // Annex B legacy accessor helpers.
    vm.define_method(&proto, "__defineGetter__", 2, |vm, this, args| {
        let o = this_object(vm, &this)?;
        let getter = arg(args, 1);
        if !vm.is_callable(&getter) {
            return Err(vm.throw_type("Object.prototype.__defineGetter__: Expecting function"));
        }
        let key = vm.to_property_key(&arg(args, 0))?;
        // Spec: DefinePropertyOrThrow(O, key, {[[Get]]: getter,
        // [[Enumerable]]: true, [[Configurable]]: true}). The partial descriptor
        // has no [[Set]] field, so an existing setter is preserved.
        define_accessor_or_throw(vm, &o, key, getter, true)?;
        Ok(Value::Undefined)
    });
    vm.define_method(&proto, "__defineSetter__", 2, |vm, this, args| {
        let o = this_object(vm, &this)?;
        let setter = arg(args, 1);
        if !vm.is_callable(&setter) {
            return Err(vm.throw_type("Object.prototype.__defineSetter__: Expecting function"));
        }
        let key = vm.to_property_key(&arg(args, 0))?;
        // Spec: DefinePropertyOrThrow(O, key, {[[Set]]: setter,
        // [[Enumerable]]: true, [[Configurable]]: true}). No [[Get]] field, so an
        // existing getter is preserved.
        define_accessor_or_throw(vm, &o, key, setter, false)?;
        Ok(Value::Undefined)
    });
    vm.define_method(&proto, "__lookupGetter__", 1, |vm, this, args| {
        let o = this_object(vm, &this)?;
        let key = vm.to_property_key(&arg(args, 0))?;
        lookup_accessor(vm, &o, &key, true)
    });
    vm.define_method(&proto, "__lookupSetter__", 1, |vm, this, args| {
        let o = this_object(vm, &this)?;
        let key = vm.to_property_key(&arg(args, 0))?;
        lookup_accessor(vm, &o, &key, false)
    });

    // Annex B: Object.prototype.__proto__ is a (non-enumerable, configurable)
    // accessor backing the object's [[Prototype]].
    let proto_get = vm.new_native("get __proto__", 0, |vm, this, _args| {
        let o = vm.to_object(&this)?;
        if vm.is_proxy(&o) {
            return vm.proxy_get_prototype_of(&o);
        }
        let proto = o.borrow().proto;
        Ok(match proto {
            Some(p) => Value::Object(p),
            None => Value::Null,
        })
    });
    let proto_set = vm.new_native("set __proto__", 1, |vm, this, args| {
        // RequireObjectCoercible(this).
        if this.is_nullish() {
            return Err(vm.throw_type("Object.prototype.__proto__ called on null or undefined"));
        }
        let proto = match arg(args, 0) {
            Value::Object(p) => Some(p),
            Value::Null => None,
            // Neither Object nor Null: per spec, return undefined (a no-op).
            _ => return Ok(Value::Undefined),
        };
        if let Value::Object(o) = &this {
            if !object_set_prototype_of(vm, o, proto)? {
                return Err(vm.throw_type("Object.prototype.__proto__: cannot set prototype"));
            }
        }
        Ok(Value::Undefined)
    });
    proto.borrow_mut().own_insert(
        PropertyKey::str("__proto__"),
        Property {
            kind: PropertyKind::accessor(Some(proto_get), Some(proto_set)),
            writable: false,
            enumerable: false,
            configurable: true,
        },
    );

    // Object.prototype.toString honoring a string-valued Symbol.toStringTag
    // (spec 20.1.3.6). For null/undefined this returns the fixed tags.
    vm.define_method(&proto, "toString", 0, |vm, this, _args| {
        object_to_string(vm, &this)
    });
    // toLocaleString defers to this.toString().
    vm.define_method(&proto, "toLocaleString", 0, |vm, this, _args| {
        let f = vm.get_prop(&this, &PropertyKey::str("toString"))?;
        vm.call(f, this, &[])
    });

    // Object constructor.
    let ctor_cell: crate::gc::Rooted<std::cell::OnceCell<JsObject>> =
        crate::gc::Rooted::new(std::cell::OnceCell::new());
    let cc = ctor_cell.share();
    let ctor = vm.new_native_ctor(
        "Object",
        1,
        |vm, _this, args| {
            let v = arg(args, 0);
            if v.is_nullish() {
                Ok(Value::Object(vm.new_object()))
            } else {
                Ok(Value::Object(vm.to_object(&v)?))
            }
        },
        move |vm, _this, args| {
            // Spec step 1: when NewTarget is neither undefined nor the Object
            // constructor itself (a `class X extends Object` super() call, or
            // Reflect.construct with a different target), the argument is
            // IGNORED and a fresh ordinary object is created from
            // NewTarget.prototype.
            let subclassed = match (&vm.native_new_target, cc.get()) {
                (Some(Value::Object(nt)), Some(me)) => !nt.same(me),
                _ => false,
            };
            if subclassed {
                return Ok(Value::Object(vm.new_object()));
            }
            let v = arg(args, 0);
            if v.is_nullish() {
                Ok(Value::Object(vm.new_object()))
            } else {
                Ok(Value::Object(vm.to_object(&v)?))
            }
        },
    );
    let _ = ctor_cell.set(ctor);
    vm.install_ctor("Object", &ctor, &proto);

    vm.define_method(&ctor, "keys", 1, |vm, _t, args| {
        // An ordinary object whose shape lists its keys in order: the
        // keys go straight into the new array's elements.
        if let Some(Value::Object(o)) = args.first() {
            if let Some(keys) = vm.plain_enumerable_key_values(o) {
                return Ok(Value::Object(vm.new_array(keys)));
            }
        }
        let o = vm.to_object(&arg(args, 0))?;
        let keys: Vec<Value> = enumerable_own_strings_dyn(vm, &o)?
            .into_iter()
            .map(Value::String)
            .collect();
        Ok(Value::Object(vm.new_array(keys)))
    });
    vm.define_method(&ctor, "values", 1, |vm, _t, args| {
        let o = vm.to_object(&arg(args, 0))?;
        // EnumerableOwnProperties: per key, [[GetOwnProperty]] then (if
        // enumerable) [[Get]], interleaved — observable through a Proxy.
        let keys = vm.own_property_keys(&o)?;
        let mut out = Vec::new();
        for k in keys {
            if !matches!(k, PropertyKey::Str(_)) {
                continue;
            }
            if vm.own_key_enumerable(&o, &k)? {
                out.push(vm.get_prop(&Value::Object(o), &k)?);
            }
        }
        Ok(Value::Object(vm.new_array(out)))
    });
    vm.define_method(&ctor, "entries", 1, |vm, _t, args| {
        let o = vm.to_object(&arg(args, 0))?;
        let keys = vm.own_property_keys(&o)?;
        let mut out = Vec::new();
        for k in keys {
            let ks = match &k {
                PropertyKey::Str(s) => s.clone(),
                _ => continue,
            };
            if vm.own_key_enumerable(&o, &k)? {
                let val = vm.get_prop(&Value::Object(o), &k)?;
                out.push(Value::Object(vm.new_array(vec![Value::String(ks), val])));
            }
        }
        Ok(Value::Object(vm.new_array(out)))
    });
    vm.define_method(&ctor, "groupBy", 2, |vm, _t, args| {
        let items = arg(args, 0);
        let cb = arg(args, 1);
        if items.is_nullish() {
            return Err(vm.throw_type("Object.groupBy called on null or undefined"));
        }
        if !vm.is_callable(&cb) {
            return Err(vm.throw_type("Object.groupBy callback is not a function"));
        }
        // Group elements by `ToPropertyKey(callback(value, index))`, preserving
        // first-seen key order and per-group element order.
        let values = vm.iterate_to_vec(&items)?;
        let mut groups: indexmap::IndexMap<PropertyKey, Vec<Value>> = indexmap::IndexMap::new();
        for (i, v) in values.into_iter().enumerate() {
            let key_v = vm.call(
                cb.clone(),
                Value::Undefined,
                &[v.clone(), Value::Number(i as f64)],
            )?;
            let key = vm.to_property_key(&key_v)?;
            groups.entry(key).or_default().push(v);
        }
        // Result is a null-prototype object; each group's elements become an Array.
        let obj = vm.alloc_ordinary(None);
        for (key, elements) in groups {
            let arr = vm.new_array(elements);
            obj.borrow_mut()
                .own_insert(key, Property::data(Value::Object(arr)));
        }
        Ok(Value::Object(obj))
    });
    vm.define_method(&ctor, "assign", 2, |vm, _t, args| {
        let target = vm.to_object(&arg(args, 0))?;
        for src in &args[1.min(args.len())..] {
            if src.is_nullish() {
                continue;
            }
            let so = vm.to_object(src)?;
            // Copy every enumerable own key (string and symbol), invoking
            // getters on the source and setters on the target. Proxy-aware.
            // A plain source's keys are its shape's plan, read in place.
            let plan = vm.plain_enumerable_keys(&so);
            let listed;
            let keys: &[PropertyKey] = match &plan {
                Some(plan) => plan,
                None => {
                    listed = vm.enumerable_own_keys_dyn(&so)?;
                    &listed
                }
            };
            for k in keys {
                // Object.assign uses Set(target, key, value, true): a failed
                // write (read-only / non-extensible target) throws a TypeError.
                match k {
                    // `target[name] = source[name]` in strict code is the
                    // same [[Get]] and [[Set]], and goes through the
                    // computed-key paths: one probe of a plain source, and
                    // the cached shape step for a key the target gains.
                    PropertyKey::Str(name) => {
                        let name = Value::String(name.clone());
                        let val = vm.elem_get(&Value::Object(so), &name)?;
                        vm.elem_set(&Value::Object(target), &name, val, true)?;
                    }
                    PropertyKey::Sym(_) => {
                        let val = vm.get_prop(&Value::Object(so), k)?;
                        vm.set_prop_strict(&Value::Object(target), k, val)?;
                    }
                }
            }
        }
        Ok(Value::Object(target))
    });
    vm.define_method(&ctor, "freeze", 1, |vm, _t, args| {
        if let Value::Object(o) = arg(args, 0) {
            set_integrity_level(vm, &o, true)?;
            return Ok(Value::Object(o));
        }
        Ok(arg(args, 0))
    });
    vm.define_method(&ctor, "isFrozen", 1, |vm, _t, args| match arg(args, 0) {
        Value::Object(o) => Ok(Value::Bool(test_integrity_level(vm, &o, true)?)),
        _ => Ok(Value::Bool(true)),
    });
    vm.define_method(&ctor, "preventExtensions", 1, |vm, _t, args| {
        if let Value::Object(o) = arg(args, 0) {
            // Object.preventExtensions throws if [[PreventExtensions]]
            // reports failure (a trap returning false, or a typed array
            // whose length can still change).
            let ok = if vm.is_proxy(&o) {
                vm.proxy_prevent_extensions(&o)?
            } else {
                ordinary_prevent_extensions(&o)
            };
            if !ok {
                return Err(vm.throw_type("Object.preventExtensions failed"));
            }
            return Ok(Value::Object(o));
        }
        Ok(arg(args, 0))
    });
    vm.define_method(&ctor, "isExtensible", 1, |vm, _t, args| {
        match arg(args, 0) {
            Value::Object(o) if vm.is_proxy(&o) => Ok(Value::Bool(vm.proxy_is_extensible(&o)?)),
            Value::Object(o) => Ok(Value::Bool(o.borrow().extensible)),
            _ => Ok(Value::Bool(false)),
        }
    });
    vm.define_method(&ctor, "create", 2, |vm, _t, args| {
        let proto = match arg(args, 0) {
            Value::Object(o) => Some(o),
            Value::Null => None,
            _ => return Err(vm.throw_type("Object prototype may only be an Object or null")),
        };
        let obj = vm.alloc_ordinary(proto);
        let props = arg(args, 1);
        if !props.is_undefined() {
            define_properties(vm, &obj, &props)?;
        }
        Ok(Value::Object(obj))
    });
    vm.define_method(&ctor, "getPrototypeOf", 1, |vm, _t, args| {
        let o = vm.to_object(&arg(args, 0))?;
        if vm.is_proxy(&o) {
            return vm.proxy_get_prototype_of(&o);
        }
        let proto = o.borrow().proto;
        Ok(match proto {
            Some(p) => Value::Object(p),
            None => Value::Null,
        })
    });
    vm.define_method(&ctor, "setPrototypeOf", 2, |vm, _t, args| {
        let v = arg(args, 0);
        // RequireObjectCoercible(O).
        if v.is_nullish() {
            return Err(vm.throw_type("Object.setPrototypeOf called on null or undefined"));
        }
        let proto = match arg(args, 1) {
            Value::Object(p) => Some(p),
            Value::Null => None,
            _ => return Err(vm.throw_type("Object prototype may only be an Object or null")),
        };
        if let Value::Object(o) = &v {
            if !object_set_prototype_of(vm, o, proto)? {
                return Err(vm.throw_type("Object.setPrototypeOf: cannot set prototype"));
            }
        }
        Ok(v)
    });
    vm.define_method(&ctor, "defineProperty", 3, |vm, _t, args| {
        let o = match arg(args, 0) {
            Value::Object(o) => o,
            _ => return Err(vm.throw_type("Object.defineProperty called on non-object")),
        };
        let key = vm.to_property_key(&arg(args, 1))?;
        let desc = arg(args, 2);
        if vm.is_proxy(&o) {
            // Validate the descriptor shape, then dispatch the trap with the raw
            // attributes object.
            to_property_descriptor(vm, &desc)?;
            if !vm.proxy_define_property(&o, &key, desc)? {
                return Err(vm.throw_type("proxy defineProperty trap returned falsish"));
            }
            return Ok(Value::Object(o));
        }
        let d = to_property_descriptor(vm, &desc)?;
        define_own_property(vm, &o, &key, &d, true)?;
        Ok(Value::Object(o))
    });
    vm.define_method(&ctor, "defineProperties", 2, |vm, _t, args| {
        let o = match arg(args, 0) {
            Value::Object(o) => o,
            _ => return Err(vm.throw_type("Object.defineProperties called on non-object")),
        };
        define_properties(vm, &o, &arg(args, 1))?;
        Ok(Value::Object(o))
    });
    vm.define_method(&ctor, "getOwnPropertyNames", 1, |vm, _t, args| {
        let o = vm.to_object(&arg(args, 0))?;
        let names: Vec<Value> = vm
            .own_property_keys(&o)?
            .into_iter()
            .filter_map(|k| match k {
                PropertyKey::Str(s) => Some(Value::String(s)),
                PropertyKey::Sym(_) => None,
            })
            .collect();
        Ok(Value::Object(vm.new_array(names)))
    });
    vm.define_method(&ctor, "getOwnPropertyDescriptor", 2, |vm, _t, args| {
        let o = vm.to_object(&arg(args, 0))?;
        let key = vm.to_property_key(&arg(args, 1))?;
        if vm.is_proxy(&o) {
            return vm.proxy_get_own_descriptor(&o, &key);
        }
        super::materialize_lazy_for_key(vm, &o, &key);
        ns_tdz_check(vm, &o, &key)?;
        let prop = own_property_descriptor(vm, &o, &key);
        match prop {
            None => Ok(Value::Undefined),
            Some(p) => Ok(descriptor_to_object(vm, &p)),
        }
    });
    vm.define_method(&ctor, "fromEntries", 1, |vm, _t, args| {
        // RequireObjectCoercible.
        if arg(args, 0).is_nullish() {
            return Err(vm.throw_type("Object.fromEntries requires an iterable"));
        }
        let obj = vm.new_object();
        // Iterate lazily and process each entry as it is produced (the spec's
        // observable order). On any error while handling an entry, the iterator
        // is closed before the error propagates.
        let iter = vm.get_iterator(&arg(args, 0))?;
        loop {
            let item = match vm.iterator_step(&iter)? {
                Some(v) => v,
                None => break,
            };
            // Each step's body is fallible; close the iterator on error.
            let handle = (|vm: &mut Vm| -> Result<(), Value> {
                if !matches!(item, Value::Object(_)) {
                    return Err(vm.throw_type("Iterator value is not an entry object"));
                }
                let k = vm.get_prop(&item, &PropertyKey::from_index(0))?;
                let v = vm.get_prop(&item, &PropertyKey::from_index(1))?;
                let key = vm.to_property_key(&k)?;
                let d = PropDesc {
                    value: Some(v),
                    writable: Some(true),
                    enumerable: Some(true),
                    configurable: Some(true),
                    ..Default::default()
                };
                define_own_property(vm, &obj, &key, &d, true)?;
                Ok(())
            })(vm);
            if let Err(e) = handle {
                let _ = vm.iterator_close(&iter);
                return Err(e);
            }
        }
        Ok(Value::Object(obj))
    });
    vm.define_method(&ctor, "is", 2, |_vm, _t, args| {
        let undef = Value::Undefined;
        let a = args.first().unwrap_or(&undef);
        let b = args.get(1).unwrap_or(&undef);
        Ok(Value::Bool(same_value(a, b)))
    });
}

fn install_object_extra(vm: &mut Vm) {
    let ctor = match vm.get_prop(&Value::Object(vm.realm.global), &PropertyKey::str("Object")) {
        Ok(Value::Object(o)) => o,
        _ => return,
    };
    vm.define_method(&ctor, "getOwnPropertyDescriptors", 1, |vm, _t, args| {
        let o = vm.to_object(&arg(args, 0))?;
        super::materialize_all_lazy(vm, &o);
        let result = vm.new_object();
        // Spec order: one [[OwnPropertyKeys]], then one [[GetOwnProperty]] per
        // key — both through Proxy traps when `o` is a proxy. A key the
        // ownKeys trap reported but [[GetOwnProperty]] says is absent is
        // skipped, not defined as `undefined`.
        let is_proxy = vm.is_proxy(&o);
        for key in vm.own_property_keys(&o)? {
            let desc = if is_proxy {
                vm.proxy_get_own_descriptor(&o, &key)?
            } else {
                ns_tdz_check(vm, &o, &key)?;
                match own_property_descriptor(vm, &o, &key) {
                    Some(p) => descriptor_to_object(vm, &p),
                    None => Value::Undefined,
                }
            };
            if !desc.is_undefined() {
                result.borrow_mut().own_insert(key, Property::data(desc));
            }
        }
        Ok(Value::Object(result))
    });
    vm.define_method(&ctor, "getOwnPropertySymbols", 1, |vm, _t, args| {
        let o = vm.to_object(&arg(args, 0))?;
        let syms: Vec<Value> = vm
            .own_property_keys(&o)?
            .into_iter()
            .filter_map(|k| match k {
                PropertyKey::Sym(s) => Some(Value::Symbol(s)),
                PropertyKey::Str(_) => None,
            })
            .collect();
        Ok(Value::Object(vm.new_array(syms)))
    });
    vm.define_method(&ctor, "seal", 1, |vm, _t, args| {
        if let Value::Object(o) = arg(args, 0) {
            set_integrity_level(vm, &o, false)?;
            return Ok(Value::Object(o));
        }
        Ok(arg(args, 0))
    });
    vm.define_method(&ctor, "isSealed", 1, |vm, _t, args| match arg(args, 0) {
        Value::Object(o) => Ok(Value::Bool(test_integrity_level(vm, &o, false)?)),
        _ => Ok(Value::Bool(true)),
    });
    vm.define_method(&ctor, "hasOwn", 2, |vm, _t, args| {
        let o = vm.to_object(&arg(args, 0))?;
        let key = vm.to_property_key(&arg(args, 1))?;
        // A Proxy dispatches [[GetOwnProperty]] (the trap, or the target's
        // own property when there is none) — same as hasOwnProperty above.
        if vm.is_proxy(&o) {
            let desc = vm.proxy_get_own_descriptor(&o, &key)?;
            return Ok(Value::Bool(matches!(desc, Value::Object(_))));
        }
        ns_tdz_check(vm, &o, &key)?;
        Ok(Value::Bool(own_property_exists(&o, &key)))
    });
}

/// Ordinary (non-proxy) [[PreventExtensions]]. A typed array that is not
/// fixed-length — length-tracking, or any view over a resizable buffer —
/// refuses (spec 10.4.5.2: its index set can still change), so `freeze` /
/// `seal` / `preventExtensions` on it fail.
pub(crate) fn ordinary_prevent_extensions(o: &JsObject) -> bool {
    let refuses = match &o.borrow().internal {
        Internal::TypedArray(td) => {
            td.length_tracking
                || td
                    .buffer
                    .borrow()
                    .own_contains_key(&PropertyKey::str(crate::typed_array::ARRAY_BUFFER_MAX_SLOT))
        }
        _ => false,
    };
    if refuses {
        return false;
    }
    o.borrow_mut().extensible = false;
    true
}

/// SetIntegrityLevel (spec 7.3.16): [[PreventExtensions]] — through Proxy
/// traps, TypeError when it reports failure — then one DefinePropertyOrThrow
/// per own key, in [[OwnPropertyKeys]] order: `{configurable: false}` for
/// sealing, plus `{writable: false}` for frozen DATA keys.
pub(crate) fn set_integrity_level(vm: &mut Vm, o: &JsObject, frozen: bool) -> Result<(), Value> {
    // Freezing/sealing the global must lock the REAL bindings, not the lazy
    // stubs (which could otherwise never self-replace afterwards).
    super::materialize_all_lazy(vm, o);
    let ok = if vm.is_proxy(o) {
        vm.proxy_prevent_extensions(o)?
    } else {
        ordinary_prevent_extensions(o)
    };
    if !ok {
        return Err(vm.throw_type("preventExtensions trap returned falsish"));
    }
    let keys = vm.own_property_keys(o)?;
    let is_proxy = vm.is_proxy(o);
    for k in keys {
        // The key's CURRENT shape decides the descriptor (a frozen accessor
        // keeps its get/set; only data keys lose writability). An absent key
        // (e.g. a lying proxy ownKeys) is skipped.
        let cur_accessor = if is_proxy {
            let desc = vm.proxy_get_own_descriptor(o, &k)?;
            if desc.is_undefined() {
                continue;
            }
            let g = vm.get_prop(&desc, &PropertyKey::str("get"))?;
            let st = vm.get_prop(&desc, &PropertyKey::str("set"))?;
            !g.is_undefined() || !st.is_undefined()
        } else {
            match own_property_descriptor(vm, o, &k) {
                None => continue,
                Some(p) => {
                    // Skip keys already at the target level — notably the
                    // synthesized exotic slots (string-object indices) that
                    // are born non-writable/non-configurable and which the
                    // ordinary define path cannot see.
                    let already = !p.configurable
                        && match &p.kind {
                            PropertyKind::Accessor(_) => true,
                            PropertyKind::Data { .. } => !frozen || !p.writable,
                        };
                    if already {
                        continue;
                    }
                    matches!(p.kind, PropertyKind::Accessor(_))
                }
            }
        };
        let d = PropDesc {
            value: None,
            writable: if frozen && !cur_accessor {
                Some(false)
            } else {
                None
            },
            get: None,
            set: None,
            has_get: false,
            has_set: false,
            enumerable: None,
            configurable: Some(false),
        };
        if is_proxy {
            let dv = vm.new_object();
            let dvv = Value::Object(dv);
            if let Some(w) = d.writable {
                vm.set_prop(&dvv, &PropertyKey::str("writable"), Value::Bool(w))?;
            }
            vm.set_prop(&dvv, &PropertyKey::str("configurable"), Value::Bool(false))?;
            if !vm.proxy_define_property(o, &k, dvv)? {
                return Err(vm.throw_type("defineProperty trap returned falsish"));
            }
        } else {
            define_own_property(vm, o, &k, &d, true)?;
        }
    }
    // An array's `length` is an own property the key walk above doesn't
    // surface (it is derived, not stored in `props` until reified). Reify
    // its integrity marker so freeze makes it non-writable and seal makes it
    // non-configurable, matching `length`'s appearance in [[OwnPropertyKeys]].
    if !is_proxy {
        let mut b = o.borrow_mut();
        if b.is_array() {
            let len = b.array_length() as f64;
            let cur_writable = b
                .own_get(&PropertyKey::str("length"))
                .map(|p| p.writable)
                .unwrap_or(true);
            b.own_insert(
                PropertyKey::str("length"),
                Property {
                    kind: PropertyKind::Data {
                        value: Value::Number(len),
                    },
                    writable: cur_writable && !frozen,
                    enumerable: false,
                    configurable: false,
                },
            );
        }
    }
    Ok(())
}

/// TestIntegrityLevel (spec 7.3.17): extensible objects fail; otherwise every
/// own key must be non-configurable (and, for `frozen`, data keys
/// non-writable).
fn test_integrity_level(vm: &mut Vm, o: &JsObject, frozen: bool) -> Result<bool, Value> {
    super::materialize_all_lazy(vm, o);
    let extensible = if vm.is_proxy(o) {
        vm.proxy_is_extensible(o)?
    } else {
        o.borrow().extensible
    };
    if extensible {
        return Ok(false);
    }
    let is_proxy = vm.is_proxy(o);
    for k in vm.own_property_keys(o)? {
        if is_proxy {
            let desc = vm.proxy_get_own_descriptor(o, &k)?;
            if desc.is_undefined() {
                continue;
            }
            let c = vm.get_prop(&desc, &PropertyKey::str("configurable"))?;
            if vm.to_boolean(&c) {
                return Ok(false);
            }
            if frozen {
                let g = vm.get_prop(&desc, &PropertyKey::str("get"))?;
                let st = vm.get_prop(&desc, &PropertyKey::str("set"))?;
                if g.is_undefined() && st.is_undefined() {
                    let w = vm.get_prop(&desc, &PropertyKey::str("writable"))?;
                    if vm.to_boolean(&w) {
                        return Ok(false);
                    }
                }
            }
        } else if let Some(p) = own_property_descriptor(vm, o, &k) {
            if p.configurable {
                return Ok(false);
            }
            if frozen {
                if let PropertyKind::Data { .. } = &p.kind {
                    if p.writable {
                        return Ok(false);
                    }
                }
            }
        }
    }
    Ok(true)
}

/// Whether `o` has an own property `key` (string/symbol or array/string
/// exotic index/length).
/// `__lookupGetter__`/`__lookupSetter__`: walk the prototype chain; at the first
/// object that owns `key`, return its getter (`want_get`) or setter accessor —
/// or `undefined` if that own property is a data property.
fn lookup_accessor(
    vm: &mut Vm,
    o: &JsObject,
    key: &PropertyKey,
    want_get: bool,
) -> Result<Value, Value> {
    // `globalThis.__lookupGetter__("Date")` must answer `undefined` (a data
    // property), never a lazy section stub's internal getter.
    super::materialize_lazy_for_key(vm, o, key);
    let mut cur = Some(*o);
    while let Some(obj) = cur {
        // For a Proxy, [[GetOwnProperty]] and [[GetPrototypeOf]] dispatch to the
        // handler traps (which may throw — that propagates out).
        if vm.is_proxy(&obj) {
            let desc = vm.proxy_get_own_descriptor(&obj, key)?;
            if matches!(desc, Value::Object(_)) {
                let is_accessor = vm.has_prop(&desc, &PropertyKey::str("get"))?
                    || vm.has_prop(&desc, &PropertyKey::str("set"))?;
                if is_accessor {
                    let want = if want_get { "get" } else { "set" };
                    return vm.get_prop(&desc, &PropertyKey::str(want));
                }
                return Ok(Value::Undefined);
            }
            cur = match vm.proxy_get_prototype_of(&obj)? {
                Value::Object(p) => Some(p),
                _ => None,
            };
            continue;
        }
        let next = {
            let b = obj.borrow();
            if let Some(p) = b.own_get(key) {
                return Ok(match &p.kind {
                    PropertyKind::Accessor(acc) => {
                        let f = if want_get { acc.get } else { acc.set };
                        f.map_or(Value::Undefined, Value::Object)
                    }
                    PropertyKind::Data { .. } => Value::Undefined,
                });
            }
            b.proto
        };
        cur = next;
    }
    Ok(Value::Undefined)
}

/// `DefinePropertyOrThrow(O, key, {accessor, enumerable: true, configurable:
/// true})` for `__defineGetter__`/`__defineSetter__`. Dispatches to the Proxy
/// `defineProperty` trap when `o` is a proxy, otherwise the ordinary algorithm.
fn define_accessor_or_throw(
    vm: &mut Vm,
    o: &JsObject,
    key: PropertyKey,
    accessor: Value,
    want_get: bool,
) -> Result<(), Value> {
    if vm.is_proxy(o) {
        let attrs = vm.new_object();
        let av = Value::Object(attrs);
        let slot = if want_get { "get" } else { "set" };
        vm.set_prop(&av, &PropertyKey::str(slot), accessor)?;
        vm.set_prop(&av, &PropertyKey::str("enumerable"), Value::Bool(true))?;
        vm.set_prop(&av, &PropertyKey::str("configurable"), Value::Bool(true))?;
        if !vm.proxy_define_property(o, &key, av)? {
            return Err(vm.throw_type("Cannot redefine property"));
        }
        return Ok(());
    }
    let mut d = PropDesc {
        enumerable: Some(true),
        configurable: Some(true),
        ..PropDesc::default()
    };
    if want_get {
        d.get = Some(accessor);
        d.has_get = true;
    } else {
        d.set = Some(accessor);
        d.has_set = true;
    }
    define_own_property(vm, o, &key, &d, true)?;
    Ok(())
}

/// IsArray (spec 7.2.2): true for an Array exotic object, or a non-revoked
/// Proxy whose target is (transitively) an Array. Throws on a revoked Proxy.
/// `%Object.prototype.toString%` (20.1.3.6) as a callable intrinsic: shared by
/// the installed method and `Array.prototype.toString`'s non-callable-`join`
/// fallback (which must use the intrinsic even if the property was deleted).
pub(crate) fn object_to_string(vm: &mut Vm, this: &Value) -> Result<Value, Value> {
    match this {
        Value::Undefined => return Ok(Value::str("[object Undefined]")),
        Value::Null => return Ok(Value::str("[object Null]")),
        _ => {}
    }
    let o = vm.to_object(this)?;
    // Spec 20.1.3.6: IsArray (proxy-aware) → Callable → other internal slots.
    let builtin_tag = if is_array_exotic(vm, &o)? {
        "Array"
    } else if vm.is_callable(&Value::Object(o)) {
        "Function"
    } else if is_regexp(&Value::Object(o)) {
        "RegExp"
    } else {
        let b = o.borrow();
        match &b.internal {
            Internal::Error => "Error",
            Internal::Boolean(_) => "Boolean",
            Internal::Number(_) => "Number",
            Internal::StringObj(_) => "String",
            Internal::Date(_) => "Date",
            Internal::Arguments(_) => "Arguments",
            _ => "Object",
        }
    };
    let tag_sym = vm.realm.symbol_to_string_tag.clone();
    let tag_val = vm.get_prop(&Value::Object(o), &PropertyKey::Sym(tag_sym))?;
    let tag = match &tag_val {
        Value::String(s) => s.as_str().to_string(),
        _ => builtin_tag.to_string(),
    };
    Ok(Value::str(format!("[object {tag}]")))
}

pub(crate) fn is_array_exotic(vm: &Vm, o: &JsObject) -> Result<bool, Value> {
    let mut cur = *o;
    loop {
        let target = {
            let b = cur.borrow();
            match &b.internal {
                Internal::Array(_) => return Ok(true),
                Internal::Proxy(p) => {
                    if p.revoked {
                        return Err(vm.throw_type(
                            "Cannot perform 'IsArray' on a proxy that has been revoked",
                        ));
                    }
                    p.target
                }
                _ => return Ok(false),
            }
        };
        cur = target;
    }
}

/// Private-elements key for the constructor-name hint stashed when an object's
/// prototype is nulled. `Vm::next_private_id` counts up from zero, so no script
/// `PrivateName` can ever collide with it; the slot is engine-reachable only.
pub(crate) const CTOR_HINT_PRIVATE_ID: u64 = u64::MAX;

/// OrdinarySetPrototypeOf (spec 10.1.2): rejects (returns false) a no-op-failing
/// change on a non-extensible object, and rejects prototype cycles. Returns true
/// on success (and mutates `o`'s prototype).
pub(crate) fn ordinary_set_prototype_of(vm: &Vm, o: &JsObject, proto: Option<JsObject>) -> bool {
    let current = o.borrow().proto;
    let same = match (&proto, &current) {
        (None, None) => true,
        (Some(a), Some(b)) => a.same(b),
        _ => false,
    };
    if same {
        return true;
    }
    // %Object.prototype% is an immutable-prototype exotic object (spec
    // 10.4.7): its [[Prototype]] can only be "set" to its current value.
    if o.same(&vm.realm.object_proto) {
        return false;
    }
    if !o.borrow().extensible {
        return false;
    }
    // Walk the proposed chain looking for `o` itself (a cycle). Stop at a Proxy,
    // whose [[GetPrototypeOf]] is not the ordinary one.
    let mut p = proto;
    while let Some(pp) = p {
        if pp.same(o) {
            return false;
        }
        if vm.is_proxy(&pp) {
            break;
        }
        let next = pp.borrow().proto;
        p = next;
    }
    // V8's hidden classes remember which constructor made an object even after
    // its prototype is nulled — Node's util.inspect renders that as
    // `[Foo: null prototype]`. Approximate the slot by capturing the outgoing
    // prototype's own `constructor` name at the moment the prototype becomes
    // null, stashed in the script-unreachable private-elements list.
    if proto.is_none() {
        let hint = current.as_ref().and_then(|old| {
            let b = old.borrow();
            match &b.own_get(&PropertyKey::str("constructor"))?.kind {
                PropertyKind::Data {
                    value: Value::Object(ctor),
                    ..
                } if ctor.borrow().is_callable() => {
                    let cb = ctor.borrow();
                    match &cb.own_get(&PropertyKey::str("name"))?.kind {
                        PropertyKind::Data {
                            value: Value::String(name),
                            ..
                        } if !name.as_str().is_empty() => Some(name.clone()),
                        _ => None,
                    }
                }
                _ => None,
            }
        });
        if let Some(name) = hint {
            o.borrow_mut()
                .privates
                .get_or_insert_with(Default::default)
                .insert(
                    CTOR_HINT_PRIVATE_ID,
                    PrivateElement::Field(Value::String(name)),
                );
        }
    }
    o.borrow_mut().set_proto(proto);
    true
}

/// `O.[[SetPrototypeOf]](V)`: dispatches to the Proxy trap or the ordinary
/// algorithm. `proto` is the (already validated) Object-or-null prototype.
pub(crate) fn object_set_prototype_of(
    vm: &mut Vm,
    o: &JsObject,
    proto: Option<JsObject>,
) -> Result<bool, Value> {
    if vm.is_proxy(o) {
        let pv = proto.map(Value::Object).unwrap_or(Value::Null);
        return vm.proxy_set_prototype_of(o, pv);
    }
    Ok(ordinary_set_prototype_of(vm, o, proto))
}

/// EnumerableOwnPropertyNames (string keys): proxy-aware. For a Proxy it calls
/// `[[OwnPropertyKeys]]` (the trap) then `[[GetOwnProperty]]` (the trap) per key
/// to test enumerability; ordinary objects use the fast direct path.
fn enumerable_own_strings_dyn(vm: &mut Vm, o: &JsObject) -> Result<Vec<JsString>, Value> {
    if !vm.is_proxy(o) {
        // A namespace's per-key [[GetOwnProperty]] throws on a TDZ export.
        ns_tdz_check_all(vm, o)?;
        return Ok(vm.enumerable_own_string_keys(o));
    }
    let keys = vm.own_property_keys(o)?;
    let mut out = Vec::new();
    for k in keys {
        if let PropertyKey::Str(s) = &k {
            let desc = vm.proxy_get_own_descriptor(o, &k)?;
            let enumerable = match &desc {
                Value::Object(_) => {
                    let e = vm.get_prop(&desc, &PropertyKey::str("enumerable"))?;
                    vm.to_boolean(&e)
                }
                _ => false,
            };
            if enumerable {
                out.push(s.clone());
            }
        }
    }
    Ok(out)
}

/// Module Namespace `[[GetOwnProperty]]` step 4 performs `? O.[[Get]](P, O)`
/// to read the export's live binding, so merely INSPECTING an uninitialized
/// (TDZ) export throws a ReferenceError. The infallible own-property helpers
/// below cannot surface that, so the fallible call sites (HasOwnProperty,
/// `getOwnPropertyDescriptor(s)`, `propertyIsEnumerable`, OrdinarySet's
/// receiver step, per-key enumeration) run this first.
pub(crate) fn ns_tdz_check(vm: &Vm, o: &JsObject, key: &PropertyKey) -> Result<(), Value> {
    if let PropertyKey::Str(s) = key {
        if let Internal::ModuleNamespace(ns) = &o.borrow().internal {
            if let Some(cell) = ns.exports.get(s) {
                if matches!(*cell.borrow(), Value::Uninitialized) {
                    return Err(vm.throw_reference(&format!(
                        "Cannot access '{}' before initialization",
                        s.as_str()
                    )));
                }
            }
        }
    }
    Ok(())
}

/// `ns_tdz_check` over every export: enumeration surfaces (`Object.keys`,
/// for-in) call `[[GetOwnProperty]]` per key, so any uninitialized export
/// makes the whole enumeration throw.
pub(crate) fn ns_tdz_check_all(vm: &Vm, o: &JsObject) -> Result<(), Value> {
    if let Internal::ModuleNamespace(ns) = &o.borrow().internal {
        for (name, cell) in &ns.exports {
            if matches!(*cell.borrow(), Value::Uninitialized) {
                return Err(vm.throw_reference(&format!(
                    "Cannot access '{}' before initialization",
                    name.as_str()
                )));
            }
        }
    }
    Ok(())
}

pub(crate) fn own_property_exists(o: &JsObject, key: &PropertyKey) -> bool {
    let b = o.borrow();
    if b.own_contains_key(key) {
        return true;
    }
    match &b.internal {
        // Module Namespace [[GetOwnProperty]]: string export names are own
        // properties (symbols consult the ordinary props above).
        Internal::ModuleNamespace(ns) => {
            if let PropertyKey::Str(s) = key {
                return ns.exports.contains_key(s);
            }
            false
        }
        Internal::TypedArray(t) => {
            if let Some(i) = key.array_index() {
                return (i as usize) < crate::typed_array::ta_eff_length(t);
            }
            false
        }
        Internal::Array(arr) => {
            if key.is_str("length") {
                return true;
            }
            if let Some(i) = key.array_index() {
                // A hole is not an own property.
                if let Some(v) = arr.get(i as usize) {
                    if !matches!(v, Value::Hole) {
                        return true;
                    }
                }
            }
            false
        }
        Internal::StringObj(s) => {
            if key.is_str("length") {
                return true;
            }
            if let Some(i) = key.array_index() {
                if (i as usize) < s.len_utf16() {
                    return true;
                }
            }
            false
        }
        _ => false,
    }
}

/// The own property descriptor for `key`, including array/string exotic
/// index/length slots reified into `Property` values.
///
/// A pending function `prototype` ([`crate::value::PENDING_PROTOTYPE`]) is
/// made first, so every caller sees the real value.
pub(crate) fn own_property_descriptor(
    vm: &Vm,
    o: &JsObject,
    key: &PropertyKey,
) -> Option<Property> {
    let b = o.borrow();
    if let Some(p) = b.own_get(key) {
        if matches!(&p.kind, PropertyKind::Data { value } if crate::value::is_pending_prototype(value))
        {
            drop(b);
            vm.materialize_prototype(o);
            return own_property_descriptor(vm, o, key);
        }
        let mut p = p.to_property();
        // Mapped arguments: the descriptor's value reads the parameter cell.
        if let Internal::Arguments(map) = &b.internal {
            if let Some(idx) = key.array_index() {
                if let Some(Some(cell)) = map.get(idx as usize) {
                    if let PropertyKind::Data { value, .. } = &mut p.kind {
                        *value = cell.borrow().clone();
                    }
                }
            }
        }
        return Some(p);
    }
    match &b.internal {
        Internal::Array(arr) => {
            if key.is_str("length") {
                return Some(Property {
                    kind: PropertyKind::Data {
                        value: Value::Number(b.array_length() as f64),
                    },
                    writable: true,
                    enumerable: false,
                    configurable: false,
                });
            }
            if let Some(idx) = key.array_index() {
                if let Some(v) = arr.get(idx as usize) {
                    // A hole has no own descriptor.
                    if !matches!(v, Value::Hole) {
                        return Some(Property {
                            kind: PropertyKind::Data { value: v.clone() },
                            writable: true,
                            enumerable: true,
                            configurable: true,
                        });
                    }
                }
            }
            None
        }
        Internal::TypedArray(t) => {
            // Integer-indexed exotic [[GetOwnProperty]] (10.4.5.1): a valid
            // canonical numeric index is a {writable, enumerable, configurable}
            // data property holding the element; an invalid one is absent.
            if let Some(n) = canonical_numeric_index(key) {
                let len = crate::typed_array::ta_eff_length(t);
                let valid = n.fract() == 0.0
                    && n >= 0.0
                    && !(n == 0.0 && n.is_sign_negative())
                    && (n as usize) < len;
                if valid {
                    let i = n as usize;
                    let off = t.byte_offset + i * t.kind.bytes();
                    if let Internal::ArrayBuffer(Some(bytes)) = &t.buffer.borrow().internal {
                        let value = if t.kind.is_bigint() {
                            Value::bigint(crate::typed_array::decode_big(bytes, off, t.kind))
                        } else {
                            Value::Number(crate::typed_array::decode(bytes, off, t.kind))
                        };
                        return Some(Property {
                            kind: PropertyKind::Data { value },
                            writable: true,
                            enumerable: true,
                            configurable: true,
                        });
                    }
                }
                return None;
            }
            None
        }
        Internal::ModuleNamespace(ns) => {
            // [[GetOwnProperty]] for an export name: a {writable, enumerable,
            // non-configurable} data property reflecting the live binding.
            if let PropertyKey::Str(sk) = key {
                if let Some(cell) = ns.exports.get(sk) {
                    return Some(Property {
                        kind: PropertyKind::Data {
                            value: cell.borrow().clone(),
                        },
                        writable: true,
                        enumerable: true,
                        configurable: false,
                    });
                }
            }
            None
        }
        Internal::StringObj(s) => {
            if key.is_str("length") {
                return Some(Property {
                    kind: PropertyKind::Data {
                        value: Value::Number(s.len_utf16() as f64),
                    },
                    writable: false,
                    enumerable: false,
                    configurable: false,
                });
            }
            if let Some(idx) = key.array_index() {
                if let Some(u) = s.code_unit_at(idx as usize) {
                    return Some(Property {
                        kind: PropertyKind::Data {
                            value: Value::String(JsString::from_code_units(&[u])),
                        },
                        writable: false,
                        enumerable: true,
                        configurable: false,
                    });
                }
            }
            None
        }
        _ => None,
    }
}

fn define_properties(vm: &mut Vm, obj: &JsObject, props: &Value) -> Result<(), Value> {
    let po = vm.to_object(props)?;
    // Collect (key, parsed descriptor) for every enumerable own key (including
    // symbols) first, then apply — per ObjectDefineProperties. The source's
    // keys and enumerability flow through proxy traps when it is one.
    let keys = vm.own_property_keys(&po)?;
    let mut descriptors: Vec<(PropertyKey, PropDesc)> = Vec::new();
    for k in keys {
        let enumerable = if vm.is_proxy(&po) {
            let desc = vm.proxy_get_own_descriptor(&po, &k)?;
            if matches!(&desc, Value::Object(_)) {
                let e = vm.get_prop(&desc, &PropertyKey::str("enumerable"))?;
                vm.to_boolean(&e)
            } else {
                false
            }
        } else {
            let b = po.borrow();
            match b.own_get(&k) {
                Some(p) => p.enumerable,
                None => match &b.internal {
                    Internal::Array(arr) => k
                        .array_index()
                        .map(|i| (i as usize) < arr.len())
                        .unwrap_or(false),
                    Internal::StringObj(s) => k
                        .array_index()
                        .map(|i| (i as usize) < s.len_utf16())
                        .unwrap_or(false),
                    _ => false,
                },
            }
        };
        if !enumerable {
            continue;
        }
        let desc = vm.get_prop(&Value::Object(po), &k)?;
        let d = to_property_descriptor(vm, &desc)?;
        descriptors.push((k, d));
    }
    for (k, d) in descriptors {
        define_own_property(vm, obj, &k, &d, true)?;
    }
    Ok(())
}

/// FromPropertyDescriptor (spec 6.2.6.4).
pub(crate) fn descriptor_to_object(vm: &mut Vm, p: &Property) -> Value {
    let o = vm.new_object();
    {
        let mut b = o.borrow_mut();
        match &p.kind {
            PropertyKind::Data { value } => {
                b.own_insert(PropertyKey::str("value"), Property::data(value.clone()));
                b.own_insert(
                    PropertyKey::str("writable"),
                    Property::data(Value::Bool(p.writable)),
                );
            }
            PropertyKind::Accessor(acc) => {
                let (get, set) = (acc.get, acc.set);
                b.own_insert(
                    PropertyKey::str("get"),
                    Property::data(get.map_or(Value::Undefined, Value::Object)),
                );
                b.own_insert(
                    PropertyKey::str("set"),
                    Property::data(set.map_or(Value::Undefined, Value::Object)),
                );
            }
        }
        b.own_insert(
            PropertyKey::str("enumerable"),
            Property::data(Value::Bool(p.enumerable)),
        );
        b.own_insert(
            PropertyKey::str("configurable"),
            Property::data(Value::Bool(p.configurable)),
        );
    }
    Value::Object(o)
}

fn install_function(vm: &mut Vm) {
    let proto = vm.realm.function_proto;

    vm.define_method(&proto, "call", 1, |vm, this, args| {
        if !vm.is_callable(&this) {
            return Err(vm.throw_type("Function.prototype.call called on non-callable"));
        }
        let this_arg = arg(args, 0);
        let rest = if args.len() > 1 { &args[1..] } else { &[] };
        vm.call(this, this_arg, rest)
    });
    vm.set_native_kind(&proto, "call", NativeKind::FunctionCall);
    vm.define_method(&proto, "apply", 2, |vm, this, args| {
        if !vm.is_callable(&this) {
            return Err(vm.throw_type("Function.prototype.apply called on non-callable"));
        }
        let this_arg = arg(args, 0);
        let list = arg(args, 1);
        let call_args = if list.is_nullish() {
            Vec::new()
        } else {
            // CreateListFromArrayLike: a primitive argArray is a TypeError.
            if !matches!(list, Value::Object(_)) {
                return Err(vm.throw_type("CreateListFromArrayLike called on non-object"));
            }
            array_like_to_vec(vm, &list)?
        };
        vm.call(this, this_arg, &call_args)
    });
    vm.define_method(&proto, "bind", 1, |vm, this, args| {
        let target = match &this {
            Value::Object(o) if o.borrow().is_callable() => *o,
            _ => return Err(vm.throw_type("Bind must be called on a function")),
        };
        let bound_this = arg(args, 0);
        let bound_args = if args.len() > 1 {
            args[1..].to_vec()
        } else {
            Vec::new()
        };
        // L = 0 unless the target has an OWN "length" (a deleted length means
        // 0 even when the prototype provides one); the Get is observable and
        // may throw. Infinity is preserved; -Infinity clamps to 0.
        let bound_len =
            if own_property_descriptor(vm, &target, &PropertyKey::str("length")).is_some() {
                match vm.get_prop(&this, &PropertyKey::str("length"))? {
                    Value::Number(n) if n.is_nan() => 0.0,
                    Value::Number(n) if n == f64::INFINITY => f64::INFINITY,
                    Value::Number(n) if n == f64::NEG_INFINITY => 0.0,
                    Value::Number(n) => (n.trunc() - bound_args.len() as f64).max(0.0),
                    _ => 0.0,
                }
            } else {
                0.0
            };
        // name = "bound " + target.name; the Get may throw, a non-string is "".
        let target_name = match vm.get_prop(&this, &PropertyKey::str("name"))? {
            Value::String(s) => s.as_str().to_string(),
            _ => String::new(),
        };

        let bound = vm.alloc(ObjectData::new(
            Some(vm.realm.function_proto),
            Internal::Function(FunctionInner::Bound(Box::new(BoundFunction {
                target,
                bound_this,
                bound_args,
            }))),
        ));
        {
            let mut b = bound.borrow_mut();
            b.own_insert(
                PropertyKey::str("length"),
                Property {
                    kind: PropertyKind::Data {
                        value: Value::Number(bound_len),
                    },
                    writable: false,
                    enumerable: false,
                    configurable: true,
                },
            );
            b.own_insert(
                PropertyKey::str("name"),
                Property {
                    kind: PropertyKind::Data {
                        value: Value::str(format!("bound {target_name}")),
                    },
                    writable: false,
                    enumerable: false,
                    configurable: true,
                },
            );
        }
        Ok(Value::Object(bound))
    });
    vm.define_method(&proto, "toString", 0, |vm, this, _args| {
        if !vm.is_callable(&this) {
            return Err(vm.throw_type("Function.prototype.toString called on non-callable"));
        }
        // An ECMAScript function object returns its [[SourceText]] verbatim —
        // the exact source range the function's syntactic production matched,
        // comments and all. Bound functions, built-ins and callable proxies
        // have no source text and take the NativeFunction form below.
        if let Value::Object(o) = &this {
            let text = {
                let b = o.borrow();
                match b.as_function() {
                    Some(FunctionInner::Bytecode(bf)) => {
                        let p = bf.proto.get();
                        p.source_text.zip(p.source_info.as_ref()).and_then(
                            |((start, end), info)| info.slice(start, end).map(str::to_owned),
                        )
                    }
                    _ => None,
                }
            };
            if let Some(t) = text {
                return Ok(Value::str(t));
            }
        }
        let name = vm
            .get_prop(&this, &PropertyKey::str("name"))
            .ok()
            .map(|v| vm.to_string_lossy(&v))
            .unwrap_or_default();
        Ok(Value::str(format!(
            "function {}() {{ [native code] }}",
            native_function_name(&name)
        )))
    });
    // Function.prototype itself is callable (returns undefined).
    proto.borrow_mut().internal =
        Internal::Function(FunctionInner::Native(Box::new(NativeFunction {
            name: std::rc::Rc::from(""),
            length: 0,
            func: std::rc::Rc::new(|_vm, _t, _a| Ok(Value::Undefined)),
            construct: None,
            kind: crate::value::NativeKind::Other,
        })));

    let has_instance = vm.realm.symbol_has_instance.clone();
    let f = vm.new_native("[Symbol.hasInstance]", 1, |vm, this, args| {
        let r = vm.instance_of_ordinary(&arg(args, 0), &this)?;
        Ok(Value::Bool(r))
    });
    // @@hasInstance is non-writable, non-enumerable, NON-configurable.
    proto.borrow_mut().own_insert(
        PropertyKey::Sym(has_instance),
        Property {
            kind: PropertyKind::Data {
                value: Value::Object(f),
            },
            writable: false,
            enumerable: false,
            configurable: false,
        },
    );
    // %Function.prototype% is itself a function: own `length` (0) then
    // `name` ("") data properties, in that order.
    for (k, v) in [("length", 0.0), ("name", f64::NAN)] {
        let value = if k == "length" {
            Value::Number(v)
        } else {
            Value::str("")
        };
        proto.borrow_mut().own_insert(
            PropertyKey::str(k),
            Property {
                kind: PropertyKind::Data { value },
                writable: false,
                enumerable: false,
                configurable: true,
            },
        );
    }
}

fn array_like_to_vec(vm: &mut Vm, v: &Value) -> Result<Vec<Value>, Value> {
    let o = vm.to_object(v)?;
    let len_v = vm.get_prop(&Value::Object(o), &PropertyKey::str("length"))?;
    let len = vm.to_length(&len_v)?;
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        out.push(vm.get_prop(&Value::Object(o), &PropertyKey::from_index(i as u32))?);
    }
    Ok(out)
}

fn install_symbol(vm: &mut Vm) {
    let proto = vm.realm.symbol_proto;

    let ctor = vm.new_native_ctor(
        "Symbol",
        0,
        |vm, _this, args| {
            let desc = arg(args, 0);
            // ToString(description): user coercion runs (and its throws
            // propagate); a symbol description is itself a TypeError.
            let d = if desc.is_undefined() {
                None
            } else {
                Some(vm.to_js_string(&desc)?.as_str().to_string())
            };
            let s = vm.alloc_symbol(d.as_deref());
            Ok(Value::Symbol(s))
        },
        // `new Symbol()` throws, but Symbol still HAS a [[Construct]] — the
        // spec allows it as the value of a class `extends` clause (the
        // `super()` call is what fails).
        |vm, _this, _args| Err(vm.throw_type("Symbol is not a constructor")),
    );
    vm.install_ctor("Symbol", &ctor, &proto);

    // Well-known symbols as static properties.
    let pairs = [
        ("iterator", vm.realm.symbol_iterator.clone()),
        ("asyncIterator", vm.realm.symbol_async_iterator.clone()),
        ("toPrimitive", vm.realm.symbol_to_primitive.clone()),
        ("toStringTag", vm.realm.symbol_to_string_tag.clone()),
        ("hasInstance", vm.realm.symbol_has_instance.clone()),
        ("match", vm.realm.symbol_match.clone()),
        ("replace", vm.realm.symbol_replace.clone()),
        ("search", vm.realm.symbol_search.clone()),
        ("split", vm.realm.symbol_split.clone()),
        ("matchAll", vm.realm.symbol_match_all.clone()),
        ("species", vm.realm.symbol_species.clone()),
        ("unscopables", vm.realm.symbol_unscopables.clone()),
        (
            "isConcatSpreadable",
            vm.realm.symbol_is_concat_spreadable.clone(),
        ),
        ("dispose", vm.realm.symbol_dispose.clone()),
        ("asyncDispose", vm.realm.symbol_async_dispose.clone()),
    ];
    for (name, sym) in pairs {
        // Well-known symbols are non-writable, non-enumerable, non-configurable.
        ctor.borrow_mut().own_insert(
            PropertyKey::str(name),
            Property {
                kind: PropertyKind::Data {
                    value: Value::Symbol(sym),
                },
                writable: false,
                enumerable: false,
                configurable: false,
            },
        );
    }

    vm.define_method(&ctor, "for", 1, |vm, _t, args| {
        let key = vm.to_js_string(&arg(args, 0))?.as_str().to_string();
        if let Some(s) = vm.realm.symbol_registry.get(&key) {
            return Ok(Value::Symbol(s.clone()));
        }
        let s = vm.alloc_symbol(Some(&key));
        vm.realm.symbol_registry.insert(key, s.clone());
        Ok(Value::Symbol(s))
    });
    vm.define_method(&ctor, "keyFor", 1, |vm, _t, args| match arg(args, 0) {
        Value::Symbol(s) => {
            for (k, v) in &vm.realm.symbol_registry {
                if v == &s {
                    return Ok(Value::str(k.clone()));
                }
            }
            Ok(Value::Undefined)
        }
        _ => Err(vm.throw_type("Symbol.keyFor requires a symbol")),
    });

    vm.define_method(&proto, "toString", 0, |vm, this, _args| {
        if let Value::Symbol(s) = sym_this(&this) {
            return Ok(Value::str(format!(
                "Symbol({})",
                s.description().unwrap_or("")
            )));
        }
        Err(vm.throw_type("Symbol.prototype.toString requires a symbol"))
    });
    vm.define_method(&proto, "valueOf", 0, |vm, this, _args| {
        match sym_this(&this) {
            Value::Symbol(s) => Ok(Value::Symbol(s)),
            _ => Err(vm.throw_type("Symbol.prototype.valueOf requires a symbol")),
        }
    });

    // Symbol.prototype.description accessor getter.
    let description_getter =
        vm.new_native("get description", 0, |vm, this, _args| {
            match sym_this(&this) {
                Value::Symbol(s) => Ok(match s.description() {
                    Some(d) => Value::str(d),
                    None => Value::Undefined,
                }),
                _ => Err(vm.throw_type("Symbol.prototype.description requires a symbol")),
            }
        });
    proto.borrow_mut().own_insert(
        PropertyKey::str("description"),
        Property {
            kind: PropertyKind::accessor(Some(description_getter), None),
            writable: false,
            enumerable: false,
            configurable: true,
        },
    );

    // Symbol.prototype[Symbol.toPrimitive] returns the symbol (any hint).
    let to_primitive_sym = vm.realm.symbol_to_primitive.clone();
    let to_primitive_fn = vm.new_native(
        "[Symbol.toPrimitive]",
        1,
        |vm, this, _args| match sym_this(&this) {
            Value::Symbol(s) => Ok(Value::Symbol(s)),
            _ => Err(vm.throw_type("Symbol.prototype[Symbol.toPrimitive] requires a symbol")),
        },
    );
    proto.borrow_mut().own_insert(
        PropertyKey::Sym(to_primitive_sym),
        Property {
            kind: PropertyKind::Data {
                value: Value::Object(to_primitive_fn),
            },
            writable: false,
            enumerable: false,
            configurable: true,
        },
    );

    // Symbol.prototype[Symbol.toStringTag] = "Symbol".
    let to_string_tag_sym = vm.realm.symbol_to_string_tag.clone();
    proto.borrow_mut().own_insert(
        PropertyKey::Sym(to_string_tag_sym),
        Property {
            kind: PropertyKind::Data {
                value: Value::str("Symbol"),
            },
            writable: false,
            enumerable: false,
            configurable: true,
        },
    );
}

fn sym_this(this: &Value) -> Value {
    match this {
        Value::Symbol(_) => this.clone(),
        Value::Object(o) => {
            if let Internal::Symbol(s) = &o.borrow().internal {
                Value::Symbol(s.clone())
            } else {
                Value::Undefined
            }
        }
        _ => Value::Undefined,
    }
}

fn install_boolean(vm: &mut Vm) {
    let proto = vm.realm.boolean_proto;
    proto.borrow_mut().internal = Internal::Boolean(false);
    let ctor = vm.new_native_ctor(
        "Boolean",
        1,
        |vm, _t, args| Ok(Value::Bool(vm.to_boolean(&arg(args, 0)))),
        |vm, _t, args| {
            let b = vm.to_boolean(&arg(args, 0));
            Ok(Value::Object(vm.alloc(ObjectData::new(
                Some(vm.realm.boolean_proto),
                Internal::Boolean(b),
            ))))
        },
    );
    vm.install_ctor("Boolean", &ctor, &proto);
    vm.define_method(&proto, "toString", 0, |vm, this, _a| {
        let b = bool_this(vm, &this)?;
        Ok(Value::str(if b { "true" } else { "false" }))
    });
    vm.define_method(&proto, "valueOf", 0, |vm, this, _a| {
        Ok(Value::Bool(bool_this(vm, &this)?))
    });
}

fn bool_this(vm: &mut Vm, this: &Value) -> Result<bool, Value> {
    match this {
        Value::Bool(b) => Ok(*b),
        Value::Object(o) => {
            if let Internal::Boolean(b) = &o.borrow().internal {
                Ok(*b)
            } else {
                Err(vm.throw_type("Boolean.prototype method called on incompatible receiver"))
            }
        }
        _ => Err(vm.throw_type("Boolean.prototype method called on incompatible receiver")),
    }
}

fn install_errors(vm: &mut Vm) {
    // Native-error subtypes that already have realm-resident prototypes.
    let native_kinds = [
        (ErrorKind::Error, "Error"),
        (ErrorKind::Type, "TypeError"),
        (ErrorKind::Range, "RangeError"),
        (ErrorKind::Reference, "ReferenceError"),
        (ErrorKind::Syntax, "SyntaxError"),
        (ErrorKind::Uri, "URIError"),
    ];
    let mut error_ctor: Option<JsObject> = None;
    for (kind, name) in native_kinds {
        let proto = error_proto(vm, kind);
        let ctor = install_error_kind(vm, &proto, name);
        if matches!(kind, ErrorKind::Error) {
            error_ctor = Some(ctor);
        } else if let Some(ec) = &error_ctor {
            // A NativeError constructor's [[Prototype]] is the Error constructor
            // (e.g. `Object.getPrototypeOf(RangeError) === Error`).
            ctor.borrow_mut().set_proto(Some(*ec));
        }
    }

    // EvalError lacks a realm-resident prototype (nothing throws it internally);
    // create an ordinary prototype chaining to Error.prototype.
    let error_proto = vm.realm.error_proto;
    {
        let name = "EvalError";
        let proto = vm.alloc_ordinary(Some(error_proto));
        let ctor = install_error_kind(vm, &proto, name);
        // Subtype ctor inherits from the Error constructor.
        if let Some(ec) = &error_ctor {
            ctor.borrow_mut().set_proto(Some(*ec));
        }
    }

    // Error.isError(arg): true iff arg is an object with an [[ErrorData]]
    // internal slot (the engine's `Internal::Error`).
    if let Some(ec) = &error_ctor {
        vm.define_method(ec, "isError", 1, |_vm, _t, args| {
            let is = matches!(
                arg(args, 0),
                Value::Object(o) if matches!(o.borrow().internal, Internal::Error)
            );
            Ok(Value::Bool(is))
        });
    }

    // Error.captureStackTrace(target [, constructorOpt]) — V8's API, which
    // Node's own `assert`/`errors` internals (and a great many npm packages)
    // call unconditionally. It resets `target.stack` to the creation-time head
    // and, when `constructorOpt` is given, arranges for `constructorOpt`'s own
    // activation and everything it called to be *absent* from the trace.
    //
    // chidori builds stack traces on the unwind path (see
    // `Vm::record_unwind_frame`), innermost frame first, so the cut is
    // recorded as an engine-private marker on the error and consumed when the
    // throw leaves `constructorOpt`. That is a strictly lazier model than
    // V8's snapshot-at-call — an error that is never thrown carries only the
    // head, which is also what V8 produces once `stackTraceLimit` is 0 — but
    // the frames a *thrown* error ends up showing are the same set.
    //
    // The one shape that differs: if the error is thrown from somewhere that
    // never unwinds through `constructorOpt`, the cut is never reached and the
    // trace stays empty. That is the conservative direction (fewer frames, not
    // wrong ones), and it does not arise in the pattern the API exists for —
    // capture inside a helper, throw from that same helper.
    if let Some(ec) = &error_ctor {
        vm.define_method(ec, "captureStackTrace", 2, |vm, _t, args| {
            let Value::Object(target) = arg(args, 0) else {
                return Err(vm.throw_type(
                    "Error.captureStackTrace requires that the first argument be an object",
                ));
            };
            install_error_stack(vm, &target);
            let marker_key = PropertyKey::Sym(vm.realm.symbol_stack_start.clone());
            match arg(args, 1) {
                Value::Object(f) if f.borrow().is_callable() => {
                    target
                        .borrow_mut()
                        .own_insert(marker_key, Property::builtin(Value::Object(f)));
                }
                _ => {
                    target.borrow_mut().own_remove(&marker_key);
                }
            }
            Ok(Value::Undefined)
        });
        // V8 exposes this as a plain writable data property; code that saves,
        // zeroes and restores it (Node's assert does exactly that) must not
        // trip over a missing property.
        ec.borrow_mut().own_insert(
            PropertyKey::str("stackTraceLimit"),
            Property::builtin(Value::Number(10.0)),
        );
    }

    // AggregateError(errors, message): collects an iterable of errors.
    install_aggregate_error(vm, error_ctor.as_ref());
    // SuppressedError(error, suppressed, message): a disposal error that wraps an
    // error thrown while another was already in flight.
    install_suppressed_error(vm, error_ctor.as_ref());
}

/// `SuppressedError(error, suppressed, message)` — installs `error` and
/// `suppressed` own data properties plus the usual error message/stack.
fn install_suppressed_error(vm: &mut Vm, error_ctor: Option<&JsObject>) {
    let proto = vm.alloc_ordinary(Some(vm.realm.error_proto));
    proto.borrow_mut().own_insert(
        PropertyKey::str("name"),
        Property::builtin(Value::str("SuppressedError")),
    );
    proto.borrow_mut().own_insert(
        PropertyKey::str("message"),
        Property::builtin(Value::str("")),
    );
    vm.define_method(&proto, "toString", 0, error_to_string);

    let proto_for_ctor = crate::gc::Rooted::new(proto);
    let build = move |vm: &mut Vm, _t: Value, args: &[Value]| -> Result<Value, Value> {
        let o = vm.alloc(ObjectData::new(Some(*proto_for_ctor), Internal::Error));
        // 3rd argument is the message.
        let msg = arg(args, 2);
        if !msg.is_undefined() {
            let s = vm.to_js_string(&msg)?;
            o.borrow_mut().own_insert(
                PropertyKey::str("message"),
                Property::builtin(Value::String(s)),
            );
        }
        // `error` (1st arg) and `suppressed` (2nd arg) are non-enumerable,
        // writable, configurable own data properties.
        o.borrow_mut()
            .own_insert(PropertyKey::str("error"), Property::builtin(arg(args, 0)));
        o.borrow_mut().own_insert(
            PropertyKey::str("suppressed"),
            Property::builtin(arg(args, 1)),
        );
        install_error_stack(vm, &o);
        Ok(Value::Object(o))
    };
    // The closure's only capture is the rooted prototype.
    let build = crate::gc::NoGc(std::rc::Rc::new(build));
    let build_call = build.clone();
    let ctor = vm.new_native_ctor(
        "SuppressedError",
        3,
        move |vm, t, args| build_call(vm, t, args),
        move |vm, t, args| build(vm, t, args),
    );
    if let Some(ec) = error_ctor {
        ctor.borrow_mut().set_proto(Some(*ec));
    }
    vm.install_ctor("SuppressedError", &ctor, &proto);
}

/// Install one Error-family constructor + its prototype wiring. Returns the
/// constructor object.
fn install_error_kind(vm: &mut Vm, proto: &JsObject, name: &str) -> JsObject {
    // name and message are non-enumerable data properties on the prototype.
    proto.borrow_mut().own_insert(
        PropertyKey::str("name"),
        Property::builtin(Value::str(name)),
    );
    proto.borrow_mut().own_insert(
        PropertyKey::str("message"),
        Property::builtin(Value::str("")),
    );
    vm.define_method(proto, "toString", 0, error_to_string);

    let proto_for_ctor = crate::gc::Rooted::new(*proto);
    let ctor = vm.new_native_ctor(
        name,
        1,
        {
            let p = proto_for_ctor.share();
            move |vm, _t, args| make_error_obj(vm, &p, args)
        },
        {
            let p = proto_for_ctor;
            move |vm, _t, args| make_error_obj(vm, &p, args)
        },
    );
    vm.install_ctor(name, &ctor, proto);
    ctor
}

/// Error.prototype.toString (spec 20.5.3.4).
fn error_to_string(vm: &mut Vm, this: Value, _args: &[Value]) -> Result<Value, Value> {
    if !matches!(this, Value::Object(_)) {
        return Err(vm.throw_type("Error.prototype.toString called on non-object"));
    }
    let name = vm.get_prop(&this, &PropertyKey::str("name"))?;
    let name = if name.is_undefined() {
        "Error".to_string()
    } else {
        vm.to_js_string(&name)?.as_str().to_string()
    };
    let msg = vm.get_prop(&this, &PropertyKey::str("message"))?;
    let msg = if msg.is_undefined() {
        String::new()
    } else {
        vm.to_js_string(&msg)?.as_str().to_string()
    };
    Ok(Value::str(if name.is_empty() {
        msg
    } else if msg.is_empty() {
        name
    } else {
        format!("{name}: {msg}")
    }))
}

fn make_error_obj(vm: &mut Vm, proto: &JsObject, args: &[Value]) -> Result<Value, Value> {
    let o = vm.alloc(ObjectData::new(Some(*proto), Internal::Error));
    let msg = arg(args, 0);
    if !msg.is_undefined() {
        // ToString(message) is observable and throws for e.g. a Symbol.
        let s = vm.to_js_string(&msg)?;
        o.borrow_mut().own_insert(
            PropertyKey::str("message"),
            Property::builtin(Value::String(s)),
        );
    }
    install_error_options(vm, &o, arg(args, 1))?;
    install_error_stack(vm, &o);
    Ok(Value::Object(o))
}

/// Apply `options.cause` when an options object carrying `cause` is supplied.
/// `HasProperty`/`Get` on `options` are observable and may throw (propagated).
fn install_error_options(vm: &mut Vm, o: &JsObject, options: Value) -> Result<(), Value> {
    if let Value::Object(opts) = options {
        let has_cause = vm.has_prop(&Value::Object(opts), &PropertyKey::str("cause"))?;
        if has_cause {
            let cause = vm.get_prop(&Value::Object(opts), &PropertyKey::str("cause"))?;
            o.borrow_mut()
                .own_insert(PropertyKey::str("cause"), Property::builtin(cause));
        }
    }
    Ok(())
}

/// Best-effort `stack` property (non-standard, but widely depended upon).
fn install_error_stack(vm: &mut Vm, o: &JsObject) {
    let name = vm
        .get_prop(&Value::Object(*o), &PropertyKey::str("name"))
        .map(|v| vm.to_string_lossy(&v))
        .unwrap_or_else(|_| "Error".into());
    let m = o
        .borrow()
        .own_get(&PropertyKey::str("message"))
        .and_then(|p| p.value().cloned())
        .map(|v| vm.to_string_lossy(&v))
        .unwrap_or_default();
    o.borrow_mut().own_insert(
        PropertyKey::str("stack"),
        Property::builtin(Value::str(if m.is_empty() {
            name
        } else {
            format!("{name}: {m}")
        })),
    );
}

/// AggregateError(errors, message [, options]).
fn install_aggregate_error(vm: &mut Vm, error_ctor: Option<&JsObject>) {
    let proto = vm.alloc_ordinary(Some(vm.realm.error_proto));
    proto.borrow_mut().own_insert(
        PropertyKey::str("name"),
        Property::builtin(Value::str("AggregateError")),
    );
    proto.borrow_mut().own_insert(
        PropertyKey::str("message"),
        Property::builtin(Value::str("")),
    );
    vm.define_method(&proto, "toString", 0, error_to_string);

    let proto_for_ctor = crate::gc::Rooted::new(proto);
    let build = move |vm: &mut Vm, _t: Value, args: &[Value]| -> Result<Value, Value> {
        let o = vm.alloc(ObjectData::new(Some(*proto_for_ctor), Internal::Error));
        // 2nd argument is the message.
        let msg = arg(args, 1);
        if !msg.is_undefined() {
            let s = vm.to_js_string(&msg)?;
            o.borrow_mut().own_insert(
                PropertyKey::str("message"),
                Property::builtin(Value::String(s)),
            );
        }
        install_error_options(vm, &o, arg(args, 2))?;
        // 1st argument is the iterable of errors.
        let errors = vm.iterate_to_vec(&arg(args, 0))?;
        let arr = vm.new_array(errors);
        o.borrow_mut().own_insert(
            PropertyKey::str("errors"),
            Property::builtin(Value::Object(arr)),
        );
        install_error_stack(vm, &o);
        Ok(Value::Object(o))
    };
    // The closure's only capture is the rooted prototype.
    let build = crate::gc::NoGc(std::rc::Rc::new(build));
    let build_call = build.clone();
    let ctor = vm.new_native_ctor(
        "AggregateError",
        2,
        move |vm, t, args| build_call(vm, t, args),
        move |vm, t, args| build(vm, t, args),
    );
    if let Some(ec) = error_ctor {
        ctor.borrow_mut().set_proto(Some(*ec));
    }
    vm.install_ctor("AggregateError", &ctor, &proto);
}

fn error_proto(vm: &Vm, kind: ErrorKind) -> JsObject {
    match kind {
        ErrorKind::Error => vm.realm.error_proto,
        ErrorKind::Type => vm.realm.type_error_proto,
        ErrorKind::Range => vm.realm.range_error_proto,
        ErrorKind::Reference => vm.realm.reference_error_proto,
        ErrorKind::Syntax => vm.realm.syntax_error_proto,
        ErrorKind::Uri => vm.realm.uri_error_proto,
    }
}

impl Vm {
    /// OrdinaryHasInstance, used by `Function.prototype[Symbol.hasInstance]`.
    pub fn instance_of_ordinary(&mut self, obj: &Value, ctor: &Value) -> Result<bool, Value> {
        let cobj = match ctor {
            Value::Object(o) if o.borrow().is_callable() => *o,
            _ => return Ok(false),
        };
        // Bound function: use target.
        if let Internal::Function(FunctionInner::Bound(b)) = &cobj.borrow().internal {
            let t = Value::Object(b.target);
            return self.instance_of_ordinary(obj, &t);
        }
        // A primitive left operand is false BEFORE `prototype` is read (its
        // getter must not run, and a primitive `prototype` must not throw).
        let mut cur = match obj {
            Value::Object(o) => *o,
            _ => return Ok(false),
        };
        let target_proto = self.get_prop(ctor, &PropertyKey::str("prototype"))?;
        let target_proto = match target_proto {
            Value::Object(o) => o,
            _ => return Err(self.throw_type("prototype is not an object")),
        };
        // Walk the chain through [[GetPrototypeOf]] — a proxy anywhere in the
        // chain routes through its trap (and an abrupt trap propagates).
        loop {
            match self.proxy_or_ordinary_get_prototype_of(&cur)? {
                Value::Object(p) => {
                    if p.same(&target_proto) {
                        return Ok(true);
                    }
                    cur = p;
                }
                _ => return Ok(false),
            }
        }
    }
}
