//! The realm: intrinsic prototype objects, well-known symbols, the global
//! object, and builtin installation. `placeholder()` constructs the bare objects
//! (so `Vm::new` can hold a `Realm` before anything is wired), then `init_realm`
//! links the prototype chain and installs builtins using the live `Vm`.

use std::rc::Rc;

use crate::value::*;
use crate::vm::Vm;

/// One lazily-installed builtin section (see `builtins::install_lazy_globals`):
/// the global names its stubs occupy, the real installer, and the shared
/// once-flag (the same `Rc` the stub accessors carry).
pub struct LazySection {
    pub names: &'static [&'static str],
    pub install: fn(&mut Vm),
    pub done: Rc<std::cell::Cell<bool>>,
}

pub struct Realm {
    pub global: JsObject,
    /// The %eval% intrinsic function object — `Op::DirectEval` compares the
    /// callee against it to decide direct-vs-ordinary call semantics.
    pub eval_fn: Option<JsObject>,
    /// The canonical `Math` object and its kernel-supported methods (indexed
    /// by [`crate::bytecode::KMath`]), captured at install. The typed loop
    /// kernels identity-check these at entry: a kernel using `Math.max` runs
    /// only while the global `Math` binding and the method are still these
    /// exact objects; anything else declines to the generic path.
    pub math_object: Option<JsObject>,
    pub math_kernel: Vec<JsObject>,
    /// The canonical `%TypedArray%.prototype.length` getter function, pinned
    /// at install so the loop-kernel entry guard can identity-check that a
    /// typed-array base still resolves `.length` to it (an own shadow, a
    /// patched prototype accessor, or a re-proto'd receiver declines to the
    /// generic path).
    pub ta_length_getter: Option<JsObject>,
    /// The canonical `Array.prototype.push` function object, pinned at
    /// install so the kernel `ArrayPush` entry guard can identity-check the
    /// live `push` property (and a bail can reconstruct the method on the
    /// operand stack). `None` only mid-bootstrap.
    pub array_push: Option<JsObject>,
    /// As `array_push`, for `Array.prototype.pop` (`KOp::ArrayPop`).
    pub array_pop: Option<JsObject>,
    /// The canonical `Array.prototype.values` (= `Array.prototype[@@iterator]`),
    /// pinned at install. The dense array-iteration fast paths identity-check
    /// the live `@@iterator` against it: a replaced `@@iterator` (or a replaced
    /// `%ArrayIteratorPrototype%.next`) must take the observable generic path.
    pub array_values: Option<JsObject>,
    /// The built-in functions a RegExp replace consults on `RegExp.prototype`
    /// (`exec`, the `flags` getter, the per-flag getters and `@@replace`, in
    /// [`crate::builtins::regexp_builtin::PRISTINE_KEYS`] order), pinned at
    /// install. While the prototype still holds exactly these, a replace on
    /// an unmodified RegExp runs the matcher directly; empty means "never
    /// take the direct path".
    pub regexp_pristine: Vec<JsObject>,
    /// `RegExp.prototype`'s shape when the functions above were pinned, and
    /// the slot of each: while the prototype still has this shape the check
    /// reads eleven slots instead of probing eleven keys.
    pub regexp_pristine_shape: Option<(Rc<crate::shape::Shape>, Vec<u32>)>,
    /// The shape every RegExp object is created with (its four internal
    /// slots), resolved on first use.
    pub regexp_shape: Option<Rc<crate::shape::Shape>>,
    /// The canonical `String.prototype.charCodeAt`, pinned at install for
    /// the kernel `CharCodeAt` entry guard (and bail-shape reconstruction).
    pub string_char_code_at: Option<JsObject>,
    /// The canonical `next` function objects of the four builtin iterator
    /// prototypes (array/string/map/set), pinned at install.
    /// `Op::IteratorStepValue` identity-checks the loop's iterator-record
    /// `next` against these: a match means the step can run inline
    /// (`builtin_iterator_step`) without a call frame or a `{value, done}`
    /// result object. A replaced or wrapped `next` never matches and takes
    /// the generic, fully observable path.
    pub builtin_iter_next: Vec<JsObject>,

