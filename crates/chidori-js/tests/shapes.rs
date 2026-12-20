//! Shapes-focused corpus (docs/js-object-shapes-design.md §4, Phase 2).
//!
//! Plain objects are born SHAPED (shared key layout in the realm's
//! transition tree) and demote to dictionary mode on the destructive edges.
//! Storage mode must be unobservable: these tests pin the observable
//! surfaces — enumeration order, delete/defineProperty/freeze mid-loop,
//! accessors, proxies over shaped targets, JSON round-trips — across the
//! shaped path, the demotion boundary, and dictionary mode.

use chidori_js::Engine;

fn run(src: &str) -> String {
    let mut e = Engine::new();
    match e.eval(src) {
        Ok(v) => e.vm.to_string_lossy(&v),
        Err(err) => format!("ERR: {err}"),
    }
}

#[test]
fn literal_enumeration_order_is_insertion_order() {
    assert_eq!(run("Object.keys({b: 1, a: 2, c: 3}).join()"), "b,a,c");
    // Same keys, different insertion order: distinct shapes, distinct orders.
    assert_eq!(run("Object.keys({a: 2, b: 1, c: 3}).join()"), "a,b,c");
}

#[test]
fn integer_keys_enumerate_first_ascending() {
    // Spec ordering applies at enumeration time in both storage modes.
    assert_eq!(
        run("Object.keys({b: 0, 2: 0, a: 0, 0: 0}).join()"),
        "0,2,b,a"
    );
    assert_eq!(
        run(r#"
            let o = {x: 1};
            o[1] = 'i'; o.y = 2; o[0] = 'j';
            Object.keys(o).join()
        "#),
        "0,1,x,y"
    );
}

#[test]
fn same_shape_objects_do_not_alias_values() {
    // N same-shape objects share ONE key layout but never values.
    assert_eq!(
        run(r#"
            const mk = (i) => ({x: i, y: i * 2});
            const a = [];
            for (let i = 0; i < 100; i++) a.push(mk(i));
            a[7].x = -1;
            [a[7].x, a[7].y, a[8].x, a[8].y].join()
        "#),
        "-1,14,8,16"
    );
}

#[test]
fn delete_mid_loop_preserves_order_and_semantics() {
    assert_eq!(
        run(r#"
            const out = [];
            for (let i = 0; i < 3; i++) {
                const o = {a: 1, b: 2, c: 3};
                if (i === 1) delete o.b;
                o.d = 4; // append AFTER the demoting delete
                out.push(Object.keys(o).join(''));
            }
            out.join('|')
        "#),
        "abcd|acd|abcd"
    );
    // Delete then re-add: the key moves to the END (insertion order).
    assert_eq!(
        run("const o = {a:1, b:2, c:3}; delete o.b; o.b = 9; Object.keys(o).join()"),
        "a,c,b"
    );
    // Deleting an ABSENT key is not a demoting edge and changes nothing.
    assert_eq!(
        run("const o = {a:1, b:2}; delete o.zzz; Object.keys(o).join() + '=' + o.a"),
        "a,b=1"
    );
}

#[test]
fn define_property_mid_loop() {
    // Attribute changes (non-enumerable, non-writable, accessors) on shaped
    // objects — mid-loop so shaped siblings of the mutated object coexist.
    assert_eq!(
        run(r#"
            const out = [];
            for (let i = 0; i < 3; i++) {
                const o = {a: 1, b: 2};
                if (i === 1) {
                    Object.defineProperty(o, 'b', {enumerable: false});
                    Object.defineProperty(o, 'c', {value: 3, writable: false,
                                                   enumerable: true, configurable: true});
                    o.c = 99; // silently ignored (sloppy): non-writable
                } else {
                    o.c = 3;
                }
                out.push(Object.keys(o).join('') + ':' + o.a + o.b + o.c);
            }
            out.join('|')
        "#),
        "abc:123|ac:123|abc:123"
    );
}

#[test]
fn accessors_on_shaped_objects() {
    assert_eq!(
        run(r#"
            const o = {x: 1};
            let backing = 10;
            Object.defineProperty(o, 'y', {
                get() { return backing; },
                set(v) { backing = v * 2; },
                enumerable: true, configurable: true,
            });
            o.z = 3;               // append after an accessor was defined
            o.y = 21;
            [o.x, o.y, o.z, Object.keys(o).join('')].join('|')
        "#),
        "1|42|3|xyz"
    );
}

#[test]
fn freeze_and_seal_mid_loop() {
    assert_eq!(
        run(r#"
            const out = [];
            for (let i = 0; i < 3; i++) {
                const o = {a: 1, b: 2};
                if (i === 1) Object.freeze(o);
                o.a = 5;    // ignored when frozen (sloppy)
                o.c = 3;    // ignored when frozen
                out.push(Object.keys(o).join('') + ':' + o.a + ':' + (o.c ?? '-')
                         + ':' + Object.isFrozen(o));
            }
            out.join('|')
        "#),
        "abc:5:3:false|ab:1:-:true|abc:5:3:false"
    );
    assert_eq!(
        run(r#"
            const o = {a: 1, b: 2};
            Object.seal(o);
            o.a = 7;          // sealed: existing props stay writable
            delete o.b;       // refused
            o.c = 1;          // refused
            [Object.keys(o).join(''), o.a, o.b, Object.isSealed(o)].join('|')
        "#),
        "ab|7|2|true"
    );
}

#[test]
fn for_in_over_shaped_and_demoted() {
    assert_eq!(
        run(r#"
            const proto = {p: 0};
            const o = Object.create(proto);
            o.a = 1; o.b = 2;
            const seen = [];
            for (const k in o) seen.push(k);
            delete o.a;
            for (const k in o) seen.push(k);
            seen.join()
        "#),
        "a,b,p,b,p"
    );
}

#[test]
fn json_roundtrip_shaped_records() {
    assert_eq!(
        run(r#"
            const src = JSON.stringify(
                Array.from({length: 50}, (_, i) => ({id: i, name: 'n' + i,
                    tags: [i, i + 1], meta: {ok: i % 2 === 0}})));
            const arr = JSON.parse(src);
            JSON.stringify(arr) === src
                ? arr[49].id + ':' + arr[49].meta.ok + ':' + Object.keys(arr[0]).join('')
                : 'MISMATCH'
        "#),
        "49:false:idnametagsmeta"
    );
}

#[test]
fn spread_rest_and_assign_preserve_order() {
    assert_eq!(run("Object.keys({...{b: 1, a: 2}, c: 3}).join()"), "b,a,c");
    assert_eq!(
        run("const {b, ...rest} = {b: 1, a: 2, c: 3}; Object.keys(rest).join()"),
        "a,c"
    );
    assert_eq!(
        run("Object.keys(Object.assign({z: 0}, {b: 1, a: 2})).join()"),
        "z,b,a"
    );
}

#[test]
fn proxy_over_shaped_target() {
    assert_eq!(
        run(r#"
            const target = {a: 1, b: 2};
            const log = [];
            const p = new Proxy(target, {
                get(t, k, r) { if (typeof k === 'string') log.push('g' + k); return Reflect.get(t, k, r); },
                deleteProperty(t, k) { log.push('d' + k); return Reflect.deleteProperty(t, k); },
            });
            p.a; delete p.b; p.c = 3;
            [Object.keys(target).join(''), log.join('')].join('|')
        "#),
        "ac|gadb"
    );
}

#[test]
fn getownpropertydescriptor_across_modes() {
    assert_eq!(
        run(r#"
            const o = {a: 1, b: 2};
            const d1 = Object.getOwnPropertyDescriptor(o, 'a');
            delete o.b; // demote
            const d2 = Object.getOwnPropertyDescriptor(o, 'a');
            [d1.value, d1.writable, d1.enumerable, d1.configurable,
             d2.value, d2.writable, d2.enumerable, d2.configurable].join()
        "#),
        "1,true,true,true,1,true,true,true"
    );
}

#[test]
fn many_index_keys_demote_but_stay_correct() {
    // Integer-key spam on a non-array crosses the shaped→dictionary bound;
    // ordering (indices ascending first) and values must be unaffected.
    assert_eq!(
        run(r#"
            const o = {name: 'grid'};
            for (let i = 0; i < 20; i++) o[i] = i * i;
            Object.keys(o).length + ':' + o[19] + ':' + Object.keys(o)[0]
              + ':' + Object.keys(o)[20]
        "#),
        "21:361:0:name"
    );
}

#[test]
fn wide_objects_use_index_lookup() {
    // Cross the chain-walk → per-shape index threshold (8) and keep going.
    assert_eq!(
        run(r#"
            const o = {};
            for (let i = 0; i < 40; i++) o['k' + i] = i;
            let sum = 0;
            for (let i = 0; i < 40; i++) sum += o['k' + i];
            sum + ':' + Object.keys(o).length + ':' + o.k39
        "#),
        "780:40:39"
    );
}

#[test]
fn shaped_objects_in_maps_and_stringify_of_demoted() {
    assert_eq!(
        run(r#"
            const o = {a: 1, b: 2, c: 3};
            delete o.b;
            o.d = 4;
            JSON.stringify(o)
        "#),
        r#"{"a":1,"c":3,"d":4}"#
    );
}

#[test]
fn prototype_mutation_does_not_disturb_shapes() {
    // Proto changes do NOT demote (the shape holds no proto); lookups after
    // a proto swap must see the new chain.
    assert_eq!(
        run(r#"
            const o = {a: 1};
            const proto1 = {p: 'one'}, proto2 = {p: 'two'};
            Object.setPrototypeOf(o, proto1);
            const before = o.p;
            Object.setPrototypeOf(o, proto2);
            o.b = 2; // still appendable (still shaped or dict — unobservable)
            [before, o.p, Object.keys(o).join('')].join('|')
        "#),
        "one|two|ab"
    );
}

#[test]
fn replay_identical_across_engines() {
    // Two fresh engines running the same shape-heavy program must produce
    // identical output (shapes are derived from program behavior only).
    let src = r#"
        const rows = [];
        for (let i = 0; i < 25; i++) {
            const r = {i, sq: i * i, label: 'r' + i};
            if (i % 5 === 0) delete r.sq;
            if (i % 7 === 0) Object.defineProperty(r, 'hidden', {value: i, enumerable: false});
            rows.push(r);
        }
        JSON.stringify(rows)
    "#;
    let a = run(src);
    let b = run(src);
    assert_eq!(a, b);
    assert!(a.contains("\"label\":\"r24\""), "unexpected output: {a}");
}

#[test]
fn for_in_guard_and_cursor_hint_edges() {
    // The for-in fast path (shape-guarded liveness + the (object, key, slot)
    // cursor hint serving `o[k]` in the body) must be unobservable. Each
    // case here breaks one of its ingredients mid-loop.

    // Delete mid-loop (demotes to dictionary): the deleted-but-unvisited key
    // must be skipped, later keys still enumerate, and `o[k]` still reads
    // the live values.
    assert_eq!(
        run(r#"
            const o = {a: 1, b: 2, c: 3, d: 4};
            const seen = [];
            for (const k in o) {
                if (k === 'a') delete o.c;
                seen.push(k + '=' + o[k]);
            }
            seen.join()
        "#),
        "a=1,b=2,d=4"
    );

    // Add mid-loop (new shape): snapshot keys keep enumerating (the added
    // key is not yielded), and reads keep resolving.
    assert_eq!(
        run(r#"
            const o = {a: 1, b: 2};
            const seen = [];
            for (const k in o) { o.z = 9; seen.push(k + '=' + o[k]); }
            seen.join() + '|' + o.z
        "#),
        "a=1,b=2|9"
    );

    // Overwrite mid-loop: the hint carries a SLOT, not a value — `o[k]`
    // must observe the write that happened after the step.
    assert_eq!(
        run(r#"
            const o = {a: 1, b: 2};
            const seen = [];
            for (const k in o) { o[k] = o[k] * 10; seen.push(k + '=' + o[k]); }
            seen.join()
        "#),
        "a=10,b=20"
    );

    // defineProperty to an accessor mid-loop can keep the SAME shape (a
    // slot holds a value or an accessor pair; the shape only the key and
    // its attributes) — the hint must fall back so the getter actually runs.
    assert_eq!(
        run(r#"
            const o = {a: 1, b: 2};
            const seen = [];
            for (const k in o) {
                if (k === 'a') {
                    Object.defineProperty(o, 'b', { get() { return 77; }, enumerable: true });
                }
                seen.push(k + '=' + o[k]);
            }
            seen.join()
        "#),
        "a=1,b=77"
    );

    // The hint is keyed to ONE object: a same-shaped sibling read with the
    // same key must not be served from the enumerated object's slots.
    assert_eq!(
        run(r#"
            const o = {a: 1, b: 2};
            const p = {a: 10, b: 20};
            const seen = [];
            for (const k in o) seen.push(o[k] + '/' + p[k]);
            seen.join()
        "#),
        "1/10,2/20"
    );

    // Nested for-in over the same object: inner enumeration finishing must
    // not perturb the outer one's reads.
    assert_eq!(
        run(r#"
            const o = {a: 1, b: 2};
            const seen = [];
            for (const k in o) {
                for (const j in o) seen.push(k + j);
                seen.push(k + '=' + o[k]);
            }
            seen.join()
        "#),
        "aa,ab,a=1,ba,bb,b=2"
    );

    // Prototype-contributed keys disable the guard (they are not own):
    // deletes on the proto mid-loop must still be honored per the spec's
    // deleted-key skip.
    assert_eq!(
        run(r#"
            const proto = {p: 1, q: 2};
            const o = Object.create(proto);
            o.a = 0;
            const seen = [];
            for (const k in o) {
                if (k === 'a') delete proto.q;
                seen.push(k + '=' + o[k]);
            }
            seen.join()
        "#),
        "a=0,p=1"
    );

    // Index-like keys re-order ahead of names (no guard): order and reads
    // stay correct.
    assert_eq!(
        run(r#"
            const o = {b: 'B', 1: 'one', a: 'A', 0: 'zero'};
            const seen = [];
            for (const k in o) seen.push(k + '=' + o[k]);
            seen.join()
        "#),
        "0=zero,1=one,b=B,a=A"
    );
}

#[test]
fn for_in_plan_cache_respects_per_object_attributes() {
    // The for-in key plan is cached on the SHAPE, and so is enumerability:
    // an attribute change moves that one object to another shape. These
    // cases pin that the plan can never leak one object's attributes onto
    // a sibling that started at the same shape.

    // Same shape, different enumerability: the plan must not be applied to
    // the object that hid a key.
    assert_eq!(
        run(r#"
            const a = {x: 1, y: 2, z: 3};
            const b = {x: 1, y: 2, z: 3};
            Object.defineProperty(b, 'y', { enumerable: false });
            const ka = []; for (const k in a) ka.push(k);
            const kb = []; for (const k in b) kb.push(k);
            ka.join('') + '|' + kb.join('')
        "#),
        "xyz|xz"
    );

    // Order matters too: hide first, then enumerate the all-enumerable
    // sibling — whichever object primes the shape's plan, both stay right.
    assert_eq!(
        run(r#"
            const b = {x: 1, y: 2, z: 3};
            Object.defineProperty(b, 'y', { enumerable: false });
            const kb = []; for (const k in b) kb.push(k);
            const a = {x: 1, y: 2, z: 3};
            const ka = []; for (const k in a) ka.push(k);
            kb.join('') + '|' + ka.join('')
        "#),
        "xz|xyz"
    );

    // Re-enabling enumerability mid-life is observed on the next loop.
    assert_eq!(
        run(r#"
            const o = {p: 1, q: 2};
            Object.defineProperty(o, 'q', { enumerable: false });
            const one = []; for (const k in o) one.push(k);
            Object.defineProperty(o, 'q', { enumerable: true });
            const two = []; for (const k in o) two.push(k);
            one.join('') + '|' + two.join('')
        "#),
        "p|pq"
    );

    // Index keys make slot order differ from enumeration order, so the
    // shape carries no plan — the generic ordering must still hold, and
    // the `o[k]` reads must follow it.
    assert_eq!(
        run(r#"
            const o = {b: 'B', 2: 'two', a: 'A', 0: 'zero'};
            const seen = []; for (const k in o) seen.push(k + ':' + o[k]);
            seen.join()
        "#),
        "0:zero,2:two,b:B,a:A"
    );

    // Accessors are enumerated (and must run) even though the plan path
    // only proves enumerability, not data-ness.
    assert_eq!(
        run(r#"
            const o = { a: 1, get b() { return 'g'; }, c: 3 };
            const seen = []; for (const k in o) seen.push(k + '=' + o[k]);
            seen.join()
        "#),
        "a=1,b=g,c=3"
    );

    // A plan primed on a plain object must not be reused across a shape
    // that grew further (different shape node, different plan).
    assert_eq!(
        run(r#"
            const s = {m: 1, n: 2};
            const t = {m: 1, n: 2}; t.o = 3;
            const ks = []; for (const k in s) ks.push(k);
            const kt = []; for (const k in t) kt.push(k);
            ks.join('') + '|' + kt.join('')
        "#),
        "mn|mno"
    );
}

/// A property record is 24 bytes: growing it costs cache misses on every
/// object (8 bytes more measured about 9% more second-level misses). The
/// experimental `jit` feature fixes the record's layout for generated code,
/// which makes it larger, so the size is asserted for the default build.
#[cfg(not(feature = "jit"))]
#[test]
fn property_record_is_24_bytes() {
    assert_eq!(std::mem::size_of::<chidori_js::value::Property>(), 24);
}

/// A shaped object's slot is the 16-byte property kind alone; the
/// attributes are the shape's (the 24-byte record above is what a
/// dictionary-mode object stores). Measured on the console benchmark: 16
/// against 24 bytes a slot is about 10% fewer second-level cache misses.
#[cfg(not(feature = "jit"))]
#[test]
fn shaped_slot_is_16_bytes() {
    assert_eq!(std::mem::size_of::<chidori_js::value::PropertyKind>(), 16);
}

/// Attributes are part of the shape: two objects with the same keys but
/// different attributes have different shapes, changing an attribute keeps
/// the values and the key order, and a cached write never lands on a
/// property that became read-only.
#[test]
fn attributes_live_in_the_shape() {
    assert_eq!(
        run(r#"
            function mk() { return { a: 1, b: 2, c: 3 }; }
            function put(o, v) { o.b = v; return o.b; }
            const out = [];
            const o1 = mk(), o2 = mk();
            for (let i = 0; i < 50; i++) put(o1, i);
            Object.defineProperty(o1, 'b', { writable: false });
            out.push(put(o1, 99));
            out.push(put(o2, 7));
            Object.defineProperty(o2, 'a', { enumerable: false });
            out.push(Object.keys(o2).join(''), o2.a, o2.b, o2.c);
            Object.defineProperty(o2, 'a', { enumerable: true });
            out.push(Object.keys(o2).join(''));
            const f = Object.freeze(mk());
            out.push(put(f, 5), Object.isFrozen(f), JSON.stringify(f));
            const s = Object.seal(mk());
            out.push(put(s, 5), Object.isSealed(s), delete s.a, JSON.stringify(s));
            Object.defineProperty(o1, 'c', { get() { return 'g'; } });
            out.push(o1.c, JSON.stringify(Object.getOwnPropertyDescriptor(o1, 'b')));
            out.join(',')
        "#),
        r#"49,7,bc,1,7,3,abc,2,true,{"a":1,"b":2,"c":3},5,true,false,{"a":1,"b":5,"c":3},g,{"value":49,"writable":false,"enumerable":true,"configurable":true}"#
    );
}

/// An object with a single property keeps it beside the object header
/// instead of in a separate slot buffer. Nothing about that may show:
/// growth, deletion, attribute changes, accessors, enumeration.
#[test]
fn single_property_objects_behave_like_any_other() {
    assert_eq!(
        run(r#"
            const out = [];
            function one(v) { return { a: v }; }
            function rd(o) { return o.a; }
            function wr(o, v) { o.a = v; return o.a; }
            const xs = [];
            for (let i = 0; i < 40; i++) xs.push(one(i));
            let s = 0;
            for (const o of xs) s += rd(o);
            out.push(s);
            for (const o of xs) wr(o, 2);
            out.push(xs.reduce((t, o) => t + o.a, 0));
            // grow one of them: the others keep reading through the same site
            xs[3].b = 'B'; xs[3].c = 'C';
            out.push(rd(xs[3]), xs[3].b, xs[3].c, Object.keys(xs[3]).join(''), rd(xs[4]));
            // delete the only property, then add again
            delete xs[5].a; out.push(rd(xs[5]), Object.keys(xs[5]).length);
            xs[5].a = 'again'; out.push(rd(xs[5]));
            // accessor in the only slot
            Object.defineProperty(xs[6], 'a', { get() { return 'got'; }, configurable: true });
            out.push(rd(xs[6]), wr(xs[6], 1));
            // read-only single slot
            Object.defineProperty(xs[7], 'a', { writable: false });
            out.push(wr(xs[7], 9));
            Object.freeze(xs[8]); out.push(wr(xs[8], 9), Object.isFrozen(xs[8]));
            // enumeration, spread, JSON, entries
            out.push(JSON.stringify(xs[9]), JSON.stringify({ ...xs[9], z: 1 }), Object.entries(xs[9]).join('|'));
            let ks = ''; for (const k in xs[10]) ks += k; out.push(ks);
            // constructor-built single field and a later second
            function Box(v) { this.v = v; }
            const bs = []; for (let i = 0; i < 20; i++) bs.push(new Box(i));
            bs[2].w = 5; out.push(bs.map(b => b.v).join(''), bs[2].w, JSON.stringify(bs[2]));
            // function prototype objects (one property: constructor)
            function F() {} out.push(F.prototype.constructor === F, Object.getOwnPropertyNames(F.prototype).join(''));
            F.prototype.m = function () { return 'm'; }; out.push(new F().m(), Object.keys(F.prototype).join(''));
            // Object.assign / defineProperties onto single
            const t = Object.assign({ q: 1 }, { q: 2 }); out.push(t.q);
            const u = { only: 1 }; Object.defineProperty(u, 'only', { enumerable: false }); out.push(Object.keys(u).length, u.only);
            const e = {}; e.x = 1; const e2 = structuredClone ? 0 : 0; out.push(JSON.stringify(e));
            const arr = []; arr.tag = 't'; out.push(arr.tag, arr.length);
            const sym = Symbol('s'); const so = { [sym]: 4 }; out.push(so[sym], Object.getOwnPropertySymbols(so).length);
            const idx = { 7: 'seven' }; idx[3] = 'three'; out.push(Object.keys(idx).join(''));
            out.join(',')
        "#),
        r#"780,80,2,B,C,abc,2,,0,again,got,got,2,2,true,{"a":2},{"a":2,"z":1},a,2,a,012345678910111213141516171819,5,{"v":2,"w":5},true,constructor,m,m,2,0,1,{"x":1},t,0,4,1,37"#
    );
}

/// `o[name] = value` that ADDS a property is answered from a cache keyed
/// by shape and key. The cache must notice everything `[[Set]]` consults:
/// setters and read-only properties appearing on the prototype chain,
/// non-extensible receivers, differing prototypes, index-like keys, proxies.
#[test]
fn cached_keyed_adds_follow_ordinary_set() {
    assert_eq!(
        run(r#"
            const out = [];
            function copy(src) { const dst = {}; for (const k in src) dst[k] = src[k]; return dst; }
            const srcs = [];
            for (let i = 0; i < 30; i++) srcs.push({ alpha: i, beta: i + 1, gamma_long_property_name: i + 2, d: 'x' });
            let acc = 0;
            for (const s of srcs) { const c = copy(s); acc += c.alpha + c.beta + c.gamma_long_property_name; out.length || out.push(Object.keys(c).join('|')); }
            out.push(acc);
            // a setter appears on Object.prototype mid-way: cached adds must notice
            function put(o, k, v) { o[k] = v; return o; }
            for (let i = 0; i < 20; i++) put({}, 'zeta', i);
            let seen = 0;
            Object.defineProperty(Object.prototype, 'zeta', { set(v) { seen += v; }, configurable: true });
            const z = put({}, 'zeta', 5);
            out.push(seen, Object.keys(z).length);
            delete Object.prototype.zeta;
            out.push(Object.keys(put({}, 'zeta', 6)).join(''));
            // read-only on the prototype
            Object.defineProperty(Object.prototype, 'eta', { value: 1, writable: false, configurable: true });
            for (let i = 0; i < 5; i++) out.push(Object.keys(put({}, 'eta', 2)).length);
            delete Object.prototype.eta;
            out.push(put({}, 'eta', 3).eta);
            // non-extensible and frozen receivers
            for (let i = 0; i < 20; i++) put({ a: 1 }, 'theta', i);
            const ne = Object.preventExtensions({ a: 1 }); put(ne, 'theta', 1); out.push(Object.keys(ne).join(''));
            const fr = Object.freeze({ a: 1 }); put(fr, 'theta', 1); out.push(Object.keys(fr).join(''));
            out.push((function () { 'use strict'; try { put(Object.freeze({ a: 1 }), 'theta', 1); return 'no'; } catch (e) { return e.constructor.name; } })());
            // class instances with a prototype setter for the key
            class P { set iota(v) { this._i = v * 2; } }
            for (let i = 0; i < 20; i++) put({}, 'iota', i);
            const p = put(new P(), 'iota', 21); out.push(p._i, Object.keys(p).join(''));
            // same key, objects whose prototype differs
            const protoA = { kappa: 'inherited' }; const oa = Object.create(protoA);
            for (let i = 0; i < 20; i++) put({}, 'kappa', i);
            put(oa, 'kappa', 'own'); out.push(oa.kappa, protoA.kappa, Object.keys(oa).join(''));
            // index-like and special keys go the long way
            const ix = {}; put(ix, '3', 'three'); put(ix, 'length', 9); put(ix, '-0', 1); put(ix, 'b', 2); put(ix, '1', 'one');
            out.push(Object.keys(ix).join(','));
            const arr = []; put(arr, 'name', 'n'); put(arr, '0', 'zero'); out.push(arr.length, arr.name, arr[0]);
            // proxy receiver / proxy prototype
            let traps = 0; const px = new Proxy({}, { set(t, k, v) { traps++; t[k] = v; return true; } });
            put(px, 'lambda', 1); const ch = Object.create(px); put(ch, 'lambda', 2); out.push(traps, Object.keys(ch).length);
            // many distinct keys on one shape lineage, twice (second pass hits the cache)
            function build(n) { const o = {}; for (let i = 0; i < n; i++) o['k' + i] = i; return o; }
            const b1 = build(40), b2 = build(40); out.push(Object.keys(b1).length, b2.k39, JSON.stringify(build(3)));
            // values survive GC-ish churn
            const keep = []; for (let i = 0; i < 2000; i++) { const o = {}; o['name'] = 'n' + i; o['val'] = { i }; keep.push(o); }
            out.push(keep[1999].name, keep[1234].val.i);
            out.join(';')
        "#),
        r#"alpha|beta|gamma_long_property_name|d;1395;5;0;zeta;0;0;0;0;0;3;a;a;no;42;_i;own;inherited;kappa;1,3,length,-0,b;1;n;zero;2;0;40;39;{"k0":0,"k1":1,"k2":2};n1999;1234"#
    );
}

#[test]
fn typed_array_elements_are_enumerable_own_properties() {
    // Integer-indexed elements are enumerable own data properties
    // (10.4.5.1): every EnumerableOwnProperties / CopyDataProperties user
    // must see them, not only Object.keys.
    assert_eq!(
        run(r#"
            const ta = new Uint8Array([7, 8]);
            const {...rest} = ta;
            [JSON.stringify(ta), JSON.stringify({...ta}),
             JSON.stringify(Object.assign({}, ta)), JSON.stringify(rest),
             JSON.stringify(Object.entries(ta)),
             JSON.stringify(Object.values(new Float64Array(2)))].join(' ')
        "#),
        r#"{"0":7,"1":8} {"0":7,"1":8} {"0":7,"1":8} {"0":7,"1":8} [["0",7],["1",8]] [0,0]"#
    );
}

#[test]
fn copy_data_properties_rereads_each_descriptor() {
    // CopyDataProperties and Object.assign read each key's descriptor just
    // before copying it: a getter that deletes a later key, or makes it
    // non-enumerable, keeps it out of the copy.
    assert_eq!(
        run(r#"
            const s = Symbol('s');
            function mk() {
                const o = { get a() {
                    delete this.b;
                    delete this[s];
                    Object.defineProperty(this, 'c', {enumerable: false});
                    return 1;
                }, b: 2, c: 3, d: 4 };
                o[s] = 5;
                return o;
            }
            const {...rest} = mk();
            const out = [Object.assign({}, mk()), {...mk()}, rest];
            out.map(o => Reflect.ownKeys(o).map(String).join()).join(' ')
        "#),
        "a,d a,d a,d"
    );
    // A Proxy source sees getOwnPropertyDescriptor and get interleaved.
    assert_eq!(
        run(r#"
            const log = [];
            const p = new Proxy({a: 1, b: 2}, {
                getOwnPropertyDescriptor(t, k) { log.push('gopd ' + k); return Reflect.getOwnPropertyDescriptor(t, k); },
                get(t, k) { log.push('get ' + k); return t[k]; },
            });
            Object.assign({}, p); ({...p});
            log.join()
        "#),
        "gopd a,get a,gopd b,get b,gopd a,get a,gopd b,get b"
    );
}

#[test]
fn json_stringify_orders_index_keys_first() {
    // SerializeJSONObject walks EnumerableOwnProperties, i.e.
    // [[OwnPropertyKeys]] order: integer indices ascending, then strings in
    // insertion order — not the order the keys were added.
    assert_eq!(
        run(r#"
            const a = {length: 3}; a[0] = 1;
            const b = {x: 1}; b[2] = 2; b[1] = 3;
            const c = {length: 2}; Array.prototype.push.call(c, 'v');
            [JSON.stringify(a), JSON.stringify(b), JSON.stringify(c),
             JSON.stringify({nested: b})].join(' ')
        "#),
        r#"{"0":1,"length":3} {"1":3,"2":2,"x":1} {"2":"v","length":3} {"nested":{"1":3,"2":2,"x":1}}"#
    );
}

#[test]
fn json_stringify_asks_a_bigint_member_for_to_json() {
    // SerializeJSONProperty looks up toJSON on a BigInt value too, so a
    // BigInt.prototype.toJSON serializes a BigInt member of a plain object;
    // without one it is still a TypeError.
    assert_eq!(
        run(r#"
            const plain = (() => { try { JSON.stringify({a: 1n}); return 'no error'; }
                                   catch (e) { return e.constructor.name; } })();
            BigInt.prototype.toJSON = function () { return this.toString() + 'n'; };
            const out = [plain, JSON.stringify({a: 1n, b: [2n]}), JSON.stringify(3n)].join(' ');
            delete BigInt.prototype.toJSON;
            out
        "#),
        r#"TypeError {"a":"1n","b":["2n"]} "3n""#
    );
}