    pub object_proto: JsObject,
    pub function_proto: JsObject,
    pub array_proto: JsObject,
    pub string_proto: JsObject,
    pub number_proto: JsObject,
    pub boolean_proto: JsObject,
    pub symbol_proto: JsObject,
    pub bigint_proto: JsObject,

    pub error_proto: JsObject,
    pub type_error_proto: JsObject,
    pub range_error_proto: JsObject,
    pub reference_error_proto: JsObject,
    pub syntax_error_proto: JsObject,
    pub uri_error_proto: JsObject,

    pub promise_proto: JsObject,
    /// `%Promise%` itself. `PromiseResolve(%Promise%, x)` — which every `Await`
    /// and the async-from-sync iterator run through — compares `x.constructor`
    /// against it, so the identity has to be reachable, not re-derived from
    /// `Promise.prototype.constructor` (which script can overwrite).
    pub promise_ctor: Option<JsObject>,
    /// The original `%Promise%[@@species]` getter. Used only to prove that
    /// `SpeciesConstructor(nativePromise, %Promise%)` is still `%Promise%`, so
    /// resolving a promise WITH a promise may take the non-observable shortcut
    /// instead of the PromiseResolveThenableJob.
    pub promise_species_getter: Option<JsObject>,
    pub iterator_proto: JsObject,
    /// %AsyncIteratorPrototype% — a SEPARATE object from %IteratorPrototype%
    /// (they share nothing but `Object.prototype`). Keeping them distinct is
    /// what makes `obj[Symbol.asyncIterator]` a real capability test: a sync
    /// iterator (generator object, array iterator, …) must NOT answer it, or
    /// every sync iterable would masquerade as async-iterable and
    /// `Array.fromAsync` / `for await` would skip the value-awaiting path.
    pub async_iterator_proto: JsObject,
    /// `%AsyncFromSyncIteratorPrototype%` — the prototype of the wrapper
    /// `GetIterator(obj, async)` builds when `obj` has only `@@iterator`. Not
    /// reachable from script (the spec gives it no global path); the wrapper
    /// objects themselves are held only by `for await` / `yield*`.
    pub async_from_sync_iterator_proto: JsObject,
    pub array_iterator_proto: JsObject,
    pub string_iterator_proto: JsObject,
    pub map_iterator_proto: JsObject,
    pub set_iterator_proto: JsObject,
    /// %RegExpStringIteratorPrototype% — the prototype of `matchAll` result
    /// iterators.
    pub regexp_string_iterator_proto: JsObject,
    /// %IteratorHelperPrototype% — the prototype of `map`/`filter`/`take`/
    /// `drop`/`flatMap` helper objects.
    pub iterator_helper_proto: JsObject,
    /// %WrapForValidIteratorPrototype% — the prototype of `Iterator.from`
    /// wrappers around foreign iterators.
    pub wrap_valid_iterator_proto: JsObject,
    pub generator_proto: JsObject,
    pub async_generator_proto: JsObject,
    /// `%GeneratorFunction.prototype%` etc. — the `[[Prototype]]` of generator /
    /// async function *objects* (distinct from `%Generator%`/`%AsyncGenerator%`,
    /// which are the prototypes of the *instances* those functions return).
    pub generator_function_proto: JsObject,
    pub async_function_proto: JsObject,
    pub async_generator_function_proto: JsObject,

    pub map_proto: JsObject,
    pub set_proto: JsObject,
    pub weak_map_proto: JsObject,
    pub weak_set_proto: JsObject,
    pub regexp_proto: JsObject,
    pub date_proto: JsObject,
    pub array_buffer_proto: JsObject,
    /// %SharedArrayBuffer.prototype%. Distinct from `array_buffer_proto` so the
    /// two byte-length/slice surfaces brand-check against each other.
    pub shared_array_buffer_proto: JsObject,
    pub data_view_proto: JsObject,
    /// Base %TypedArray%.prototype (shared by all typed-array prototypes).
    pub typed_array_proto: JsObject,
    /// %ThrowTypeError%: the unique-per-realm restricted-property accessor
    /// (Function.prototype.caller/arguments, strict arguments.callee).
    pub throw_type_error: JsObject,

    // Well-known symbols.
    pub symbol_iterator: JsSymbol,
    pub symbol_async_iterator: JsSymbol,
    pub symbol_to_primitive: JsSymbol,
    pub symbol_to_string_tag: JsSymbol,
    pub symbol_has_instance: JsSymbol,
    pub symbol_match: JsSymbol,
    pub symbol_replace: JsSymbol,
    pub symbol_search: JsSymbol,
    pub symbol_split: JsSymbol,
    pub symbol_match_all: JsSymbol,
    pub symbol_species: JsSymbol,
    pub symbol_unscopables: JsSymbol,
    pub symbol_is_concat_spreadable: JsSymbol,
    pub symbol_dispose: JsSymbol,
    pub symbol_async_dispose: JsSymbol,
    /// Engine-private key for a (Async)DisposableStack's internal state (a JS
    /// array `[disposedBool, ...disposerFns]`). A symbol so it stays out of
    /// `getOwnPropertyNames` — fresh stacks must have no own string keys.
    pub symbol_disposable_state: JsSymbol,
    /// Engine-private key for an `AsyncDisposableStack`'s `[[AsyncDisposableState]]`.
    /// Distinct from [`Self::symbol_disposable_state`] so the two stack classes
    /// have *separate* brands: `DisposableStack.prototype.use.call(asyncStack)`
    /// must throw a TypeError (and vice versa).
    pub symbol_async_disposable_state: JsSymbol,
    /// Engine-private key holding an async-from-sync wrapper's
    /// `[[SyncIteratorRecord]]` as a 2-element array `[iterator, nextMethod]`.
    /// Filtered from `own_keys` like the other internal slots.
    pub symbol_sync_iterator_record: JsSymbol,
    /// Engine-private brand marking a buffer object as a SharedArrayBuffer
    /// (`IsSharedArrayBuffer`). A symbol — script-unreachable — so it cannot be
    /// observed; `own_keys` also filters it from `getOwnPropertySymbols`.
    pub symbol_array_buffer_shared: JsSymbol,
    /// Engine-private key holding an `Intl.Locale`'s canonical `[[Locale]]`
    /// string (the brand for `IsInitializedLocale`). Filtered from `own_keys`.
    pub symbol_intl_locale: JsSymbol,
    /// Engine-private key holding an `Intl.PluralRules`' internal record object
    /// (locale/type/digit options). The brand for the receiver checks.
    pub symbol_intl_plural_rules: JsSymbol,
    /// Engine-private key holding an `Intl.NumberFormat`'s internal record object
    /// (locale/style/digit/grouping options). The brand for the receiver checks.
    pub symbol_intl_number_format: JsSymbol,
    /// Engine-private key holding the pending `Error.captureStackTrace(err, fn)`
    /// cut point: the function object whose activation (and everything it
    /// called) must be omitted from `err.stack`. `Vm::record_unwind_frame`
    /// consumes it as the throw unwinds past that function. Filtered from
    /// `own_keys`, so an error carrying one is indistinguishable from one that
    /// is not.
    pub symbol_stack_start: JsSymbol,
    /// Marks a frame's eval-vars scope object: it emulates a *declarative*
    /// record, so `WithBaseObject` (a bare call's `this` under `with`/eval
    /// scoping) must yield undefined for it, unlike a real with-object.
    pub symbol_eval_vars: JsSymbol,

    /// Builtin sections installed lazily (see
    /// `builtins::install_lazy_globals`): their global names sit behind
    /// self-replacing accessor stubs until first use. Reflection entry points
    /// (descriptor reads, defineProperty, freeze/seal) consult this registry
    /// to materialize a pending section before answering, so a stub is never
    /// observable through them.
    pub lazy_sections: Vec<LazySection>,
    /// Registry for `Symbol.for`.
    pub symbol_registry: indexmap::IndexMap<String, JsSymbol>,
    /// The empty root of this realm's shape transition tree (see
    /// [`crate::shape::Shape`]): every plain object born in this realm
    /// starts here, so same-literal / same-record objects share key
    /// layouts. Per-realm (not global) so shape identity checks stay
    /// realm-local, mirroring the proto-identity inline caches.
    pub shape_root: Rc<crate::shape::Shape>,
    /// Shared key layouts of closure objects (see [`FnShapes`]), built on
    /// the first closure this realm creates.
    pub fn_shapes: std::cell::OnceCell<FnShapes>,
}

/// The key layouts every bytecode closure is born with, so creating one is
/// a slot vector under a shared shape rather than a private hash table per
/// function (and per `prototype` object).
pub struct FnShapes {
    /// `length`, `name` — arrows, methods, async functions.
    pub plain: Rc<crate::shape::Shape>,
    /// `length`, `name`, `prototype` — constructors and generators.
    pub with_prototype: Rc<crate::shape::Shape>,
    /// As `with_prototype` with a read-only `prototype` — class
    /// constructors.
    pub with_prototype_ro: Rc<crate::shape::Shape>,
    /// `constructor` — a constructor's fresh `prototype` object.
    pub prototype_object: Rc<crate::shape::Shape>,
}

impl FnShapes {
    pub fn new(root: &Rc<crate::shape::Shape>) -> FnShapes {
        use crate::shape::{ATTR_CONFIGURABLE, ATTR_WRITABLE};
        use crate::value::PropertyKey;
        // `length` and `name`: read-only, hidden, configurable.
        let plain = root
            .transition_with(PropertyKey::str("length"), ATTR_CONFIGURABLE)
            .transition_with(PropertyKey::str("name"), ATTR_CONFIGURABLE);
        FnShapes {
            with_prototype: plain.transition_with(PropertyKey::str("prototype"), ATTR_WRITABLE),
            with_prototype_ro: plain.transition_with(PropertyKey::str("prototype"), 0),
            plain,
            // `constructor`: writable, hidden, configurable.
            prototype_object: root.transition_with(
                PropertyKey::str("constructor"),
                ATTR_WRITABLE | ATTR_CONFIGURABLE,
            ),
        }
    }
}

impl Realm {
    /// Every realm-resident object (the global + all intrinsic prototypes). Used
    /// as the roots for `Vm::dispose`, which walks and empties the object graph to
    /// break the `Rc` cycles (ctor↔prototype, global→builtins) that
    /// reference-counting cannot reclaim on drop.
    pub fn object_roots(&self) -> Vec<JsObject> {
        vec![
            self.global,
            self.object_proto,
            self.function_proto,
            self.array_proto,
            self.string_proto,
            self.number_proto,
            self.boolean_proto,
            self.symbol_proto,
            self.bigint_proto,
            self.error_proto,
            self.type_error_proto,
            self.range_error_proto,
            self.reference_error_proto,
            self.syntax_error_proto,
            self.uri_error_proto,
            self.promise_proto,
            self.iterator_proto,
            self.async_iterator_proto,
            self.async_from_sync_iterator_proto,
            self.array_iterator_proto,
            self.string_iterator_proto,
            self.map_iterator_proto,
            self.set_iterator_proto,
            self.regexp_string_iterator_proto,
            self.iterator_helper_proto,
            self.wrap_valid_iterator_proto,
            self.generator_proto,
            self.async_generator_proto,
            self.generator_function_proto,
            self.async_function_proto,
            self.async_generator_function_proto,
            self.map_proto,
            self.set_proto,
            self.weak_map_proto,
            self.weak_set_proto,
            self.regexp_proto,
            self.date_proto,
            self.array_buffer_proto,
            self.shared_array_buffer_proto,
            self.data_view_proto,
            self.typed_array_proto,
            self.throw_type_error,
        ]
    }
}

fn bare() -> JsObject {
    JsObject::ordinary(None)
}

fn bare_symbol(id: u64, desc: &str) -> JsSymbol {
    JsSymbol(Rc::new(SymbolData {
        description: Some(Rc::from(desc)),
        id,
    }))
}

impl Realm {
    pub fn placeholder() -> Realm {
        Realm {
            global: bare(),
            eval_fn: None,
            math_object: None,
            math_kernel: Vec::new(),
            ta_length_getter: None,
            array_push: None,
            string_char_code_at: None,
            array_pop: None,
            array_values: None,
            regexp_pristine: Vec::new(),
            regexp_pristine_shape: None,
            regexp_shape: None,
            builtin_iter_next: Vec::new(),
            object_proto: bare(),
            function_proto: bare(),
            array_proto: bare(),
            string_proto: bare(),
            number_proto: bare(),
            boolean_proto: bare(),
            symbol_proto: bare(),
            bigint_proto: bare(),
            error_proto: bare(),
            type_error_proto: bare(),
            range_error_proto: bare(),
            reference_error_proto: bare(),
            syntax_error_proto: bare(),
            uri_error_proto: bare(),
            promise_proto: bare(),
            promise_ctor: None,
            promise_species_getter: None,
            iterator_proto: bare(),
            async_iterator_proto: bare(),
            async_from_sync_iterator_proto: bare(),
            array_iterator_proto: bare(),
            string_iterator_proto: bare(),
            map_iterator_proto: bare(),
            set_iterator_proto: bare(),
            regexp_string_iterator_proto: bare(),
            iterator_helper_proto: bare(),
            wrap_valid_iterator_proto: bare(),
            generator_proto: bare(),
            async_generator_proto: bare(),
            generator_function_proto: bare(),
            async_function_proto: bare(),
            async_generator_function_proto: bare(),
            map_proto: bare(),
            set_proto: bare(),
            weak_map_proto: bare(),
            weak_set_proto: bare(),
            regexp_proto: bare(),
            date_proto: bare(),
            array_buffer_proto: bare(),
            shared_array_buffer_proto: bare(),
            data_view_proto: bare(),
            typed_array_proto: bare(),
            throw_type_error: bare(),
            symbol_iterator: bare_symbol(1, "Symbol.iterator"),
            symbol_async_iterator: bare_symbol(2, "Symbol.asyncIterator"),
            symbol_to_primitive: bare_symbol(3, "Symbol.toPrimitive"),
            symbol_to_string_tag: bare_symbol(4, "Symbol.toStringTag"),
            symbol_has_instance: bare_symbol(5, "Symbol.hasInstance"),
            symbol_match: bare_symbol(6, "Symbol.match"),
            symbol_replace: bare_symbol(7, "Symbol.replace"),
            symbol_search: bare_symbol(8, "Symbol.search"),
            symbol_split: bare_symbol(9, "Symbol.split"),
            symbol_match_all: bare_symbol(10, "Symbol.matchAll"),
            symbol_species: bare_symbol(11, "Symbol.species"),
            symbol_unscopables: bare_symbol(12, "Symbol.unscopables"),
            symbol_is_concat_spreadable: bare_symbol(13, "Symbol.isConcatSpreadable"),
            symbol_dispose: bare_symbol(14, "Symbol.dispose"),
            symbol_async_dispose: bare_symbol(15, "Symbol.asyncDispose"),
            symbol_disposable_state: bare_symbol(16, "[[DisposableState]]"),
            symbol_array_buffer_shared: bare_symbol(17, "[[ArrayBufferShared]]"),
            symbol_intl_locale: bare_symbol(18, "[[InitializedLocale]]"),
            symbol_intl_plural_rules: bare_symbol(19, "[[InitializedPluralRules]]"),
            symbol_intl_number_format: bare_symbol(20, "[[InitializedNumberFormat]]"),
            symbol_async_disposable_state: bare_symbol(21, "[[AsyncDisposableState]]"),
            symbol_sync_iterator_record: bare_symbol(22, "[[SyncIteratorRecord]]"),
            symbol_stack_start: bare_symbol(23, "[[StackStartFn]]"),
            symbol_eval_vars: bare_symbol(24, "[[EvalVarsScope]]"),
            lazy_sections: Vec::new(),
            symbol_registry: indexmap::IndexMap::new(),
            shape_root: crate::shape::Shape::thread_root(),
            fn_shapes: std::cell::OnceCell::new(),
        }
    }
}

/// Set the `[[Prototype]]` link of `obj`.
fn set_proto(obj: &JsObject, proto: &JsObject) {
    obj.borrow_mut().set_proto(Some(*proto));
}

pub fn init_realm(vm: &mut Vm) {
    // Prototype chain wiring. object_proto has null proto; everything else
    // ultimately chains to it.
    let op = vm.realm.object_proto;
    for p in [
        &vm.realm.function_proto,
        &vm.realm.array_proto,
        &vm.realm.string_proto,
        &vm.realm.number_proto,
        &vm.realm.boolean_proto,
        &vm.realm.symbol_proto,
        &vm.realm.bigint_proto,
        &vm.realm.error_proto,
        &vm.realm.promise_proto,
        &vm.realm.iterator_proto,
        &vm.realm.async_iterator_proto,
        &vm.realm.map_proto,
        &vm.realm.set_proto,
        &vm.realm.weak_map_proto,
        &vm.realm.weak_set_proto,
        &vm.realm.regexp_proto,
        &vm.realm.date_proto,
        &vm.realm.array_buffer_proto,
        &vm.realm.shared_array_buffer_proto,
        &vm.realm.data_view_proto,
        &vm.realm.typed_array_proto,
    ] {
        set_proto(p, &op);
    }
    // Error subtype prototypes chain to error_proto.
    let ep = vm.realm.error_proto;
    for p in [
        &vm.realm.type_error_proto,
        &vm.realm.range_error_proto,
        &vm.realm.reference_error_proto,
        &vm.realm.syntax_error_proto,
        &vm.realm.uri_error_proto,
    ] {
        set_proto(p, &ep);
    }
    // Sync-iterator-derived prototypes chain to %IteratorPrototype%; the async
    // generator prototype chains to %AsyncIteratorPrototype% instead, so a
    // sync iterator never inherits `[Symbol.asyncIterator]` (and vice versa).
    let ip = vm.realm.iterator_proto;
    for p in [
        &vm.realm.array_iterator_proto,
        &vm.realm.string_iterator_proto,
        &vm.realm.map_iterator_proto,
        &vm.realm.set_iterator_proto,
        &vm.realm.regexp_string_iterator_proto,
        &vm.realm.generator_proto,
        &vm.realm.iterator_helper_proto,
        &vm.realm.wrap_valid_iterator_proto,
    ] {
        set_proto(p, &ip);
    }
    // The ASYNC iterator prototypes chain to %AsyncIteratorPrototype% instead.
    let aip = vm.realm.async_iterator_proto;
    for p in [
        &vm.realm.async_generator_proto,
        &vm.realm.async_from_sync_iterator_proto,
    ] {
        set_proto(p, &aip);
    }
    // The generator/async function-kind prototypes chain to %Function.prototype%.
    let fp = vm.realm.function_proto;
    for p in [
        &vm.realm.generator_function_proto,
        &vm.realm.async_function_proto,
        &vm.realm.async_generator_function_proto,
    ] {
        set_proto(p, &fp);
    }
    set_proto(&vm.realm.global, &op);

    crate::builtins::install(vm);
}
