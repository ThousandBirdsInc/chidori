use chidori_js::Engine;

fn run(src: &str) -> String {
    let mut e = Engine::new();
    match e.eval(src) {
        Ok(v) => e.vm.to_string_lossy(&v),
        Err(err) => format!("ERR: {err}"),
    }
}
fn console(src: &str) -> String {
    let mut e = Engine::new();
    if let Err(err) = e.eval(src) {
        return format!("ERR: {err}");
    }
    e.console().join("\n")
}

#[test]
fn arithmetic() {
    assert_eq!(run("1 + 2 * 3"), "7");
    assert_eq!(run("(1 + 2) * 3"), "9");
    assert_eq!(run("10 % 3"), "1");
    assert_eq!(run("2 ** 10"), "1024");
    assert_eq!(run("'a' + 'b' + 'c'"), "abc");
    assert_eq!(run("1 + '2'"), "12");
    assert_eq!(run("'5' * 2"), "10");
}

#[test]
fn realistic_large_allocations_succeed() {
    // Sizes that real (agent-generated) JS produces must not trip the
    // engine's DoS caps: production engines handle all of these.
    assert_eq!(run("const a = []; a[2_000_000] = 'x'; a.length"), "2000001");
    assert_eq!(run("new Array(2_000_000).length"), "2000000");
    assert_eq!(
        run("new Array(2_000_000).fill(1).reduce((s, x) => s + x, 0)"),
        "2000000"
    );
    assert_eq!(run("'x'.repeat(20_000_000).length"), "20000000");
    // A `length` beyond the dense-storage cap is a SPARSE array: honoured
    // (the spec allows up to 2^32-1) and backed by no allocation at all.
    assert_eq!(run("new Array(2**31).length"), "2147483648");
    assert_eq!(run("const b = []; b[2**31] = 'x'; b.length"), "2147483649");
    // The caps still exist for hostile sizes — and throw catchably: past the
    // spec's own 2^32-1 bound, and for anything that would MATERIALIZE more
    // than the cap allows.
    let out = run("try { new Array(2**32) } catch (e) { e instanceof RangeError }");
    assert_eq!(out, "true");
    let out = run("try { Array.from({length: 2**31}) } catch (e) { e instanceof RangeError }");
    assert_eq!(out, "true");
}

#[test]
fn string_growth_is_bounded() {
    // A doubling loop must hit the string-length cap and throw RangeError rather
    // than allocating without bound (sandbox heap-DoS guard). Both the `+`
    // operator and template-literal joining are capped.
    let out = run("let s='x'; for (let i=0;i<40;i++) s += s; s.length");
    assert!(
        out.contains("RangeError"),
        "expected RangeError, got: {out}"
    );
    let out = run("let t='y'; for (let i=0;i<40;i++) t = `${t}${t}`; t.length");
    assert!(
        out.contains("RangeError"),
        "expected RangeError, got: {out}"
    );
    // A legitimately large-but-bounded string is still fine.
    assert_eq!(run("'ab'.repeat(1000).length"), "2000");
}

#[test]
fn variables_and_scope() {
    assert_eq!(run("let x = 5; x = x + 1; x"), "6");
    assert_eq!(run("const a = 1, b = 2; a + b"), "3");
    assert_eq!(run("let x = 1; { let x = 2; } x"), "1");
    assert_eq!(run("var x = 1; { var x = 2; } x"), "2");
}

#[test]
fn functions_and_closures() {
    assert_eq!(run("function add(a, b) { return a + b; } add(3, 4)"), "7");
    assert_eq!(run("const f = (x) => x * 2; f(21)"), "42");
    assert_eq!(run("function counter() { let n = 0; return () => ++n; } const c = counter(); c(); c(); c()"), "3");
    assert_eq!(
        run("const fib = n => n < 2 ? n : fib(n-1) + fib(n-2); fib(10)"),
        "55"
    );
}

#[test]
fn closures_in_loops() {
    assert_eq!(run("let fns = []; for (let i = 0; i < 3; i++) { fns.push(() => i); } fns[0]() + ',' + fns[1]() + ',' + fns[2]()"), "0,1,2");
}

#[test]
fn control_flow() {
    assert_eq!(
        run("let s = 0; for (let i = 1; i <= 10; i++) s += i; s"),
        "55"
    );
    assert_eq!(
        run("let s = 0; let i = 0; while (i < 5) { s += i; i++; } s"),
        "10"
    );
    assert_eq!(
        run("let x = 3; let r; if (x > 2) r = 'big'; else r = 'small'; r"),
        "big"
    );
    assert_eq!(run("let s = 0; for (const x of [1,2,3,4]) s += x; s"), "10");
}

#[test]
fn objects_and_arrays() {
    assert_eq!(run("const o = { a: 1, b: 2 }; o.a + o.b"), "3");
    assert_eq!(
        run("const a = [1,2,3]; a.map(x => x * 2).join(',')"),
        "2,4,6"
    );
    assert_eq!(
        run("[1,2,3,4,5].filter(x => x % 2 === 0).reduce((a,b) => a+b, 0)"),
        "6"
    );
    assert_eq!(run("const { x, y } = { x: 10, y: 20 }; x + y"), "30");
    assert_eq!(
        run("const [a, ...rest] = [1,2,3,4]; rest.join('-')"),
        "2-3-4"
    );
    assert_eq!(
        run("JSON.stringify({a: 1, b: [2, 3]})"),
        r#"{"a":1,"b":[2,3]}"#
    );
    assert_eq!(run("JSON.parse('{\"x\": 42}').x"), "42");
}

#[test]
fn subclassing_native_collections() {
    // `class X extends Set/Map {}` — super() initializes the exotic internal slot.
    assert_eq!(
        run("class S extends Set {} const s=new S([1,2,2,3]); s instanceof Set && s instanceof S ? s.size : -1"),
        "3"
    );
    assert_eq!(
        run("class M extends Map {} const m=new M([['a',1]]); m instanceof Map && m.get('a')"),
        "1"
    );
}

#[test]
fn regexp_d_flag_indices() {
    // The `d` flag adds `.indices` (start/end pairs) to the match result.
    assert_eq!(run("/b(c)/d.exec('abcd').indices[0].join(',')"), "1,3");
    assert_eq!(run("/b(c)/d.exec('abcd').indices[1].join(',')"), "2,3");
    assert_eq!(run("/x/.exec('x').indices"), "undefined"); // no `d` flag
                                                           // Named groups land in `.indices.groups`.
    assert_eq!(
        run("/(?<g>c)/d.exec('abc').indices.groups.g.join(',')"),
        "2,3"
    );
}

#[test]
fn regexp_escape_static() {
    assert_eq!(run("RegExp.escape('a.b')"), "\\x61\\.b"); // leading 'a' → \x61, '.' → \.
    assert_eq!(run("RegExp.escape('.b')"), "\\.b");
    assert_eq!(run("RegExp.escape('(x)')"), "\\(x\\)");
    assert_eq!(run("RegExp.escape('a b').includes('\\\\x20')"), "true"); // space hex-escaped
    assert_eq!(run("typeof RegExp.escape"), "function");
    assert_eq!(
        run("try { RegExp.escape(42); 'no-throw' } catch(e){ e.constructor.name }"),
        "TypeError"
    );
}

#[test]
fn private_method_call_brand_checks() {
    // Calling a private method on an instance works.
    assert_eq!(
        run("class C { #m(){ return 42; } go(){ return this.#m(); } } new C().go()"),
        "42"
    );
    // Calling it on a foreign object throws a TypeError (brand check).
    assert_eq!(
        run("class C { #m(){ return 1; } probe(o){ try { o.#m(); return 'no-throw'; } catch(e){ return e.constructor.name; } } } new C().probe({})"),
        "TypeError"
    );
}

#[test]
fn classes() {
    assert_eq!(run("class Point { constructor(x, y) { this.x = x; this.y = y; } sum() { return this.x + this.y; } } new Point(3, 4).sum()"), "7");
    assert_eq!(
        run("class A { greet() { return 'hi'; } } class B extends A { } new B().greet()"),
        "hi"
    );
    assert_eq!(run("class Animal { constructor(n) { this.name = n; } } class Dog extends Animal { constructor(n) { super(n); this.kind = 'dog'; } } const d = new Dog('Rex'); d.name + ':' + d.kind"), "Rex:dog");
}

#[test]
fn strings_and_templates() {
    assert_eq!(
        run("const n = 42; `the answer is ${n}`"),
        "the answer is 42"
    );
    assert_eq!(
        run("'hello world'.split(' ').map(s => s.toUpperCase()).join('_')"),
        "HELLO_WORLD"
    );
    assert_eq!(run("'abc'.repeat(3)"), "abcabcabc");
}

#[test]
fn exceptions() {
    assert_eq!(
        run("try { throw new Error('boom'); } catch (e) { e.message }"),
        "boom"
    );
    assert_eq!(
        run("let r = ''; try { throw 1; } catch (e) { r = 'caught'; } finally { r += '+fin'; } r"),
        "caught+fin"
    );
    assert_eq!(
        run("function f() { try { return 'try'; } finally { } } f()"),
        "try"
    );
}

#[test]
fn finally_runs_on_nonlocal_completion() {
    // `return` through finally runs the finalizer.
    assert_eq!(
        run("let r=''; function f(){ try { return 'v'; } finally { r+='F'; } } let v=f(); r+v"),
        "Fv"
    );
    // A `return` in finally overrides the try's return.
    assert_eq!(
        run("function g(){ try { return 1; } finally { return 2; } } g()"),
        "2"
    );
    // Nested finallys all run, innermost first, on return.
    assert_eq!(
        run("let o=''; function h(){ try { try { return 'z'; } finally { o+='IN '; } } finally { o+='OUT'; } } let z=h(); o+'|'+z"),
        "IN OUT|z"
    );
    // `break` through finally runs it.
    assert_eq!(
        run("let r=''; for (let i=0;i<3;i++){ try { if(i===1) break; r+='b'+i; } finally { r+='F'+i; } } r"),
        "b0F0F1"
    );
    // `continue` through finally runs it but keeps looping.
    assert_eq!(
        run("let r=''; for (let i=0;i<3;i++){ try { if(i===1) continue; r+='x'+i; } finally { r+='C'+i; } } r"),
        "x0C0C1x2C2"
    );
    // Exception through finally still propagates to an outer catch.
    assert_eq!(
        run("let r=''; try { try { throw 'e'; } finally { r+='F'; } } catch(e){ r+='C'+e; } r"),
        "FCe"
    );
}

#[test]
fn array_destructuring_closes_iterator() {
    // Pattern with fewer targets than the iterable yields → IteratorClose runs.
    assert_eq!(
        run("let log=''; const it={ [Symbol.iterator](){ let n=0; return { next(){ return {value:n++,done:false}; }, return(){ log+='R'; return {done:true}; } }; } }; \
             const [a,b]=it; log+':'+a+b"),
        "R:01"
    );
    // A throw during a default expression closes the iterator (the iterator
    // yields `undefined` so the default actually evaluates).
    assert_eq!(
        run("let log=''; const it={ [Symbol.iterator](){ return { next(){ return {value:undefined,done:false}; }, return(){ log+='R'; return {done:true}; } }; } }; \
             try { const [x, y = (()=>{throw 'e'})()] = it; } catch(e){ log+='C'+e; } log"),
        "RCe"
    );
    // A rest element consumes to done → no close.
    assert_eq!(
        run("let log=''; const it={ [Symbol.iterator](){ let n=0; return { next(){ return n<2?{value:n++,done:false}:{value:undefined,done:true}; }, return(){ log+='R'; return {done:true}; } }; } }; \
             const [first, ...rest]=it; log+':'+first+':'+rest.join(',')"),
        ":0:1"
    );
    // Assignment-form destructuring (and `for ([a] of …)`) also closes.
    assert_eq!(
        run("let log=''; let a,b; const it={ [Symbol.iterator](){ let n=0; return { next(){ return {value:n++,done:false}; }, return(){ log+='R'; return {done:true}; } }; } }; \
             [a,b]=it; log+':'+a+b"),
        "R:01"
    );
}

#[test]
fn generator_return_runs_finally() {
    // `.return()` on a generator suspended inside try/finally runs the finalizer.
    assert_eq!(
        run(
            "let log=''; function* g(){ try { yield 1; yield 2; } finally { log+='F'; } } \
             const it=g(); it.next(); const r=it.return(99); log+':'+r.value+':'+r.done"
        ),
        "F:99:true"
    );
    // A `yield` in the finally traps the return (re-suspends), then completes.
    assert_eq!(
        run("function* g(){ try { yield 1; } finally { yield 2; } } \
             const it=g(); it.next(); const a=it.return(7); const b=it.next(); \
             a.value+','+a.done+'|'+b.value+','+b.done"),
        "2,false|7,true"
    );
    // `.return()` before the body starts just completes (no finally to run).
    assert_eq!(
        run(
            "let log=''; function* g(){ try { yield 1; } finally { log+='F'; } } \
             const it=g(); const r=it.return(5); log+':'+r.value+':'+r.done"
        ),
        ":5:true"
    );
}

#[test]
fn for_of_closes_iterator_on_abrupt_exit() {
    // `break` out of for-of calls the iterator's return().
    assert_eq!(
        run(
            "let log=''; const it={ [Symbol.iterator](){ let n=0; return { next(){ return {value:n++,done:false}; }, return(){ log+='R'; return {done:true}; } }; } }; \
             for (const x of it){ log+=x; if(x===1) break; } log"
        ),
        "01R"
    );
    // Normal exhaustion does NOT call return() (iterator closed itself).
    assert_eq!(
        run(
            "let log=''; const it={ [Symbol.iterator](){ let n=0; return { next(){ return n<2?{value:n++,done:false}:{value:undefined,done:true}; }, return(){ log+='R'; return {done:true}; } }; } }; \
             for (const x of it){ log+=x; } log"
        ),
        "01"
    );
    // `return` out of for-of closes the iterator.
    assert_eq!(
        run(
            "let log=''; const it={ [Symbol.iterator](){ let n=0; return { next(){ return {value:n++,done:false}; }, return(){ log+='R'; return {done:true}; } }; } }; \
             function f(){ for (const x of it){ log+=x; if(x===0) return; } } f(); log"
        ),
        "0R"
    );
}

#[test]
fn higher_order_and_spread() {
    assert_eq!(run("Math.max(...[3, 1, 4, 1, 5, 9, 2, 6])"), "9");
    assert_eq!(
        run("const o = {...{a:1}, ...{b:2}}; JSON.stringify(o)"),
        r#"{"a":1,"b":2}"#
    );
    assert_eq!(run("[...[1,2], ...[3,4]].join(',')"), "1,2,3,4");
}

#[test]
fn console_output() {
    assert_eq!(console("console.log('hello', 42, true)"), "hello 42 true");
    assert_eq!(console("console.log([1, 2, 3])"), "[ 1, 2, 3 ]");
    assert_eq!(
        console("console.log({a: 1, b: 'two'})"),
        "{ a: 1, b: 'two' }"
    );
}

#[test]
fn default_sort_precomputed_keys() {
    // The all-primitive default sort takes the precomputed-ToString-keys
    // fast path (`sort_default_primitive`); these pin that its results are
    // exactly the spec's per-comparison SortCompare order.
    // Numbers sort as STRINGS under the default comparator.
    assert_eq!(run("[10, 9, 100, 1].sort().join(',')"), "1,10,100,9");
    // Mixed primitives: numeric strings interleave with numbers; booleans
    // and null stringify for the SORT (null lands between "false" and
    // "true") — join() then renders the null element as "" per spec.
    assert_eq!(
        run(r#"[10, "9", 2, true, null, "abc", false].sort().join('|')"#),
        "10|2|9|abc|false||true"
    );
    // -0 stringifies as "0" and holds its slot; NaN sorts as "NaN".
    assert_eq!(
        run("const a=[-0, NaN, 0, 1]; a.sort(); (Object.is(a[0],-0)) + ',' + a.join(',')"),
        "true,0,0,1,NaN"
    );
    // Stability: equal keys keep original order (indices via epsilon tags).
    assert_eq!(
        run(
            r#"const a=[{k:"b",i:0},{k:"a",i:1},{k:"b",i:2}].map(o=>o); const s=["b","a","b"]; const t=[0,1,2]; const z=t.map((i)=>({toString(){return s[i];}, i})); z.sort(); z.map(o=>o.i).join(',')"#
        ),
        "1,0,2"
    );
    // An OBJECT element keeps the per-comparison path (its toString runs
    // user code) — order still correct.
    assert_eq!(
        run(r#"const o={toString(){return "5";}}; [7,o,3,"4"].sort().map(String).join(',')"#),
        "3,4,5,7"
    );
    // A Symbol element throws TypeError (never silently stringified).
    assert!(run("[Symbol(), 1].sort()").contains("TypeError"));
    // Undefineds sort to the end without entering the key path.
    assert_eq!(
        run("[undefined, 2, 10, undefined, 1].sort().map(String).join(',')"),
        "1,10,2,undefined,undefined"
    );
    // Non-ASCII keys: UTF-16 code-unit order (astral pairs before U+E000+).
    assert_eq!(run(r#"["￿", "a", "𐀀"].sort().join(',')"#), "a,𐀀,￿");
    // toSorted shares the same path.
    assert_eq!(run("[3,20,1].toSorted().join(',')"), "1,20,3");
}

#[test]
fn optional_call_on_member_short_circuits() {
    // `o.m?.()` with a missing/nullish method short-circuits to undefined —
    // it must NOT try to call undefined (zod v4's issue formatter relies on
    // this: `iss.inst?._zod.def?.error?.(iss)`).
    assert_eq!(run("const o = {}; String(o.m?.())"), "undefined");
    assert_eq!(run("const o = { m: null }; String(o.m?.())"), "undefined");
    assert_eq!(run("const o = { m: () => 7 }; String(o.m?.())"), "7");
    assert_eq!(
        run("const o = { k: {} }; String(o.k.m?.(1, 2))"),
        "undefined"
    );
    // Computed member callee.
    assert_eq!(run("const o = {}; String(o['m']?.())"), "undefined");
    assert_eq!(
        run("const o = { m: (x) => x + 1 }; String(o['m']?.(1))"),
        "2"
    );
    // Bare callee (was already correct).
    assert_eq!(run("const f = undefined; String(f?.())"), "undefined");
    // Arguments are NOT evaluated when the call short-circuits.
    assert_eq!(
        run("let hit = 0; const o = {}; o.m?.(hit = 1); String(hit)"),
        "0"
    );
    // The chain result feeds ?? and further chaining like the spec says.
    assert_eq!(
        run("const iss = { inst: { d: {} } }; String(iss.inst?.d?.error?.(iss) ?? 'fallback')"),
        "fallback"
    );
    // Longer chain after the optional call keeps short-circuiting.
    assert_eq!(
        run("const o = {}; String(o.m?.().deeper.prop)"),
        "undefined"
    );
}

/// A function that reads `arguments[i]` and nothing else of `arguments`
/// still needs the whole argument list when a built-in calls it again
/// with a frame from the pool.
#[test]
fn indexed_arguments_read_in_a_repeated_callback() {
    assert_eq!(
        run(
            "'use strict'; function cb(v, i) { return typeof arguments[2]; } \
             const out = []; [9, 12, 13].forEach(function (v, i, a) { out.push(cb(v, i, a)); }); \
             [9, 12].some(function (v, i) { out.push(typeof arguments[2]); return false; }); \
             out.join()"
        ),
        "object,object,object,object,object"
    );
    assert_eq!(
        run("'use strict'; 'abc12 def34'.replace(/([a-z]+)([0-9]+)/, \
             function () { return arguments[2] + arguments[1]; })"),
        "12abc def34"
    );
}

/// `indexOf` on two ASCII strings searches the bytes in place; every
/// other pair goes the code-unit way. Both must give the same answers,
/// for inline and heap strings, every position form, and an empty needle.
#[test]
fn index_of_ascii_and_general_agree() {
    let src = r#"
        var long = "the quick brown fox jumps over the lazy dog -- twice";
        var out = [];
        var hays = ["", "a", "--x", "background-color", long, long + long];
        var needles = ["", "-", "--", "o", "the", "dog -- twice", "zz", long];
        var positions = [undefined, 0, 1, 5, -3, 1e9, NaN, "2", Infinity, 2.9];
        for (var h of hays) for (var n of needles) for (var p of positions) {
            var got = p === undefined ? h.indexOf(n) : h.indexOf(n, p);
            // The same search with a non-ASCII character on both sides
            // (so neither string is ASCII), shifted back by one.
            var wide = ("é" + h).indexOf(n, p === undefined ? 1 : Math.max(0, Math.min(h.length, Math.trunc(Number(p)) || 0)) + 1);
            var want = wide < 0 ? -1 : wide - 1;
            if (got !== want) out.push([h.length, n, String(p), got, want].join("/"));
        }
        // Coercion order and non-string operands still take the general path.
        var order = [];
        "abc".indexOf({ toString() { order.push("s"); return "c"; } },
                      { valueOf() { order.push("p"); return 0; } });
        out.push(order.join(""));
        out.push("a1b".indexOf(1), "undefined".indexOf(), "😀x".indexOf("x"));
        out.push(String.prototype.indexOf.call(12345, "34"));
        out.join(",")
    "#;
    assert_eq!(run(src), "sp,1,0,2,2");
}

/// The comparison and `typeof` paths chosen by a value's kind, end to end.
#[test]
fn equality_and_typeof_by_kind() {
    let src = r#"
        var o = {}, f = function () {}, s = Symbol("s"), long = "a string too long to be stored inline";
        var vals = [o, {}, f, 0, -0, 1.5, NaN, true, false, null, undefined, s, 10n, 10n, "", "ab", "ab", long, long + ""];
        var out = [];
        for (var i = 0; i < vals.length; i++) {
            var row = "";
            for (var j = 0; j < vals.length; j++) {
                var a = vals[i], b = vals[j];
                var strict = a === b, loose = a == b;
                if ((a !== b) === strict || (a != b) === loose) row += "!";
                row += strict ? "S" : loose ? "L" : ".";
            }
            out.push(row);
        }
        var types = vals.map(function (v) { return typeof v; }).join(" ");
        var isFn = vals.filter(function (v) { return "function" === typeof v && typeof v !== "object"; }).length;
        var truthy = vals.map(function (v) { return v ? 1 : 0; }).join("");
        var k = vals.map(function (v) { return (v === "ab" ? "s" : "") + (v == "ab" ? "l" : "") + (v !== 1.5 ? "" : "n") + (v != 0 ? "" : "z"); }).join("|");
        out.join("\n") + "\n" + types + "\n" + isFn + "\n" + truthy + "\n" + k
    "#;
    let expected = [
        "S..................",
        ".S.................",
        "..S................",
        "...SS...L.....L....",
        "...SS...L.....L....",
        ".....S.............",
        "...................",
        ".......S...........",
        "...LL...S.....L....",
        ".........SL........",
        ".........LS........",
        "...........S.......",
        "............SS.....",
        "............SS.....",
        "...LL...L.....S....",
        "...............SS..",
        "...............SS..",
        ".................SS",
        ".................SS",
        "object object function number number number number boolean boolean object undefined symbol bigint bigint string string string string string",
        "1",
        "1110010100011101111",
        "|||z|z|n|||z||||||z|sl|sl||",
    ]
    .join("\n");
    assert_eq!(run(src), expected);
}

/// `dst[name] = value` adding the property, served from the VM's table of
/// shape transitions: far more transitions than the table holds, and the
/// receivers a remembered append must not be used for (a setter or a
/// read-only property up the chain, a non-extensible or frozen object, a
/// proxy, an array, symbol and non-ASCII keys, a prototype that changes
/// afterwards). Expected values are V8's.
#[test]
fn keyed_writes_that_add_a_property() {
    let src = r##"
        var out = [];
        // Many more (shape, key) pairs than the table has entries: 40 key sets of
        // 40 keys, copied twice over.
        var total = 0;
        for (var round = 0; round < 2; round++) {
            for (var s = 0; s < 40; s++) {
                var src = {};
                for (var k = 0; k < 40; k++) src["k" + ((s * 7 + k * 3) % 97)] = s * 100 + k;
                var dst = {};
                for (var name in src) dst[name] = src[name];
                var names = Object.keys(dst);
                if (names.join() !== Object.keys(src).join()) out.push("order " + s);
                for (var i = 0; i < names.length; i++) total += dst[names[i]];
            }
        }
        out.push(total);
        // The same copy loop meeting receivers the cached append must not serve.
        function copy(dst, src) { for (var name in src) dst[name] = src[name]; return dst; }
        var src = { a: 1, b: 2, c: 3 };
        for (var i = 0; i < 5; i++) copy({}, src);
        var hits = [];
        var withSetter = Object.create({ set b(v) { hits.push("set b " + v); } });
        copy(withSetter, src);
        out.push(Object.keys(withSetter).join(""), hits.join());
        var readOnly = Object.create(Object.defineProperty({}, "c", { value: 9, writable: false }));
        copy(readOnly, src);
        out.push(Object.keys(readOnly).join(""), readOnly.c);
        var sealed = Object.preventExtensions({ a: 0 });
        copy(sealed, src);
        out.push(JSON.stringify(sealed));
        var frozenKey = Object.freeze({ a: 7 });
        copy(frozenKey, src);
        out.push(JSON.stringify(frozenKey));
        var log = [];
        var proxy = new Proxy({}, { set: function (t, k, v) { log.push(k); t[k] = v * 2; return true; } });
        copy(proxy, src);
        out.push(log.join(""), JSON.stringify(proxy));
        var arr = copy([], { 0: "x", 2: "z", length: 5, name: "n" });
        out.push(arr.length, arr.name, 1 in arr);
        var sym = Symbol("s"), bySym = {};
        bySym[sym] = 1; bySym["é"] = 2; bySym["ключ-длинный-ключ"] = 3;
        out.push(Object.keys(copy({}, bySym)).join("|"), Object.getOwnPropertySymbols(copy({}, bySym)).length);
        // A prototype that gains a setter after the append was cached.
        var proto = {}, kids = [];
        for (var i = 0; i < 4; i++) { var kid = Object.create(proto); kid["late"] = i; kids.push(kid); }
        Object.defineProperty(proto, "late", { set: function (v) { hits.push("late " + v); } });
        var kid = Object.create(proto); kid["late"] = 9;
        out.push(Object.keys(kid).length, hits.join());
        out.join(";")
    "##;
    let expected = r##"6302400;ac;set b 2;ab;9;{"a":1};{"a":7};abc;{"a":2,"b":4,"c":6};5;n;false;é|ключ-длинный-ключ;0;0;set b 2,late 9"##;
    assert_eq!(run(src), expected);
}

/// One property read site answering for dozens of receivers: many shapes,
/// one shape under many prototypes (data properties, getters and absent
/// keys), and entries that stop being true (a method replaced or shadowed,
/// a prototype swapped, a key deleted, a key appearing on
/// `Object.prototype`). Expected values are V8's.
#[test]
fn property_reads_at_a_site_with_many_shapes() {
    let src = r##"
        var out = [];
        // One read site, forty receiver shapes, visited over and over.
        function readX(o) { return o.x; }
        var objs = [];
        for (var i = 0; i < 40; i++) {
            var o = {};
            for (var j = 0; j < i % 8; j++) o["pad" + i + "_" + j] = j;
            o.x = i;
            if (i % 3 === 0) o["tail" + i] = 1;
            objs.push(o);
        }
        var sum = 0;
        for (var r = 0; r < 30; r++) for (var i = 0; i < objs.length; i++) sum += readX(objs[(i * 7 + r) % 40]);
        out.push(sum);
        // One shape, many prototypes: the method read is answered per prototype.
        function Base() {}
        var classes = [];
        for (var i = 0; i < 36; i++) {
            (function (i) {
                function C() { this.a = 1; this.b = 2; }
                C.prototype = Object.create(Base.prototype);
                C.prototype.who = function () { return i; };
                if (i % 5 === 0) Object.defineProperty(C.prototype, "kind", { get: function () { return "g" + i; } });
                else if (i % 5 === 1) C.prototype.kind = "d" + i;
                classes.push(C);
            })(i);
        }
        function who(o) { return o.who(); }
        function kind(o) { return o.kind; }
        var insts = classes.map(function (C) { return new C(); });
        var acc = 0, kinds = "";
        for (var r = 0; r < 20; r++) for (var i = 0; i < insts.length; i++) acc += who(insts[(i * 5 + r) % 36]);
        for (var r = 0; r < 3; r++) for (var i = 0; i < insts.length; i++) kinds = kind(insts[i]) + "," + (r === 2 ? kinds : "");
        out.push(acc, kinds.split(",").slice(0, 8).join("/"));
        // Changes behind a remembered entry: a method replaced, a property that
        // starts shadowing, a prototype swapped, a key deleted.
        classes[3].prototype.who = function () { return 3000; };
        insts[4].who = function () { return 4000; };
        Object.setPrototypeOf(insts[5], classes[6].prototype);
        delete classes[7].prototype.who;
        Base.prototype.who = function () { return -1; };
        var after = [];
        for (var i = 0; i < 9; i++) after.push(who(insts[i]));
        out.push(after.join());
        Base.prototype.kind = "base";
        out.push(kind(insts[2]), kind(insts[0]), kind(insts[1]));
        // Dictionary-mode receivers and a key that is absent everywhere.
        function readMissing(o) { return o.missing; }
        var dicts = [];
        for (var i = 0; i < 12; i++) { var d = { a: 1, b: 2, c: 3 }; delete d.b; d["n" + i] = i; dicts.push(d); }
        var missing = 0;
        for (var r = 0; r < 5; r++) for (var i = 0; i < 40; i++) { if (readMissing(objs[i]) === undefined) missing++; if (readMissing(dicts[i % 12]) === undefined) missing++; }
        Object.prototype.missing = "found";
        out.push(missing, readMissing(objs[9]), readMissing(dicts[3]), readX(dicts[0]));
        delete Object.prototype.missing;
        out.push(readMissing(objs[9]));
        out.join(";")
    "##;
    let expected = r##"23400;12600;g35/undefined/undefined/undefined/d31/g30/undefined/undefined;0,1,2,3000,4000,6,6,-1,8;base;g0;d1;400;found;found;;"##;
    assert_eq!(run(src), expected);
}

/// `hasOwnProperty(k)`, `o[k]` and `o[k] = v` with a string key on a plain
/// object, answered from the VM's table of shape lookups: the same key text
/// stored inline, on the heap and as a rope; non-ASCII, index-like and
/// symbol keys; accessors, read-only and frozen properties; objects whose
/// shape changes between questions; receivers that are not plain objects;
/// and more keys than the table holds. Expected values are V8's.
#[test]
fn string_keys_looked_up_by_shape() {
    let src = r##"
        var out = [];
        var has = Object.prototype.hasOwnProperty;
        var o = { alpha: 1, beta: 2, "a longer key than fits inline": 3, "é": 4, 7: "seven" };
        Object.defineProperty(o, "getter", { get: function () { return "got"; }, enumerable: true });
        Object.defineProperty(o, "fixed", { value: "ro", writable: false, enumerable: false });
        var sym = Symbol("alpha");
        o[sym] = "sym";
        // The same key text stored three ways: a literal, a string built at run
        // time, and one that went through a rope.
        var built = ["al", "pha"].join(""), roped = "a longer key " + "than fits " + "inline";
        var keys = ["alpha", built, "beta", "gamma", "a longer key than fits inline", roped, "é", "é", "7", 7, "getter", "fixed", sym, "toString", "", "__proto__"];
        var row = "";
        for (var r = 0; r < 3; r++) {
            row = "";
            for (var i = 0; i < keys.length; i++) row += has.call(o, keys[i]) ? "1" : "0";
        }
        out.push(row);
        var reads = [];
        for (var r = 0; r < 3; r++) { reads = []; for (var i = 0; i < keys.length; i++) reads.push(typeof o[keys[i]] === "function" ? "fn" : String(o[keys[i]])); }
        out.push(reads.join(","));
        // Writes through the same keys: plain, read-only, accessor without setter,
        // absent (appends), and all of it again once the object is frozen.
        function writeAll(t, v) { "use strict"; var res = ""; for (var i = 0; i < keys.length; i++) { try { t[keys[i]] = v; res += "w"; } catch (e) { res += "x"; } } return res; }
        out.push(writeAll(o, 5), o.alpha, o.fixed, o.getter, o.gamma, o[""], Object.keys(o).length);
        Object.freeze(o);
        out.push(writeAll(o, 6), o.alpha, has.call(o, "delta"));
        // The answer follows the shape: the same keys asked of objects that gain,
        // lose and regain a property.
        var p = { one: 1, two: 2 }, q = { one: 1, two: 2 };
        var trace = "";
        function probe() { trace += (has.call(p, "three") ? "T" : "t") + (has.call(q, "three") ? "T" : "t") + (p["two"] === undefined ? "u" : "d") + ","; }
        probe(); p.three = 3; probe(); delete p.two; probe(); q.three = 3; probe(); p.two = 22; delete q.three; probe();
        out.push(trace, p["two"], Object.keys(p).join(""));
        // Receivers the lookup does not apply to.
        var px = new Proxy({ alpha: 1 }, { has: function () { return false; }, getOwnPropertyDescriptor: function (t, k) { return k === "ghost" ? { value: 1, configurable: true } : Reflect.getOwnPropertyDescriptor(t, k); } });
        var arr = ["x", , "z"]; arr.alpha = 1;
        var str = new String("hey");
        var fn = function () {}; fn.alpha = 1;
        out.push([px, arr, str, fn].map(function (t) { return ["alpha", "ghost", "0", "1", "length", "name"].map(function (k) { return has.call(t, k) ? 1 : 0; }).join(""); }).join("/"));
        out.push(arr["1"], arr["alpha"], str["1"], str["length"], fn["alpha"]);
        // 600 distinct keys on one shape family: more than the table remembers.
        var big = {}, okCount = 0;
        for (var i = 0; i < 600; i++) big["key" + i] = i;
        for (var r = 0; r < 2; r++) for (var i = 0; i < 700; i++) { var k = "key" + i; if (has.call(big, k) === (i < 600) && big[k] === (i < 600 ? i : undefined)) okCount++; }
        var small = [];
        for (var i = 0; i < 300; i++) { var s = {}; s["f" + (i % 50)] = i; s["g" + (i % 7)] = -i; small.push(s); }
        for (var i = 0; i < 300; i++) { if (has.call(small[i], "f" + (i % 50)) && !has.call(small[i], "f" + ((i + 1) % 50)) && small[i]["g" + (i % 7)] === -i) okCount++; }
        out.push(okCount);
        out.join(";")
    "##;
    let expected = r##"1110111111111000;1,1,2,undefined,3,3,4,4,seven,seven,got,ro,sym,fn,undefined,[object Object];wwwwwwwwwwxxwwww;5;ro;got;5;5;9;xxxxxxxxxxxxxxxw;5;false;ttd,Ttd,Ttu,TTu,Ttd,;22;onethreetwo;110000/101010/001110/100011;;1;e;3;1;1700"##;
    assert_eq!(run(src), expected);
}

/// A search for a pattern whose matches all begin with one of a few ASCII
/// code units starts only where one of them is. Patterns that qualify next
/// to ones that must not (ignore-case, unicode, negated classes, optional
/// or zero-width starts, non-ASCII literals), over a subject with
/// non-ASCII text and a lone surrogate, through `exec`, `replace`,
/// `search` and `split`, with `lastIndex` and sticky. Expected values are
/// V8's.
#[test]
fn regexp_search_skips_to_a_possible_first_unit() {
    let src = r##"
        var out = [];
        var ESC = { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" };
        function esc(s) { return String(s).replace(/[&<>"]/g, function (c) { return ESC[c]; }); }
        out.push(esc("plain text"), esc("a<b && c>\"d\""), esc(""), esc("<"), esc("naïve ☃ <snow> 😀&"), esc("\ud83d<\ude00"));
        // Searches whose matches begin with a known ASCII unit, against patterns
        // that look alike but do not.
        var subject = "xx-ab12 Ab_c9 Kelvin k9 été 9٣ a\nb";
        var pats = [/a/g, /[a-c]+\d/g, /\d+/g, /(?:ab|k)\d/g, /(a)|(k)/g, /a*b/g, /b?9/g, /[^a]9/g, /\bk/g, /(?=k)k9/g, /k/gi, /\d/gu, /[\d\s]/g, /a|é/g, /é/g, /[k-K]/g, /9$/gm, /(?<=b)\d/g, /x{2}-/g, /x{0}a/g, /b{1,}/g, /[a-]b/g];
        for (var i = 0; i < pats.length; i++) {
            var re = pats[i], found = [], m;
            while ((m = re.exec(subject)) !== null) { found.push(m.index + ":" + m[0].replace("\n", "N")); if (m[0] === "") re.lastIndex++; }
            out.push(found.join(" ") + "|" + subject.replace(re, "#").length + "|" + subject.search(re) + "|" + subject.split(re).length);
        }
        // lastIndex, sticky and the empty subject.
        var g = /b/g; g.lastIndex = 5;
        out.push(g.test("abcabcabc"), g.lastIndex, g.test("abcabcabc"), g.lastIndex, g.test("abcabcabc"), g.lastIndex);
        var y = /b/y;
        out.push(y.test("abc"), (y.lastIndex = 1, y.test("abc")), y.lastIndex, "bbxb".replace(/b/y, "!"), "abb".replace(/b/gy, "!"));
        out.push(/a/.exec(""), /a/g.test("\ud800"), "aXbXc".split(/X/).join(), "none".match(/[xyz]/), "😀a".search(/a/), "zzzz".replace(/[a-y]+/g, "!"));
        out.join(";")
    "##;
    let expected = r##"plain text;a&lt;b &amp;&amp; c&gt;&quot;d&quot;;;&lt;;naïve ☃ &lt;snow&gt; 😀&amp;;�&lt;�;3:a 31:a|34|3|3;3:ab1 11:c9|31|3|3;5:12 12:9 22:9 28:9|33|5|5;3:ab1 21:k9|31|3|3;3:a 21:k 31:a|34|3|10;3:ab 9:b 33:b|33|3|4;12:9 22:9 28:9|34|12|4;11:c9 21:k9 27: 9|31|11|4;21:k|34|21|2;21:k9|33|21|2;21:k|34|21|2;5:1 6:2 12:9 22:9 28:9|34|5|6;5:1 6:2 7:  12:9 13:  20:  22:9 23:  27:  28:9 30:  32:N|34|5|13;3:a 24:é 26:é 31:a|34|3|5;24:é 26:é|34|24|3;0:x 1:x 14:K 16:l 17:v 19:n 21:k 24:é 25:t 26:é 29:٣|34|0|12;|34|-1|1;5:1|34|5|2;0:xx-|32|0|2;3:a 31:a|34|3|3;4:b 9:b 33:b|34|4|4;3:ab|33|3|2;true;8;false;0;true;2;false;true;2;!bxb;abb;;false;a,b,c;;2;zzzz"##;
    assert_eq!(run(src), expected);
}

/// A built-in called from compiled code reads its arguments where the
/// caller left them and the caller releases them afterwards: every kind of
/// argument (inline and heap strings, symbols, bigints, objects), no
/// arguments at all, a built-in that throws, and the call-depth limit
/// reached inside a built-in call. Expected values are V8's.
#[test]
fn native_calls_read_arguments_in_place() {
    let src = r##"
        var out = [];
        // Built-ins called with every kind of argument the caller's registers can
        // hold, and with none: the arguments are read in place and then released.
        var long = "a string that is too long to be stored inline", sym = Symbol("s"), big = 12345678901234567890n;
        function kinds() {
            var o = { k: 1 }, short = "ab", r = [];
            r.push(String(short), String(long).length, String(sym.description), String(big), String(o), String(null), String());
            r.push(Math.max(1, 2.5, -0), Math.max(), [long, short].indexOf(long), Object.is(big, big), Array.isArray());
            r.push(short.concat(long, 1, null).length, [].concat(o, [short], long).length, Object.prototype.hasOwnProperty.call(o, "k"));
            return r.join(",") + "|" + short + "|" + long.length + "|" + o.k;
        }
        out.push(kinds(), kinds() === kinds());
        // A built-in that throws leaves the caller able to go on.
        function thrower(n) { try { return null.x; } catch (e) { try { return Object.defineProperty(n, long, {}); } catch (e2) { return e2 instanceof TypeError; } } }
        out.push(thrower(1), thrower("s"));
        // The call-depth limit reached inside a built-in call: a RangeError that
        // can be caught, at whatever depth, after which calls work as before.
        function deepCall(n) { return deepCall.call(null, n + 1) + 1; }
        function deepMap(n) { return [n].map(deepMap)[0]; }
        function deepApply(n) { return Math.max.apply(null, [n, deepApply(n + 1)]); }
        [deepCall, deepMap, deepApply].forEach(function (f) {
            var caught = "none";
            try { f(0); } catch (e) { caught = e instanceof RangeError ? "RangeError" : String(e); }
            out.push(caught, kinds().length, Math.max.call(null, 3, 4), [1, 2, 3].map(function (x) { return x * 2; }).join(""));
        });
        out.join(";")
    "##;
    let expected = r##"ab,45,s,12345678901234567890,[object Object],null,,2.5,-Infinity,0,true,false,52,3,true|ab|45|1;true;true;true;RangeError;95;4;246;RangeError;95;4;246;RangeError;95;4;246"##;
    // The recursions go to the call-depth limit, which is set for a main
    // thread's stack in an optimised build; an unoptimised build's frames
    // are several times larger (as in `jit_matches_interpreter`).
    let got = std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(move || run(src))
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(got, expected);
}

#[test]
fn regexp_replace_checks_the_prototype_and_reuses_the_last_regex() {
    let src = r##"
        var out = [];
        // The same source under different flags, alternating: each is its own regex.
        var src = "a.c";
        for (var i = 0; i < 3; i++) {
            out.push("A1C abc a\nc".replace(new RegExp(src), "x"), "A1C abc a\nc".replace(new RegExp(src, "i"), "x"));
            out.push("A1C abc a\nc".replace(new RegExp(src, "gs"), "x"), "a.c".replace(new RegExp("a\\.c"), "y"));
        }
        // Two patterns alternating, one with named groups, in one loop.
        for (var j = 0; j < 3; j++) {
            out.push("2024-05".replace(/(?<y>\d+)-(?<m>\d+)/, "$<m>/$<y>"), "2024-05".replace(/(\d+)-(\d+)/, "$2/$1"));
        }
        // replace on a regex whose prototype members are replaced one at a time
        // must see each replacement, and see it undone.
        var P = RegExp.prototype, re = /b/g, calls = [];
        out.push("abcb".replace(re, "-"));
        var exec = P.exec;
        P.exec = function (s) { calls.push("exec"); return exec.call(this, s); };
        out.push("abcb".replace(re, "+"), calls.length);
        P.exec = exec; calls.length = 0;
        out.push("abcb".replace(re, "="), calls.length);
        var gd = Object.getOwnPropertyDescriptor(P, "global");
        Object.defineProperty(P, "global", { get: function () { calls.push("global"); return false; }, configurable: true });
        out.push("abcb".replace(re, "*"), calls.length > 0);
        Object.defineProperty(P, "global", gd); calls.length = 0;
        // replace reads `flags` to learn whether the regex is global (ES2023).
        var fd = Object.getOwnPropertyDescriptor(P, "flags");
        Object.defineProperty(P, "flags", { get: function () { calls.push("flags"); return ""; }, configurable: true });
        out.push("abcb".replace(re, "#"), calls.join());
        Object.defineProperty(P, "flags", fd); calls.length = 0;
        // Same value put back with other attributes: still the built-in behaviour.
        Object.defineProperty(P, "exec", { value: exec, writable: false, enumerable: true, configurable: true });
        out.push("abcb".replace(re, "!"), calls.length);
        Object.defineProperty(P, "exec", { value: exec, writable: true, enumerable: false, configurable: true });
        // An own property on the regex itself.
        var own = /b/g; own.exec = function () { calls.push("own"); return null; };
        out.push("abcb".replace(own, "?"), calls.join());
        out.join(";")
    "##;
    let expected = r##"A1C x a
c;x abc a
c;A1C x x;y;A1C x a
c;x abc a
c;A1C x x;y;A1C x a
c;x abc a
c;A1C x x;y;05/2024;05/2024;05/2024;05/2024;05/2024;05/2024;a-c-;a+c+;3;a=c=;0;a*cb;true;abc#;flags;a!c!;0;abcb;own"##;
    assert_eq!(run(src), expected);
}

/// A `typeof` compare in branch position tests the type tag directly, but
/// only when the `typeof` is what produced the compared value on every path:
/// a ternary whose other arm jumps in between the two must compare that
/// arm's own value.
#[test]
fn typeof_branch_fusion_stops_at_a_join() {
    let src = r#"
        function g() { return "number"; }
        function a(c, x) { if ((c ? g() : typeof x) === "number") return 1; return 0; }
        function b(c, x) { if ((c ? typeof x : g()) !== "number") return 1; return 0; }
        function d(c, x) { return (c || typeof x) === "string" ? "s" : "n"; }
        function e(x) { if (typeof x === "number") return 1; return 0; }
        [a(true, "s"), a(false, "s"), a(false, 1), a(true, 1),
         b(true, "s"), b(false, "s"), b(true, 1), b(false, 1),
         d("string", 1), d(0, "x"), d(0, 1), d(1, "x"),
         e(1), e("1")].join(",")
    "#;
    assert_eq!(run(src), "1,0,1,1,1,0,0,0,s,s,n,n,1,0");
}

/// `&&`, `||` and `!` in a test jump straight to the branch the test would
/// take. Every operand is evaluated at most once, in order, and exactly as
/// far as short-circuiting allows; where the VALUE of the expression is
/// used, it is still the operand's own value.
#[test]
fn short_circuit_tests_jump_to_their_branch() {
    let src = r#"
        var log = [];
        function v(tag, x) { log.push(tag); return x; }
        var vals = [0, 1, "", "a", null, undefined, NaN, {}, [], -0, 0n, 1n];
        var out = [];
        function row(a, b, c) {
            var r = "";
            if (v("a", a) && v("b", b)) r += "1"; else r += "0";
            if (v("a", a) || v("b", b)) r += "1"; else r += "0";
            if ((v("a", a) && v("b", b)) || v("c", c)) r += "1"; else r += "0";
            if ((v("a", a) || v("b", b)) && v("c", c)) r += "1"; else r += "0";
            if (!(v("a", a) && v("b", b))) r += "1"; else r += "0";
            if (!v("a", a) || !v("b", b)) r += "1"; else r += "0";
            if (!!v("a", a) && !v("b", b)) r += "1"; else r += "0";
            if (v("a", a) && v("b", b) && v("c", c)) r += "1"; else r += "0";
            if (v("a", a) || v("b", b) || v("c", c)) r += "1"; else r += "0";
            r += (v("a", a) && v("b", b)) ? "t" : "f";
            r += (v("a", a) || v("b", b)) ? "t" : "f";
            var n = 0;
            while (v("a", a) && v("b", b) && n < 2) n++;
            do { n++; } while (n < 5 && (v("a", a) || v("b", b)));
            for (var i = 0; v("a", a) && !v("b", b) && i < 2; i++) n += 10;
            r += n;
            v("a", a) && v("s", 1);
            v("a", a) || v("s", 1);
            v("a", a) && v("b", b) || v("s", 1);
            return r;
        }
        for (var i = 0; i < vals.length; i++) {
            out.push(row(vals[i], vals[(i * 5 + 3) % vals.length], vals[(i * 7 + 1) % vals.length]) + ":" + log.join(""));
            log.length = 0;
        }
        out.join("\n")
    "#;
    // The same program with every test spelled out one operand at a time.
    let reference = r#"
        var log = [];
        function v(tag, x) { log.push(tag); return x; }
        var vals = [0, 1, "", "a", null, undefined, NaN, {}, [], -0, 0n, 1n];
        var out = [];
        function T(x) { return x ? true : false; }
        function and(a, b) { var x = v("a", a); if (T(x)) { var y = v("b", b); return y; } return x; }
        function or(a, b) { var x = v("a", a); if (T(x)) { return x; } var y = v("b", b); return y; }
        function row(a, b, c) {
            var r = "", t;
            t = T(and(a, b)); if (t) r += "1"; else r += "0";
            t = T(or(a, b)); if (t) r += "1"; else r += "0";
            t = T(and(a, b)); if (!t) { t = T(v("c", c)); } if (t) r += "1"; else r += "0";
            t = T(or(a, b)); if (t) { t = T(v("c", c)); } if (t) r += "1"; else r += "0";
            t = T(and(a, b)); if (t) r += "0"; else r += "1";
            t = T(v("a", a)); if (t) { t = T(v("b", b)); } if (t) r += "0"; else r += "1";
            t = T(v("a", a)); if (t) { t = T(v("b", b)); t = !t; } if (t) r += "1"; else r += "0";
            t = T(and(a, b)); if (t) { t = T(v("c", c)); } if (t) r += "1"; else r += "0";
            t = T(or(a, b)); if (!t) { t = T(v("c", c)); } if (t) r += "1"; else r += "0";
            t = T(and(a, b)); if (t) r += "t"; else r += "f";
            t = T(or(a, b)); if (t) r += "t"; else r += "f";
            var n = 0;
            for (;;) { t = T(and(a, b)); if (t) { t = n < 2; } if (!t) break; n++; }
            for (;;) { n++; t = n < 5; if (t) { t = T(or(a, b)); } if (!t) break; }
            for (var i = 0; ; i++) { t = T(v("a", a)); if (t) { t = !T(v("b", b)); } if (t) { t = i < 2; } if (!t) break; n += 10; }
            r += n;
            t = T(v("a", a)); if (t) { v("s", 1); }
            t = T(v("a", a)); if (!t) { v("s", 1); }
            t = T(and(a, b)); if (!t) { v("s", 1); }
            return r;
        }
        for (var i = 0; i < vals.length; i++) {
            out.push(row(vals[i], vals[(i * 5 + 3) % vals.length], vals[(i * 7 + 1) % vals.length]) + ":" + log.join(""));
            log.length = 0;
        }
        out.join("\n")
    "#;
    let got = run(src);
    assert!(!got.starts_with("ERR"), "{got}");
    assert_eq!(got, run(reference));
    assert!(got.starts_with("011111001ft5:aabacabca"), "{got}");
}

/// Where the value of `&&`/`||` is used rather than tested, it is the
/// operand's own value, not a boolean, and a `??` after it sees it.
#[test]
fn short_circuit_values_survive() {
    let src = r#"
        function f(a, b) {
            var x = a && b, y = a || b;
            var z = (a && b) ?? "nn", w = (a || b) ?? "nn";
            function id(v) { return v; }
            return [x, y, z, w, id(a && b), id(a || b), [a && b][0], (a && b) === a, typeof (a || b)]
                .map(function (v) { return v === undefined ? "u" : Object.is(v, -0) ? "-0" : String(v); }).join(",");
        }
        function g(a, b) { return a && b; }
        function h(a, b) { return a || b; }
        [f(0, 1), f("", null), f(null, 0), f(undefined, undefined), f(-0, "x"), f("p", ""), f(NaN, 2), f(3, NaN),
         String(g(0, 1)), String(g(1, null)), String(h("", undefined)), String(h(0, "")) === ""].join("|")
    "#;
    assert_eq!(
        run(src),
        "0,1,0,1,0,1,0,true,number|,null,,nn,,null,,true,object|null,0,nn,0,null,0,null,true,number|\
         u,u,nn,nn,u,u,u,true,undefined|-0,x,-0,x,-0,x,-0,true,string|,p,,p,,p,,false,string|\
         NaN,2,NaN,2,NaN,2,NaN,false,number|NaN,3,NaN,3,NaN,3,NaN,false,number|0|null|undefined|true"
    );
}

/// Threaded jumps around handlers: a test inside `try` still runs `finally`
/// on every path, a jump that lands on a `return` returns through it, and a
/// `break` out of a guarded loop lands where it did.
#[test]
fn short_circuit_tests_inside_try() {
    let src = r#"
        var log = [];
        function f(a, b) {
            try {
                if (a && b) return "both";
                if (a || b) { log.push("one"); } else { return "none"; }
            } catch (e) { return "caught"; } finally { log.push("fin"); }
            return "after";
        }
        function g(a, o) {
            try { if (a && o.x) return 1; return 2; } catch (e) { return "c:" + (e instanceof TypeError); } finally { log.push("g"); }
        }
        function h(n) {
            var s = "";
            for (var i = 0; i < n; i++) {
                try { if (i > 1 && i % 2) break; if (!i || i === 2) continue; s += i; } finally { s += "f"; }
            }
            return s;
        }
        function k(a) { if (a) { return; } else { return; } }
        [f(1, 1), f(1, 0), f(0, 0), g(1, null), g(0, null), g(1, { x: 1 }), h(5), String(k(1)), log.join("")].join("|")
    "#;
    assert_eq!(
        run(src),
        "both|after|none|c:true|2|1|f1fff|undefined|finonefinfinggg"
    );
}

/// `!` of a constant is decided when the function is compiled; it must
/// agree with ToBoolean for every kind of constant, in value, branch, store
/// and argument position, and a `!` whose operand arrives from a join is
/// still computed at run time.
#[test]
fn not_of_a_constant() {
    let src = r#"
        function f(c) {
            var t = !0, u = !1, out = [];
            out.push(t, u, !"", !"a", !null, !void 0, !0.5, !-0, !0n, !1n, !!0, !!"x", !!!1);
            if (!0) out.push("a"); else out.push("b");
            if (!1) out.push("c"); else out.push("d");
            while (!0) { out.push("w"); break; }
            out.push(typeof !0, !0 === true, !1 === false, (!0) + 1, String(!1));
            out.push(!(c ? 0 : 1), !(c && 0), !(c || ""), [!0, !1].join("/"));
            var o = { k: !0 };
            o.m = !1;
            out.push(o.k, o.m);
            return out.join(",");
        }
        function g() { return !0; }
        function h() { return !1; }
        [f(true), f(false), g(), h(), typeof g()].join("|")
    "#;
    assert_eq!(
        run(src),
        "true,false,true,false,true,true,false,true,true,false,false,true,false,a,d,w,boolean,true,true,2,false,true,true,false,true/false,true,false|\
         true,false,true,false,true,true,false,true,true,false,false,true,false,a,d,w,boolean,true,true,2,false,false,true,true,true/false,true,false|\
         true|false|boolean"
    );
}

/// A sloppy function's `this` is rebound in the local that holds it:
/// `undefined` and `null` become the global object, a primitive is boxed,
/// an object stays itself; strict functions and arrows are untouched.
#[test]
fn sloppy_this_binding() {
    let src = r#"
        var G = this;
        function kind() { return this === G ? "global" : typeof this + ":" + Object.prototype.toString.call(this); }
        function twice() { var a = this, b = this; return a === b && (this === G || typeof this === "object"); }
        function strict() { "use strict"; return this === undefined ? "undef" : typeof this; }
        function viaArrow() { return (() => this === G ? "global" : typeof this)(); }
        function Ctor(v) { this.v = v; this.self = this; }
        var o = { kind: kind };
        var c = new Ctor(7);
        [kind(), kind.call(null), kind.call(undefined), kind.call(5), kind.call("s"), kind.call(true),
         kind.call(Symbol.iterator).slice(0, 13), kind.call(10n), o.kind() === "object:[object Object]",
         twice(), twice.call(1), strict(), strict.call(5), viaArrow(), viaArrow.call(3),
         c.v, c.self === c, Ctor.call({}, 1) === undefined].join(",")
    "#;
    assert_eq!(
        run(src),
        "global,global,global,object:[object Number],object:[object String],object:[object Boolean],\
         object:[objec,object:[object BigInt],true,true,true,undef,number,global,object,7,true,true"
    );
}

/// A run of strict compares of one value against constants (a `switch`, or
/// `x === 1 || x === 2 || ...`) is decided by one table lookup. It must pick
/// the arm the compares would have picked for a value of every kind: only a
/// number matches a number case and only a string a string case, `-0`
/// matches `0`, `NaN` matches nothing, the first of two equal cases wins,
/// and a jump that lands inside the run starts comparing from there.
#[test]
fn compare_runs_decided_by_table() {
    let src = r#"
        var calls = 0;
        var obj = { valueOf: function () { calls++; return 1; }, toString: function () { calls++; return "a"; } };
        var vals = [0, -0, 1, 2, 3, 4, 7, 255, 256, 300, -1, 1.5, NaN, Infinity, "0", "1", "a", "b", "", "long case label, not stored inline",
                    true, false, null, undefined, obj, [1], 1n, Symbol.iterator];
        function sw(x) {
            switch (x) {
                case 0: return "zero";
                case 1: return "one";
                case 2:
                case 3: return "two-three";
                case 1: return "dup";
                case 255: return "max";
                case 256: return "over";
                case -1: return "neg";
                case 1.5: return "frac";
                case NaN: return "nan";
                case "1": return "s1";
                case "a": return "sa";
                case "long case label, not stored inline": return "slong";
                case "": return "empty";
                default: return "default";
                case 7: return "after-default";
            }
        }
        function fall(x) {
            var r = "";
            switch (x) { case 1: r += "1"; case 2: r += "2"; break; case 3: r += "3"; default: r += "d"; case 4: r += "4"; }
            return r;
        }
        function ors(x) { return x === 1 || x === 2 || x === "a" || x === 300 ? "in" : "out"; }
        function ands(x) { if (x !== 0 && x !== 1 && x !== "b" && x !== 256) return "none"; return "some"; }
        function mid(c, x) { if ((c && x === 0) || x === 1 || x === 2 || x === 3) return "y"; return "n"; }
        function loop(x) { var n = 0; while (x !== 3 && x !== 4 && x !== 5 && n < 10) { x++; n++; } return n; }
        var out = [];
        for (var i = 0; i < vals.length; i++) {
            var v = vals[i];
            out.push([sw(v), fall(v), ors(v), ands(v), mid(true, v) + mid(false, v), typeof v === "number" ? loop(v) : "-"].join(" "));
        }
        out.join("|") + "|" + calls
    "#;
    let expected = [
        "zero d4 out some yn 3",
        "zero d4 out some yn 3",
        "one 12 in some yy 2",
        "two-three 2 in none yy 1",
        "two-three 3d4 out none yy 0",
        "default 4 out none nn 0",
        "after-default d4 out none nn 10",
        "max d4 out none nn 10",
        "over d4 out some nn 10",
        "default d4 in none nn 10",
        "neg d4 out none nn 4",
        "frac d4 out none nn 10",
        "default d4 out none nn 10",
        "default d4 out none nn 10",
        "default d4 out none nn -",
        "s1 d4 out none nn -",
        "sa d4 in none nn -",
        "default d4 out some nn -",
        "empty d4 out none nn -",
        "slong d4 out none nn -",
        "default d4 out none nn -",
        "default d4 out none nn -",
        "default d4 out none nn -",
        "default d4 out none nn -",
        "default d4 out none nn -",
        "default d4 out none nn -",
        "default d4 out none nn -",
        "default d4 out none nn -",
        "0",
    ]
    .join("|");
    assert_eq!(run(src), expected);
}

#[test]
fn scope_lookup_finds_innermost_and_latest_binding() {
    // Redeclared vars and functions resolve to one binding; the later
    // function declaration wins.
    assert_eq!(
        run("var a = 1; var a; function f() { return 1 } function f() { return 2 } a + ':' + f()"),
        "1:2"
    );
    // Block shadowing, catch parameters and a nested closure that writes
    // an outer binding after the closure was made.
    let src = r#"
        let out = [];
        let x = 'outer';
        {
            let x = 'block';
            out.push(x);
            try { throw 'caught' } catch (x) { out.push(x) }
            out.push(x);
        }
        out.push(x);
        function mk() { let n = 0; const get = () => n; const set = v => { n = v }; return [get, set] }
        const [get, set] = mk();
        set(7); out.push(get());
        const fns = [];
        for (let i = 0; i < 3; i++) { fns.push(() => i) }
        out.push(fns.map(f => f()).join(''));
        out.join(',')
    "#;
    assert_eq!(run(src), "block,caught,block,outer,7,012");
    // eval and with see the right binding.
    assert_eq!(
        run("function g() { var v = 1; eval('var v = 2'); return v } g()"),
        "2"
    );
    assert_eq!(
        run("var o = { y: 'obj' }; var y = 'var'; var r; with (o) { r = y } r + y"),
        "objvar"
    );
}

#[test]
fn tdz_dataflow_through_loops_finally_and_many_locals() {
    // Access before init inside a loop body still throws on the first trip.
    assert_eq!(
        run("let r = 'none'; try { for (let i = 0; i < 2; i++) { if (i == 0) { try { q } catch (e) { r = e.name } } let q = i } } catch (e) { r = 'outer' } r"),
        "ReferenceError"
    );
    // A back edge must not let a later initialisation cover an earlier use.
    assert_eq!(
        run("function f() { let s = ''; for (let k = 0; k < 2; k++) { try { s += z } catch (e) { s += 'T' } let z = k; s += z } return s } f()"),
        "T0T1"
    );
    // Finally paths.
    assert_eq!(
        run("function f() { let s = ''; try { s += 'a'; return s } finally { s += 'b' } } f()"),
        "a"
    );
    assert_eq!(
        run("function f() { try { return w } catch (e) { return e.name } finally { } let w = 1 } f()"),
        "ReferenceError"
    );
    // More than 64 locals exercises the spilled bit words.
    let mut src = String::from("function f() {");
    for i in 0..80 {
        src.push_str(&format!("let v{i} = {i};"));
    }
    src.push_str(
        "let r = ''; try { r += w } catch (e) { r += e.name } let w = v79 + v3; return r + w } f()",
    );
    assert_eq!(run(&src), "ReferenceError82");
    // Generators resumed later keep their bindings.
    assert_eq!(
        run("function* g() { let a = 1; yield a; let b = a + 1; yield b; return a + b } const it = g(); [it.next().value, it.next().value, it.next().value].join()"),
        "1,2,3"
    );
}

/// `src` compiled for the stack tier and for the register tier.
fn both_tiers(src: &str) -> [std::rc::Rc<chidori_js::bytecode::FuncProto>; 2] {
    [false, true].map(|regs| {
        std::rc::Rc::new(chidori_js::compiler::compile_script_regs(src, regs).expect("compiles"))
    })
}

/// Runs `proto` under an op budget of `budget` (none when `None`): console
/// lines, the error (empty when none) and the budget left.
fn run_budgeted(
    proto: &std::rc::Rc<chidori_js::bytecode::FuncProto>,
    budget: Option<u64>,
) -> (Vec<String>, String, Option<u64>) {
    let mut engine = Engine::new();
    engine.vm.op_budget = budget;
    let func = engine.vm.make_closure(proto.clone(), Vec::new());
    let res = engine.vm.call(
        chidori_js::Value::Object(func),
        chidori_js::Value::Undefined,
        &[],
    );
    let _ = engine.vm.run_jobs_until_blocked();
    let err = match res {
        Ok(_) => String::new(),
        Err(e) => engine.vm.error_to_string(&e),
    };
    (engine.console().to_vec(), err, engine.vm.op_budget)
}

/// Every register op of every function in `src` (register tier).
fn reg_ops(src: &str) -> Vec<chidori_js::reg::ROp> {
    use chidori_js::bytecode::{Const, FuncProto};
    fn walk(p: &FuncProto, out: &mut Vec<chidori_js::reg::ROp>) {
        if let Some(reg) = &p.reg {
            out.extend(reg.code.iter().cloned());
        }
        for c in &p.consts {
            if let Const::Func(nested) = c {
                walk(nested, out);
            }
        }
    }
    let proto = chidori_js::compiler::compile_script_regs(src, true).expect("compiles");
    let mut out = Vec::new();
    walk(&proto, &mut out);
    out
}

/// A jump to a short block is replaced by a copy of the block: loops test
/// at the bottom, an `if` arm that jumps to a `return` returns, and a jump
/// to a jump goes straight on. Shapes where the copy must stop short or
/// stay out (a try-handler, a `finally`, labelled `break`/`continue`, a
/// generator, a jump landing inside a block, a temporary read twice, a
/// `switch` run) keep their behaviour on both tiers, under every op budget
/// too.
#[test]
fn jumps_to_short_blocks_are_copied() {
    let src = r#"
        function loops(n) {
            var s = 0, i = 0;
            while (i < n) { s += i; i++; }
            for (var j = 0; j < n; j++) { if (j === 2) continue; s += j * 10; }
            do { s++; } while (s < 50);
            var o = { a: 1, b: 2, c: 3 }, keys = "";
            for (var k in o) { if (k === "b") continue; keys += k; }
            var p = { next: { next: { next: null } } }, depth = 0;
            while (p.next !== null) { p = p.next; depth++; }
            return s + ":" + keys + ":" + depth;
        }
        function rets(x) { var r; if (x) { r = 1; } else { r = 2; } return r; }
        function twice(x) { var t = x ? x.v : 0; return t + t; }
        function labels(n) {
            var out = [];
            outer: for (var i = 0; i < n; i++) {
                inner: for (var j = 0; j < n; j++) {
                    if (j === 1) continue outer;
                    if (i === 2) break outer;
                    out.push(i + "" + j);
                }
            }
            return out.join(",");
        }
        function fin(n) {
            var log = [];
            for (var i = 0; i < n; i++) {
                try { if (i === 1) continue; if (i === 3) break; log.push("t" + i); }
                finally { log.push("f" + i); }
            }
            try { for (var j = 0; j < n; j++) { if (j === 2) throw new Error("e" + j); } }
            catch (e) { log.push(e.message); }
            return log.join(" ");
        }
        function* gen(n) { var i = 0; while (i < n) { yield i; i++; } }
        function join(a, b) { var x = a ? b ? 1 : 2 : 3; return x; }
        function sw(x, y) {
            var r = y ? "y" : "n";
            switch (x) { case 1: return r + 1; case 2: return r + 2; case "a": return r + "a"; default: return r; }
        }
        var g = [];
        for (var v of gen(4)) g.push(v);
        console.log(loops(5), loops(0), rets(true), rets(false), twice({ v: 4 }), twice(null));
        console.log(labels(4), fin(5), g.join(""), join(1, 1), join(1, 0), join(0, 1));
        console.log(sw(1, 1), sw(2, 0), sw("a", 1), sw(3, 0));
    "#;
    let [stack, reg] = both_tiers(src);
    let out = run_budgeted(&stack, None);
    assert_eq!(out, run_budgeted(&reg, None));
    assert_eq!(
        out.0,
        [
            "91:ac:2 50:ac:2 1 2 8 0",
            "00,10 t0 f0 f1 t2 f2 f3 e2 0123 1 2 3",
            "y1 n2 ya n",
        ]
    );
    // A loop's back-edge is its conditional branch, not a jump. (A loop
    // over numbers would be a loop kernel, whose fallback keeps its jump.)
    let ops = reg_ops(
        "function f(p) { var d = 0; while (p.next !== null) { p = p.next; d++; } return d; }",
    );
    use chidori_js::reg::ROp;
    let back = |want_jmp: bool| {
        ops.iter().enumerate().any(|(i, op)| match op {
            ROp::Jmp { target } => want_jmp && (*target as usize) < i,
            ROp::CmpBrNil { target, .. } => !want_jmp && (*target as usize) < i,
            _ => false,
        })
    };
    assert!(back(false) && !back(true), "{ops:?}");
    // Op budgets stay exact through the copies.
    let total = 1_000_000
        - run_budgeted(&stack, Some(1_000_000))
            .2
            .expect("budget installed");
    for k in 0..=total + 2 {
        assert_eq!(
            run_budgeted(&stack, Some(k)),
            run_budgeted(&reg, Some(k)),
            "budget {k} diverged"
        );
    }
}

/// A function that uses `this` binds its parameters before `this`, so a
/// direct call skips their loads, and binds `new.target` only when its
/// text can read it. Constructors, methods, nested arrows, `eval` and
/// sloppy `this` boxing keep their behaviour on both tiers, under every op
/// budget too.
#[test]
fn this_functions_take_direct_arguments() {
    let src = r#"
        function P(a, b, c) { this.a = a; this.b = b; this.c = c; }
        function Q(a) { "use strict"; return [typeof this, a]; }
        function S(a) { return typeof this + a; }
        function T(a) { return [new.target === T, a, this instanceof T]; }
        function U(a) { var f = () => new.target; return [f() === U, a]; }
        function V(a) { return eval("typeof new.target") + a; }
        function W(a) { return (() => this.k + a)(); }
        var p = new P(1, 2);
        console.log(p.a, p.b, p.c, Q(5), Q.call(7, 6), S.call(1, "x"), S.call(undefined, "y"));
        console.log(T(1), new T(2), U(3), new U(4), V("v"), new V("w"), W.call({ k: 1 }, 2));
        var o = { m: function (x, y) { return this.n + x + y; }, n: 10 };
        var s = 0;
        for (var i = 0; i < 5; i++) s += o.m(i, 1);
        console.log(s);
    "#;
    let [stack, reg] = both_tiers(src);
    let out = run_budgeted(&stack, None);
    assert_eq!(out, run_budgeted(&reg, None));
    assert_eq!(
        out.0,
        [
            "1 2 undefined [ 'undefined', 5 ] [ 'number', 6 ] objectx objecty",
            "[ false, 1, false ] [ true, 2, true ] [ false, 3 ] [ true, 4 ] undefinedv {} 3",
            "65",
        ]
    );
    // The constructor and the method bind their parameters directly.
    use chidori_js::bytecode::{Const, FuncProto};
    fn direct(p: &FuncProto, out: &mut Vec<(String, bool)>) {
        if let Some(reg) = &p.reg {
            out.push((p.name.to_string(), reg.direct_args.is_some()));
        }
        for c in &p.consts {
            if let Const::Func(nested) = c {
                direct(nested, out);
            }
        }
    }
    let mut d = Vec::new();
    direct(&reg, &mut d);
    for name in ["P", "S", "m"] {
        assert!(d.iter().any(|(n, ok)| n == name && *ok), "{name}: {d:?}");
    }
    let total = 1_000_000
        - run_budgeted(&stack, Some(1_000_000))
            .2
            .expect("budget installed");
    for k in 0..=total + 2 {
        assert_eq!(
            run_budgeted(&stack, Some(k)),
            run_budgeted(&reg, Some(k)),
            "budget {k} diverged"
        );
    }
}

/// Writes that ADD a property (a constructor initialising `this`), once the
/// site has cached the transition: every way the cached add must give way to
/// the ordinary `[[Set]]`.
#[test]
fn cached_property_adds_respect_the_object_and_its_chain() {
    let src = r#"
        var log = [];
        function P(a, b) { this.a = a; this.b = b; this[1] = a; }
        // Warm the sites on plain receivers.
        for (var i = 0; i < 50; i++) new P(i, i + 1);
        var plain = new P(1, 2);
        log.push(Object.keys(plain).join(",") + ":" + plain.a + plain.b + plain[1]);

        // A non-extensible receiver at the cached starting shape: in strict
        // code the add throws, in sloppy code it is ignored.
        function SP(o, v) { "use strict"; o.a = v; }
        function LP(o, v) { o.a = v; }
        for (var i = 0; i < 50; i++) { SP({}, i); LP({}, i); }
        var f = Object.preventExtensions({});
        try { SP(f, 1); log.push("no throw"); } catch (e) { log.push(e instanceof TypeError); }
        LP(f, 1);
        log.push("a" in f);
        var fr = Object.freeze({});
        LP(fr, 2);
        log.push(Object.keys(fr).length);

        // A setter that appears up the prototype chain after the site cached
        // its add: the setter runs and no own property is made.
        var seen = [];
        Object.defineProperty(P.prototype, "b", {
            set: function (v) { seen.push(v); }, configurable: true });
        var q = new P(7, 8);
        log.push(q.hasOwnProperty("b") + ":" + seen.join(","));
        delete P.prototype.b;
        var q2 = new P(3, 4);
        log.push(q2.hasOwnProperty("b") + ":" + q2.b);

        // A read-only property inherited from a new prototype.
        function C() { this.x = 1; }
        for (var i = 0; i < 50; i++) new C();
        var ro = Object.create(Object.defineProperty({}, "x", { value: 9, writable: false }));
        C.call(ro);
        log.push(ro.hasOwnProperty("x") + ":" + ro.x);

        // A Proxy receiver at the same site sees its trap.
        var trapped = [];
        var px = new Proxy({}, { set: function (t, k, v) { trapped.push(k); t[k] = v; return true; } });
        C.call(px);
        log.push(trapped.join(",") + ":" + px.x);

        // A symbol and an integer-like key added by the same kind of site.
        var s = Symbol("s");
        function K(v) { this[s] = v; this["2"] = v; this.n = v; }
        for (var i = 0; i < 50; i++) new K(i);
        var k = new K(5);
        log.push(k[s] + ":" + k[2] + ":" + Object.keys(k).join(","));

        // A site that first adds the property and then overwrites it on
        // objects that already have it keeps both working.
        function setX(o, v) { o.x = v; }
        var objs = [];
        for (var i = 0; i < 50; i++) { var o = {}; setX(o, i); setX(o, i * 2); objs.push(o.x); }
        log.push(objs[49]);
        log.join("|")
    "#;
    assert_eq!(
        run(src),
        "1,a,b:121|true|false|0|false:8|true:4|false:9|x:1|5:5:2,n|98"
    );
}

/// A read site that has settled on `length` of arrays, and every receiver
/// that must not be answered from an array's dense storage.
#[test]
fn cached_array_length_reads_see_every_receiver() {
    let src = r#"
        function len(a) { return a.length; }
        var out = [];
        for (var i = 0; i < 50; i++) len([1, 2, i]);
        out.push(len([]), len([1, 2, 3, 4]));
        var holes = [1, , 3]; holes.length = 7;
        out.push(len(holes));
        var extra = [1, 2]; extra.foo = 1;
        out.push(len(extra));
        var frozen = Object.freeze([1, 2, 3]);
        out.push(len(frozen));
        var ro = [1, 2]; Object.defineProperty(ro, "length", { writable: false });
        out.push(len(ro));
        out.push(len({ length: 42 }), len("abcd"), len(function (a, b) {}));
        out.push(len(new Proxy([1, 2, 3], { get: function (t, k) { return k === "length" ? 99 : t[k]; } })));
        class MyArr extends Array {}
        var m = new MyArr(); m.push(1, 2, 3, 4, 5);
        out.push(len(m));
        var withProto = [1];
        Object.setPrototypeOf(withProto, Object.create(Array.prototype, { length: { get: function () { return -1; } } }));
        out.push(len(withProto));
        out.push(len([9, 8]));
        out.join(",")
    "#;
    assert_eq!(run(src), "0,4,7,2,3,2,42,4,2,99,5,1,2");
}

/// Locals whose live ranges never overlap share one frame slot, so a
/// function's register file is no bigger than the most values it holds at
/// once. Every shape where a shared slot could leak a stale value — a
/// `let` read in its TDZ, a loop re-entering a block, a value live into a
/// catch or finally, a generator or async function resuming, a binding a
/// closure captures, a sloppy `arguments` alias, parameters a direct call
/// writes up front — behaves as with no localization at all, on both
/// tiers and under every op budget.
#[test]
fn locals_with_disjoint_lifetimes_share_slots() {
    let src = r#"
        var out = [];
        function tdz(n) {
            { let a = n * 2; out.push(a); }
            { try { out.push(b); } catch (e) { out.push(e.name); } let b = n + 1; out.push(b); }
            { let c = "c" + n; out.push(c); }
            try { d = 4; } catch (e) { out.push("w" + e.name); }
            let d = 3;
            return d;
        }
        function loops(n) {
            var s = 0;
            for (let i = 0; i < n; i++) {
                try { out.push(c); } catch (e) { out.push(e.name); }
                let c = i * 3;
                var u;
                out.push(String(u));
                u = c + 1;
                { let t = c + u; s += t; }
            }
            for (var j = 0; j < n; j++) { var k = j + s; s = k; }
            return s;
        }
        function handlers(n) {
            var x = 1, log = [];
            try {
                var y = n + 1;
                x = y * 2;
                if (n > 1) throw new Error("t" + y);
                var z = x + 1;
                log.push(z);
            } catch (e) {
                var m = e.message;
                log.push(m, x);
            } finally {
                var f = x + 100;
                log.push(f);
            }
            var w = 7;
            for (var i = 0; i < n; i++) {
                try { if (i === 1) continue; if (i === 3) break; var q = i * 2; log.push(q); }
                finally { log.push("f" + i + x); }
            }
            return log.join(" ") + ":" + (x + w);
        }
        function* gen(n) {
            let a = n;
            yield a;
            { let t = a * 5; yield t; }
            try { let r = a + 1; yield r; } finally { out.push("gfin" + a); }
            let b = a + 2;
            yield b;
        }
        async function later(n) {
            { let p = n * 2; out.push("p" + p); }
            let v = await Promise.resolve(n);
            { let q = v + 1; out.push("q" + q); }
            return v;
        }
        function closures(n) {
            let a = n;
            const get = () => a;
            { let t = n + 9; out.push(t); }
            { let u = n + 8; a = u; }
            let fs = [];
            for (let i = 0; i < 3; i++) { let k = i * n; fs.push(() => k); }
            return get() + ":" + fs.map((g) => g()).join(",");
        }
        function sloppy(p, q) {
            { let t = p * 2; out.push(t); }
            arguments[0] = 9;
            out.push(p);
            let u = q + 1;
            return u + arguments.length;
        }
        function deadParams(a, b, c) { return c; }
        function swap(a, b) { var t = a; a = b; b = t; return a + "-" + b; }
        function cases(k) {
            var r;
            switch (k) {
                case 0: var a0 = k + 1; r = a0; break;
                case 1: var a1 = k * 10, b1 = a1 + 1; r = b1; break;
                case 2: var a2 = "two"; r = a2 + k; break;
                default: var a3; r = String(a3);
            }
            var tail;
            return r + ":" + String(tail);
        }
        out.push(tdz(1), loops(3), handlers(1), handlers(4));
        out.push([...gen(2)].join(","));
        out.push(closures(2), sloppy(1, 2), deadParams(1, 2, 3), swap(1, 2));
        out.push(cases(0), cases(1), cases(2), cases(3));
        later(5).then((v) => { out.push("done" + v); console.log(out.join("|")); });
    "#;
    // Oracle: every binding a heap cell, so no slot is shared.
    let cells = std::rc::Rc::new(
        chidori_js::compiler::compile_script_passes(src, true, false).expect("compiles"),
    );
    let want = run_budgeted(&cells, None);
    assert_eq!(want.1, "");
    let [stack, reg] = both_tiers(src);
    assert_eq!(run_budgeted(&stack, None).0, want.0);
    assert_eq!(run_budgeted(&reg, None).0, want.0);
    // The sharing does happen: `cases` holds at most three values at once.
    fn find<'a>(
        p: &'a chidori_js::bytecode::FuncProto,
        name: &str,
    ) -> Option<&'a chidori_js::bytecode::FuncProto> {
        if p.name == name {
            return Some(p);
        }
        p.consts.iter().find_map(|c| match c {
            chidori_js::bytecode::Const::Func(f) => find(f, name),
            _ => None,
        })
    }
    let cases = find(&reg, "cases").expect("cases");
    assert!(
        cases.num_locals <= 4,
        "cases keeps {} slots",
        cases.num_locals
    );
    let total = 1_000_000
        - run_budgeted(&stack, Some(1_000_000))
            .2
            .expect("budget installed");
    for k in 0..=total + 2 {
        assert_eq!(
            run_budgeted(&stack, Some(k)),
            run_budgeted(&reg, Some(k)),
            "budget {k} diverged"
        );
    }
}

/// What a call of a small, hot callee must keep however the call is made
/// (the ground a call-inlining or frameless "leaf" path stands on): a call
/// site whose callee changes after many calls of one function, `this` in
/// sloppy and strict callees, the callee's own upvalues (not the
/// caller's), a cell the callee reads changing between calls, a binding
/// still in its TDZ, a getter met by a tiny reader, a throw inside a tiny
/// callee with its stack, and `new` of a tiny function. The same on both
/// tiers, and under every op budget.
#[test]
fn small_hot_callees_keep_call_semantics() {
    let src = r#"
        var out = [];
        function mk(k) { return function get(o) { return o === k ? "k" : o.v; }; }
        var g1 = mk(1), g2 = mk(2);
        var site = function (f, o) { return f(o); };
        var acc = "";
        for (var i = 0; i < 40; i++) acc += site(g1, { v: i % 3 });
        acc += site(g1, 1) + site(g2, 1) + site(g2, 2);
        acc += site(function (o) { return "other" + o.v; }, { v: 7 });
        out.push(acc);
        function sloppy() { return typeof this; }
        function strict() { "use strict"; return typeof this; }
        var t = "";
        for (var i = 0; i < 20; i++) t = sloppy() + strict() + sloppy.call(1) + strict.call(1);
        out.push(t);
        var cell = 1;
        function readCell() { return cell; }
        var s = 0;
        for (var i = 0; i < 30; i++) { s += readCell(); if (i === 10) cell = 100; }
        out.push(s);
        function tdz() { return late; }
        var r;
        try { tdz(); } catch (e) { r = e instanceof ReferenceError; }
        let late = 5;
        out.push(r, tdz());
        function px(o) { return o.x; }
        var plain = { x: 1 }, n = 0;
        for (var i = 0; i < 30; i++) n += px(plain);
        var calls = 0;
        var getter = { get x() { calls++; return 10; } };
        n += px(getter);
        out.push(n, calls);
        function guard(a) { if (a === null) throw new Error("bad " + a); return a; }
        var g = 0;
        for (var i = 0; i < 30; i++) g += guard(i);
        var msg;
        try { guard(null); } catch (e) { msg = e.message + "|" + /guard/.test(e.stack); }
        try { px(null); } catch (e) { msg += "|" + (e instanceof TypeError); }
        out.push(g, msg);
        function K(a) { this.a = a; }
        var made = 0;
        for (var i = 0; i < 30; i++) made += new K(i).a;
        out.push(made, K(1), typeof K.call({}, 2));
        console.log(out.join(" "));
    "#;
    let [stack, reg] = both_tiers(src);
    let base = run_budgeted(&stack, None);
    assert_eq!(
        base.0,
        [
            "0120120120120120120120120120120120120120kundefinedkother7 objectundefinedobjectnumber 1911 true 5 40 1 435 bad null|true|true 435  undefined"
        ],
        "{base:?}"
    );
    assert_eq!(run_budgeted(&reg, None), base);
    let total = 1_000_000
        - run_budgeted(&stack, Some(1_000_000))
            .2
            .expect("budget installed");
    for k in (0..=total + 2).step_by(7).chain(total - 3..=total + 2) {
        assert_eq!(
            run_budgeted(&stack, Some(k)),
            run_budgeted(&reg, Some(k)),
            "budget {k} diverged"
        );
    }
}

/// Recursion through a tiny function reaches the call-depth limit as a
/// RangeError at the same depth whether the recursion is direct, through
/// a call site that also calls other small functions, or inside a callback
/// of a built-in, and the engine calls normally afterwards.
#[test]
fn tiny_recursion_reaches_the_depth_limit() {
    let src = r#"
        var depth = 0;
        function down(n) { depth = n; return n === -1 ? 0 : down(n + 1); }
        function id(x) { return x; }
        function mixed(n) { depth = n; return id(n) === -1 ? 0 : mixed(id(n) + 1); }
        var res = [];
        [down, mixed].forEach(function (f) {
            var e;
            try { f(0); } catch (err) { e = err instanceof RangeError; }
            res.push(e, depth > 100);
        });
        var d1, d2;
        try { down(0); } catch (e) { d1 = depth; }
        try { down(0); } catch (e) { d2 = depth; }
        res.push(d1 === d2, id(3));
        res.join(",")
    "#;
    let got = std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(move || run(src))
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(got, "true,true,true,true,true,3");
}

/// A lean call leaves its registers as they are for the next call to
/// overwrite (`Frame::stale`): whatever an earlier call left behind is
/// never what a later one reads, whether that reads a binding before any
/// store (`var`, a skipped `case`, a `catch`), a parameter it was given
/// no argument for, or a binding in its dead zone, and whether the call
/// comes from script or from a built-in's callback.
#[test]
fn stale_registers_of_earlier_calls_are_never_read() {
    let src = r#"
        function fill(a, b) { var s = "s" + a; var o = { a: a, b: b }; var t = [s, o, a]; return t.length; }
        function late(p) { var u; if (p) u = 5; return typeof u; }
        function params(a, b, c) { return typeof b + "/" + typeof c; }
        function tdz(f) { try { return f ? z : "no"; } catch (e) { return e.constructor.name; } let z = 1; }
        function caught(n) { var r; try { if (n) throw n; r = "ok"; } catch (e) { return typeof r + e; } return r; }
        function sw(k) { switch (k) { case 0: var a = "zero"; return a; default: var b; return String(b) + String(a); } }
        var seen = {};
        for (var i = 0; i < 40; i++) {
            fill(i, "x" + i);
            [late(i % 2 === 0), params(i), tdz(i % 3 === 0), caught(i % 4 ? 0 : "E"), sw(i % 2)]
                .forEach(function (r) { seen[r] = 1; });
            fill({ i: i }, [i]);
            ["a", "b"].forEach(fill);
            Array.from({ length: 2 }, params).forEach(function (r) { seen["from:" + r] = 1; });
            [i].map(late).forEach(function (r) { seen["map:" + r] = 1; });
        }
        console.log(Object.keys(seen).sort().join(" "));
    "#;
    let [stack, reg] = both_tiers(src);
    let base = run_budgeted(&stack, None);
    assert_eq!(
        base.0,
        ["ReferenceError from:number/undefined map:number map:undefined no number ok undefined undefined/undefined undefinedE undefinedundefined zero"],
        "{base:?}"
    );
    assert_eq!(run_budgeted(&reg, None), base);
}

/// A register a finished call left behind keeps nothing alive: the object
/// it held is reclaimed by the next collection, and the calls that reuse
/// the frame afterwards (and a second collection) see only their own
/// values.
#[test]
fn stale_registers_keep_nothing_alive() {
    let mut e = Engine::new();
    e.vm.gc_auto = false;
    let v = e
        .eval(
            r#"
            var box = [{ tag: "held" }];
            function touch(o) { var a = [o, o]; var s = "n" + a.length; return s.length + (o.tag ? 1 : 0); }
            touch(box[0]); touch(box[0]);
            box[0]
            "#,
        )
        .unwrap();
    let chidori_js::Value::Object(held) = v else {
        panic!("{v:?}")
    };
    // Only the registers of finished calls still name the object.
    e.eval("touch(box[0]); box.length = 0; 0").unwrap();
    e.vm.release_host_roots();
    e.vm.collect_garbage();
    assert!(held.is_collected());
    let v = e
        .eval(
            "var kept = { tag: 'k' }; var n = 0; for (var i = 0; i < 50; i++) n += touch(kept); n",
        )
        .unwrap();
    assert!(
        matches!(v, chidori_js::Value::Number(n) if n == 150.0),
        "{v:?}"
    );
    e.vm.release_host_roots();
    e.vm.collect_garbage();
    let v = e.eval("touch(kept) + ':' + kept.tag").unwrap();
    assert_eq!(e.vm.to_string_lossy(&v), "3:k");
}

/// An async function that calls small functions on either side of its
/// awaits (and is resumed from the job queue) sees its own bindings and
/// none of what those calls left in the frames they ran in.
#[test]
fn stale_registers_and_suspension() {
    let src = r#"
        function helper(i) { var s = "v" + i; var o = { s: s }; return o.s.length; }
        function reader(x) { var u; if (x > 100) u = x; return u === undefined ? 1 : 100; }
        async function job(n) {
            var acc = 0, mark;
            for (var i = 0; i < n; i++) {
                acc += helper(i);
                await null;
                acc += reader(i);
                if (i === 2) mark = typeof acc;
                await Promise.resolve(helper(i * 10));
            }
            return acc + ":" + mark;
        }
        Promise.all([job(5), job(3)]).then(function (r) { console.log(r.join(" ")); });
    "#;
    let [stack, reg] = both_tiers(src);
    let base = run_budgeted(&stack, None);
    assert_eq!(base.0, ["15:number 9:number"], "{base:?}");
    assert_eq!(run_budgeted(&reg, None), base);
}

/// A finished lean call's frame keeps the function it ran until the frame
/// is used again: that keeps none of the closure's captures alive, and a
/// later call of another function in the same frame runs that function.
#[test]
fn finished_calls_keep_no_closure_alive() {
    let mut e = Engine::new();
    e.vm.gc_auto = false;
    let v = e
        .eval(
            r#"
            var holder = {};
            function mk() { var cap = { tag: "cap" }; holder.cap = cap; return function () { return cap.tag.length; }; }
            var f = mk();
            f() + f();
            holder.cap
            "#,
        )
        .unwrap();
    let chidori_js::Value::Object(cap) = v else {
        panic!("{v:?}")
    };
    e.eval("holder.cap = null; f(); f = null; 0").unwrap();
    e.vm.release_host_roots();
    e.vm.collect_garbage();
    assert!(cap.is_collected());
    let v = e
        .eval("function other(x) { return x * 2; } var g = mk(); other(1) + g() + other(2)")
        .unwrap();
    assert!(
        matches!(v, chidori_js::Value::Number(n) if n == 9.0),
        "{v:?}"
    );
}

/// A call of a small function declared in an enclosing scope runs a copy
/// of the callee's code in the caller (inline.rs) behind a guard. Every
/// part of what the call shows stays: a binding that later holds another
/// function, two closures of one declaration over different variables,
/// `this` in sloppy and strict code, missing and extra arguments, writes to
/// captured variables, a binding in its TDZ, a getter, throws from the
/// callee and from what it calls (message and stack), a callee that calls,
/// and a `switch`. Both tiers agree, under every op budget too.
#[test]
fn inlined_calls_keep_call_semantics() {
    let src = r#"
        var out = [];
        (function () {
            var k = 1, count = 0;
            function inc(x) { count++; return x + k; }
            function add(a, b) { return a + b; }
            function pick(s) { switch (s) { case "a": return 1; case "b": return 2; case "c": return 3; default: return 0; } }
            function guard(a) { if (a === null) throw new Error("bad " + a); return a; }
            function px(o) { return o.x; }
            function sl() { return typeof this; }
            function tdz() { return late; }
            function twice(x) { return inc(inc(x)); }
            function user(n) {
                var s = 0;
                for (var i = 0; i < n; i++) {
                    s += inc(i) + add(i, 1, 2) + pick("abcd"[i % 4]) + guard(i) + px({ x: i }) + twice(i);
                    if (add(i) !== add(i)) s += 1000;
                }
                return s;
            }
            out.push(user(30), count, sl());
            var other = function (x) { return -x; };
            inc = other;
            out.push(user(3), count);
            var msg = "";
            function catcher() {
                try { guard(null); } catch (e) { msg += e.message + "|" + /at guard/.test(e.stack) + "|"; }
                try { px(null); } catch (e) { msg += (e instanceof TypeError) + "|" + /at px/.test(e.stack) + "|"; }
                var g = { get x() { throw new Error("getter"); } };
                try { px(g); } catch (e) { msg += /at get x[\s\S]*at px/.test(e.stack) + "|"; }
                try { tdz(); } catch (e) { msg += (e instanceof ReferenceError) + "|"; }
            }
            for (var i = 0; i < 3; i++) catcher();
            let late = 5;
            out.push(msg, tdz());
            function mk(v) {
                function get(o) { return o === v; }
                function use(o) { return get(o); }
                return use;
            }
            var u1 = mk(1), u2 = mk(2), hits = 0;
            for (var i = 0; i < 20; i++) hits += u1(1) + u2(1) * 10 + u2(2) * 100;
            out.push(hits);
        })();
        (function () {
            "use strict";
            function st() { return typeof this; }
            function call() { return st(); }
            out.push(call(), call());
        })();
        console.log(out.join(" "));
    "#;
    assert!(
        reg_ops(src).iter().any(|op| matches!(
            op,
            chidori_js::reg::ROp::InlineCall { .. } | chidori_js::reg::ROp::InlineCallUp { .. }
        )),
        "nothing was inlined"
    );
    let [stack, reg] = both_tiers(src);
    let base = run_budgeted(&stack, None);
    assert_eq!(
        base.0,
        ["32340 90 object 3018 90 bad null|true|true|true|true|true|bad null|true|true|true|true|true|bad null|true|true|true|true|true| 5 2020 undefined undefined"],
        "{base:?}"
    );
    assert_eq!(run_budgeted(&reg, None), base);
    let total = 1_000_000
        - run_budgeted(&stack, Some(1_000_000))
            .2
            .expect("budget installed");
    for k in (0..=total + 2).step_by(23).chain(total - 3..=total + 2) {
        assert_eq!(
            run_budgeted(&stack, Some(k)),
            run_budgeted(&reg, Some(k)),
            "budget {k} diverged"
        );
    }
}

/// Recursion that passes through a call expanded in place reaches the
/// call-depth limit at exactly the depth it does on the stack tier: the
/// copy enters a call level as the call would.
#[test]
fn inlined_calls_count_toward_the_depth_limit() {
    let src = r#"
        var out = [];
        (function () {
            var depth = 0;
            function down(n) { depth = n; return step(n); }
            function step(n) { return down(n + 1); }
            function leaf(n) { return n; }
            function lean(n) { depth = n; return leaf(n) === -1 ? 0 : lean(leaf(n) + 1); }
            [down, lean].forEach(function (f) {
                try { f(0); } catch (e) { out.push(e instanceof RangeError, depth); }
            });
        })();
        console.log(out.join(" "));
    "#;
    let src = src.to_string();
    let got = std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(move || {
            let [stack, reg] = both_tiers(&src);
            (run_budgeted(&stack, None), run_budgeted(&reg, None))
        })
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(got.0, got.1);
    assert!(got.0 .0[0].starts_with("true "), "{got:?}");
}

/// Every function of `src` (register tier) with its lean class.
fn lean_classes(src: &str) -> Vec<(String, u8)> {
    use chidori_js::bytecode::{Const, FuncProto};
    fn walk(p: &FuncProto, out: &mut Vec<(String, u8)>) {
        if let Some(reg) = &p.reg {
            out.push((p.name.clone(), reg.lean));
        }
        for c in &p.consts {
            if let Const::Func(nested) = c {
                walk(nested, out);
            }
        }
    }
    let proto = chidori_js::compiler::compile_script_regs(src, true).expect("compiles");
    let mut out = Vec::new();
    walk(&proto, &mut out);
    out
}

/// A function with captured bindings is entered on the lean path too
/// (`LEAN_CELLS`): each call gets cells of its own, as the ordinary entry
/// gives them, whether it comes from script, from a built-in's callback,
/// from `new` or from itself, and whether it returns or throws. A closure
/// kept from an earlier call keeps that call's binding; a binding in its
/// dead zone is still in it on the next call.
#[test]
fn lean_calls_with_cells_give_each_call_its_own_cells() {
    let src = r#"
        var out = [], kept = [];
        function counter(start) { var n = start; return function () { return ++n; }; }
        function pair(a) { var b = a * 2; kept.push(function () { return a + ":" + b; }); return b; }
        function rec(d) { var mine = d; var get = function () { return mine; }; return d === 0 ? get() : rec(d - 1) + "," + get(); }
        function thrower(x) { var c = x; var f = function () { return c; }; if (x % 3 === 0) throw new Error("t" + f()); return f(); }
        function Point(x) { var px = x; this.get = function () { return px; }; }
        function tdz(f) { var g = function () { return z; }; try { if (f) return g(); } catch (e) { return e.constructor.name; } let z = 7; return g(); }
        var total = 0;
        for (var i = 0; i < 30; i++) {
            var c = counter(i);
            c(); total += c();
            total += pair(i);
            try { total += thrower(i); } catch (e) { out.push(e.message); }
        }
        out.push(total, kept.length, kept[0](), kept[17](), kept[29]());
        out.push(rec(4));
        out.push([1, 2, 3].map(pair).join("/"), kept[30](), kept[32]());
        var pts = [];
        for (var j = 0; j < 5; j++) pts.push(new Point(j * 10));
        out.push(pts.map(function (p) { return p.get(); }).join("/"));
        out.push(tdz(true), tdz(false), tdz(true));
        console.log(out.join(" "));
    "#;
    let classes = lean_classes(src);
    for name in ["counter", "pair", "rec", "thrower", "Point", "tdz"] {
        assert!(
            classes
                .iter()
                .any(|(n, c)| n == name && *c == chidori_js::reg::LEAN_CELLS),
            "{name}: {classes:?}"
        );
    }
    let [stack, reg] = both_tiers(src);
    let base = run_budgeted(&stack, None);
    assert_eq!(
        base.0,
        ["t0 t3 t6 t9 t12 t15 t18 t21 t24 t27 1665 30 0:0 17:34 29:58 0,1,2,3,4 2/4/6 1:2 3:6 0/10/20/30/40 ReferenceError 7 ReferenceError"],
        "{base:?}"
    );
    assert_eq!(run_budgeted(&reg, None), base);
    let total = 1_000_000
        - run_budgeted(&stack, Some(1_000_000))
            .2
            .expect("budget installed");
    for k in (0..=total + 2).step_by(97).chain(total - 3..=total + 2) {
        assert_eq!(
            run_budgeted(&stack, Some(k)),
            run_budgeted(&reg, Some(k)),
            "budget {k} diverged"
        );
    }
}

/// The cells a finished lean call gave back keep nothing alive: what only
/// they held is reclaimed by the next collection, while a closure that
/// still holds its call's cell keeps that value, and later calls that
/// reuse the frame and the pooled cells see only their own bindings.
#[test]
fn lean_call_cells_keep_nothing_alive() {
    let mut e = Engine::new();
    e.vm.gc_auto = false;
    let v = e
        .eval(
            r#"
            var box = [{ tag: "held" }], keep = null;
            function cap(o, k) { var c = o; var f = function () { return c.tag; }; if (k) keep = f; return f().length; }
            cap(box[0], false); cap(box[0], false);
            box[0]
            "#,
        )
        .unwrap();
    let chidori_js::Value::Object(held) = v else {
        panic!("{v:?}")
    };
    e.eval("cap({ tag: 'other' }, false); box.length = 0; 0")
        .unwrap();
    e.vm.release_host_roots();
    e.vm.collect_garbage();
    assert!(held.is_collected());
    let v = e
        .eval("var n = 0; for (var i = 0; i < 40; i++) n += cap({ tag: 'k' + i }, i === 7); n + ':' + keep()")
        .unwrap();
    assert_eq!(e.vm.to_string_lossy(&v), "110:k7");
    e.vm.release_host_roots();
    e.vm.collect_garbage();
    let v = e.eval("keep() + ':' + cap({ tag: 'z' }, false)").unwrap();
    assert_eq!(e.vm.to_string_lossy(&v), "k7:1");
}

/// An async function that calls functions with captured bindings on
/// either side of its awaits, and calls the closures they returned after
/// resuming, sees each call's own bindings.
#[test]
fn lean_call_cells_and_suspension() {
    let src = r#"
        function mk(i) { var v = "v" + i; return function () { return v; }; }
        function bump(o) { var n = o.n; var f = function () { return ++n; }; f(); o.n = f(); return o.n; }
        async function job(tag, k) {
            var got = [], o = { n: 0 };
            for (var i = 0; i < k; i++) {
                var g = mk(tag + i);
                await null;
                bump(o);
                got.push(g());
                await Promise.resolve(mk(i)());
            }
            return got.join(",") + "/" + o.n;
        }
        Promise.all([job("a", 3), job("b", 2)]).then(function (r) { console.log(r.join(" ")); });
    "#;
    let [stack, reg] = both_tiers(src);
    let base = run_budgeted(&stack, None);
    assert_eq!(base.0, ["va0,va1,va2/6 vb0,vb1/4"], "{base:?}");
    assert_eq!(run_budgeted(&reg, None), base);
}

/// The lean entry resets exactly the registers a function may read before
/// writing them (`RegProto::entry_mask`): with the others written first in
/// between (holes in the mask), and past the 64 registers the mask covers
/// (every register below the bound then), what an earlier call left is
/// never what a later one reads.
#[test]
fn lean_entry_resets_what_is_read_first() {
    let src = r#"
        function holes(a, k) { var x = a + 1; var y; var z = x * 2; var w; if (k & 1) y = z; if (k & 2) w = x; var t = z + x; return typeof y + typeof w + t; }
        BIG
        var seen = {};
        for (var i = 0; i < 24; i++) {
            seen[holes(i, i % 4)] = 1;
            seen[holes({}, 0)] = 1;
            seen["big:" + big(i, i % 2)] = 1;
            [0, 1].map(function (k) { return holes(k, 0); }).forEach(function (r) { seen["m:" + r] = 1; });
        }
        console.log(Object.keys(seen).length, Object.keys(seen).filter(function (k) { return /undefined/.test(k); }).length);
    "#.replace("BIG", "function big(p, q) { var v0 = p + 0; var v1 = p + 1; var v2 = p + 2; var v3 = p + 3; var v4 = p + 4; var v5 = p + 5; var v6 = p + 6; var v7 = p + 7; var v8 = p + 8; var v9 = p + 9; var v10 = p + 10; var v11 = p + 11; var v12 = p + 12; var v13 = p + 13; var v14 = p + 14; var v15 = p + 15; var v16 = p + 16; var v17 = p + 17; var v18 = p + 18; var v19 = p + 19; var v20 = p + 20; var v21 = p + 21; var v22 = p + 22; var v23 = p + 23; var v24 = p + 24; var v25 = p + 25; var v26 = p + 26; var v27 = p + 27; var v28 = p + 28; var v29 = p + 29; var v30 = p + 30; var v31 = p + 31; var v32 = p + 32; var v33 = p + 33; var v34 = p + 34; var v35 = p + 35; var v36 = p + 36; var v37 = p + 37; var v38 = p + 38; var v39 = p + 39; var v40 = p + 40; var v41 = p + 41; var v42 = p + 42; var v43 = p + 43; var v44 = p + 44; var v45 = p + 45; var v46 = p + 46; var v47 = p + 47; var v48 = p + 48; var v49 = p + 49; var v50 = p + 50; var v51 = p + 51; var v52 = p + 52; var v53 = p + 53; var v54 = p + 54; var v55 = p + 55; var v56 = p + 56; var v57 = p + 57; var v58 = p + 58; var v59 = p + 59; var v60 = p + 60; var v61 = p + 61; var v62 = p + 62; var v63 = p + 63; var v64 = p + 64; var v65 = p + 65; var v66 = p + 66; var v67 = p + 67; var late; if (q) late = 1; return typeof late + (v0 + v1 + v2 + v3 + v4 + v5 + v6 + v7 + v8 + v9 + v10 + v11 + v12 + v13 + v14 + v15 + v16 + v17 + v18 + v19 + v20 + v21 + v22 + v23 + v24 + v25 + v26 + v27 + v28 + v29 + v30 + v31 + v32 + v33 + v34 + v35 + v36 + v37 + v38 + v39 + v40 + v41 + v42 + v43 + v44 + v45 + v46 + v47 + v48 + v49 + v50 + v51 + v52 + v53 + v54 + v55 + v56 + v57 + v58 + v59 + v60 + v61 + v62 + v63 + v64 + v65 + v66 + v67); }");
    let [stack, reg] = both_tiers(&src);
    let base = run_budgeted(&stack, None);
    assert_eq!(run_budgeted(&reg, None), base);
    assert!(base.1.is_empty(), "{base:?}");
    assert_eq!(base.0, ["51 33"], "{base:?}");
    let reg_of = |name: &str| {
        use chidori_js::bytecode::Const;
        reg.consts
            .iter()
            .find_map(|c| match c {
                Const::Func(p) if p.name == name => p.reg.clone(),
                _ => None,
            })
            .expect("register program")
    };
    let (h, b) = (reg_of("holes"), reg_of("big"));
    assert!(
        h.entry_init <= 64 && h.entry_mask != (1 << h.entry_init) - 1,
        "{h:?}"
    );
    assert!(b.entry_init > 64, "{b:?}");
}

/// The guard of an expanded call remembers the last callee and caller it
/// let through: a binding that comes to hold another closure of the same
/// declaration, over other variables, still takes the call, and going back
/// to the first closure runs the copy again. Both tiers agree, under every
/// op budget too.
#[test]
fn inlined_call_guard_sees_a_new_closure() {
    let src = r#"
        var out = [];
        (function () {
            function mk(v) {
                function get() { return v; }
                function use() { return get() + get(); }
                function swap(g) { var old = get; get = g; return old; }
                return [use, swap, get];
            }
            var a = mk(1), b = mk(2), s = "";
            for (var round = 0; round < 3; round++) {
                for (var i = 0; i < 4; i++) s += a[0]() + "," + b[0]() + ";";
                var old = a[1](round % 2 ? a[2] : b[2]);
                s += "|";
            }
            for (var i = 0; i < 6; i++) {
                a[1](i % 2 ? a[2] : b[2]);
                s += a[0]();
            }
            out.push(s);
        })();
        console.log(out.join(" "));
    "#;
    assert!(
        reg_ops(src).iter().any(|op| matches!(
            op,
            chidori_js::reg::ROp::InlineCall { .. } | chidori_js::reg::ROp::InlineCallUp { .. }
        )),
        "nothing was inlined"
    );
    let [stack, reg] = both_tiers(src);
    let base = run_budgeted(&stack, None);
    assert_eq!(
        base.0,
        ["2,4;2,4;2,4;2,4;|4,4;4,4;4,4;4,4;|2,4;2,4;2,4;2,4;|424242"],
        "{base:?}"
    );
    assert_eq!(run_budgeted(&reg, None), base);
    let total = 1_000_000
        - run_budgeted(&stack, Some(1_000_000))
            .2
            .expect("budget installed");
    for k in (0..=total + 2).step_by(7) {
        assert_eq!(
            run_budgeted(&stack, Some(k)),
            run_budgeted(&reg, Some(k)),
            "budget {k} diverged"
        );
    }
}

/// A call inside an expanded call's copy is expanded too: the inner copy
/// keeps the call's semantics — a binding that later holds another
/// function, `this`, a getter on the receiver, throws from either level
/// (message and every frame of the stack, innermost first) and the call
/// depth. Both tiers agree, under every op budget too.
#[test]
fn nested_inlined_calls_keep_call_semantics() {
    let src = r#"
        var out = [];
        (function () {
            var hits = 0;
            function leaf(o) { hits++; return o.x; }
            function mid(o) { return leaf(o) + 1; }
            function top(o) { return mid(o) * 2; }
            function self() { return typeof this; }
            function who() { return self(); }
            function outer() { return who(); }
            var s = 0;
            for (var i = 0; i < 20; i++) s += top({ x: i });
            out.push(s, hits, outer());
            var msg = "";
            for (var i = 0; i < 3; i++) {
                try { top(null); } catch (e) { msg += (e instanceof TypeError) + "|" + /at leaf[\s\S]*at mid[\s\S]*at top/.test(e.stack) + "|"; }
                var g = { get x() { throw new Error("getter " + i); } };
                try { top(g); } catch (e) { msg += e.message + "|" + /at get x[\s\S]*at leaf[\s\S]*at mid[\s\S]*at top/.test(e.stack) + "|"; }
            }
            out.push(msg);
            leaf = function (o) { return -o.x; };
            s = 0;
            for (var i = 0; i < 5; i++) s += top({ x: i });
            out.push(s, hits);
        })();
        console.log(out.join(" "));
    "#;
    let ops = reg_ops(src);
    assert!(
        ops.iter()
            .filter(|op| matches!(
                op,
                chidori_js::reg::ROp::InlineCall { .. } | chidori_js::reg::ROp::InlineCallUp { .. }
            ))
            .count()
            >= 12,
        "the nested call was not expanded"
    );
    let [stack, reg] = both_tiers(src);
    let base = run_budgeted(&stack, None);
    assert_eq!(
        base.0,
        ["420 20 object true|true|getter 0|true|true|true|getter 1|true|true|true|getter 2|true| -10 26"],
        "{base:?}"
    );
    assert_eq!(run_budgeted(&reg, None), base);
    let total = 1_000_000
        - run_budgeted(&stack, Some(1_000_000))
            .2
            .expect("budget installed");
    for k in (0..=total + 2).step_by(13) {
        assert_eq!(
            run_budgeted(&stack, Some(k)),
            run_budgeted(&reg, Some(k)),
            "budget {k} diverged"
        );
    }
}

/// A callee with `try`/`catch` is expanded in place too: a throw its own
/// handler catches stays in the call (from the callee, from what it calls,
/// from a getter on its receiver), a `return` inside the `try` leaves the
/// handler behind, a rethrow from the `catch` leaves the call with the
/// callee's frame on the stack, and a handler of the caller around the
/// call still catches what the callee lets through. Both tiers agree,
/// under every op budget too.
#[test]
fn inlined_calls_with_try_catch_keep_call_semantics() {
    let src = r#"
        var out = [];
        (function () {
            var log = "";
            function boom(x) { if (x > 2) throw new Error("boom " + x); return x; }
            function safe(o, x) {
                try { return o.v + boom(x); } catch (e) { log += "c" + x; return -1; }
            }
            function strict(o) {
                try { return o.v; } catch (e) { throw new Error("re " + e.message); }
            }
            function twice(o, x) { return safe(o, x) + safe(o, x + 1); }
            var s = 0;
            for (var i = 0; i < 5; i++) s += safe({ v: 10 }, i) + twice({ v: 1 }, i);
            var g = { get v() { throw new Error("getter"); } };
            out.push(s, log, safe(g, 0), log);
            var msg = "";
            for (var i = 0; i < 3; i++) {
                try { strict(g); } catch (e) { msg += e.message + "|" + /at strict/.test(e.stack) + "|"; }
                try { strict(null); } catch (e) { msg += /^re /.test(e.message) + "|"; }
                msg += strict({ v: i }) + "|";
            }
            out.push(msg);
        })();
        console.log(out.join(" "));
    "#;
    // Four `try`s in the source; more once the callees are copied.
    assert!(
        reg_ops(src)
            .iter()
            .filter(|op| matches!(op, chidori_js::reg::ROp::PushTryHandler { .. }))
            .count()
            > 4,
        "no callee with a handler was inlined"
    );
    let [stack, reg] = both_tiers(src);
    let base = run_budgeted(&stack, None);
    assert_eq!(
        base.0,
        ["37 c3c3c3c4c4c4c5 -1 c3c3c3c4c4c4c5c0 re getter|true|true|0|re getter|true|true|1|re getter|true|true|2|"],
        "{base:?}"
    );
    assert_eq!(run_budgeted(&reg, None), base);
    let total = 1_000_000
        - run_budgeted(&stack, Some(1_000_000))
            .2
            .expect("budget installed");
    for k in (0..=total + 2).step_by(11) {
        assert_eq!(
            run_budgeted(&stack, Some(k)),
            run_budgeted(&reg, Some(k)),
            "budget {k} diverged"
        );
    }
}

/// A callee that builds an object literal, or reads a variable of a scope
/// the caller does not capture (the caller, and each function between,
/// comes to capture it), is expanded in place too, as is a call whose
/// argument is read from a captured variable of the caller. Writes to the
/// variable after the copy was made are seen through it. Both tiers agree,
/// under every op budget too.
#[test]
fn inlined_calls_reach_far_variables_and_build_literals() {
    let src = r#"
        var out = [];
        (function () {
            var base = 100;
            function mk(x) { return { a: x + base, b: x }; }
            function mid(n) {
                var seen = 0;
                function inner(i) { var o = mk(i); return o.a - o.b; }
                function use() { return mk(seen).b; }
                var s = 0;
                for (var i = 0; i < n; i++) { seen = i; s += inner(i) + use(); }
                return s;
            }
            out.push(mid(5));
            base = 7;
            out.push(mid(3), JSON.stringify(mk(1)));
        })();
        console.log(out.join(" "));
    "#;
    // One literal in the source; a copy of `mk` in `inner`, `use`, the
    // copies of those in `mid`, and the outer function.
    assert!(
        reg_ops(src)
            .iter()
            .filter(|op| matches!(op, chidori_js::reg::ROp::NewObjectTpl { .. }))
            .count()
            >= 5,
        "the calls were not expanded"
    );
    let [stack, reg] = both_tiers(src);
    let base = run_budgeted(&stack, None);
    assert_eq!(base.0, [r#"510 24 {"a":8,"b":1}"#], "{base:?}");
    assert_eq!(run_budgeted(&reg, None), base);
    let total = 1_000_000
        - run_budgeted(&stack, Some(1_000_000))
            .2
            .expect("budget installed");
    for k in (0..=total + 2).step_by(5) {
        assert_eq!(
            run_budgeted(&stack, Some(k)),
            run_budgeted(&reg, Some(k)),
            "budget {k} diverged"
        );
    }
}

/// An expanded call resets only the callee variables its code may read
/// before writing them (a `var` read on a path that never assigned it
/// still reads `undefined`, never what an earlier run of the copy left),
/// and a parameter the callee only reads is read from the argument's own
/// register: the same register passed twice, an argument the call's result
/// overwrites, a missing argument, a copy that falls back to the call or
/// throws, and a parameter the callee assigns (the caller's variable keeps
/// its value) all agree on both tiers, under every op budget too.
#[test]
fn inlined_calls_bind_read_only_parameters_in_place() {
    let src = r#"
        var out = [];
        (function () {
            var log = [];
            function side(a) { log.push(a); return a * 100; }
            function pick(a) { var x; if (a) x = a * 2; return x; }
            function first(a) { let y = a + 1; return y; }
            function bump(a) { a = a + 1; return a; }
            function inc(a) { return a + 1; }
            function sum3(a, b, c) { return a + b + c; }
            function twice(a, b) { return a * 10 + b; }
            function late(a, b) { return b === undefined ? "u" + a : a + b; }
            function far(a, b) { if (a > 3) return side(a + b); return a - b; }
            function chk(a, b) { if (a === 3) throw new Error("e" + a + b); return a; }
            var acc = [];
            for (var i = 0; i < 6; i++) {
                var v = i;
                acc.push(pick(i % 2), first(i), bump(v), v, sum3(v, i, v), twice(v, v));
                acc.push(late(i), late(i, 1), far(i, v), far(v, 1));
                v = inc(v);
                acc.push(v);
                try { acc.push(chk(i, v)); } catch (e) { acc.push(e.message, i, v); }
            }
            out.push(acc.join(","), log.join(","));
        })();
        console.log(out.join(" "));
    "#;
    assert!(
        reg_ops(src)
            .iter()
            .filter(|op| matches!(
                op,
                chidori_js::reg::ROp::InlineCall { .. } | chidori_js::reg::ROp::InlineCallUp { .. }
            ))
            .count()
            >= 9,
        "the calls were not expanded"
    );
    let [stack, reg] = both_tiers(src);
    let base = run_budgeted(&stack, None);
    assert_eq!(
        base.0,
        [",1,1,0,0,0,u0,1,0,-1,1,0,2,2,2,1,3,11,u1,2,0,0,2,1,\
             ,3,3,2,6,22,u2,3,0,1,3,2,2,4,4,3,9,33,u3,4,0,2,4,e34,3,4,\
             ,5,5,4,12,44,u4,5,800,500,5,4,2,6,6,5,15,55,u5,6,1000,600,6,5 \
             8,5,10,6"],
        "{base:?}"
    );
    assert_eq!(run_budgeted(&reg, None), base);
    let total = 1_000_000
        - run_budgeted(&stack, Some(1_000_000))
            .2
            .expect("budget installed");
    for k in (0..=total + 2).step_by(13) {
        assert_eq!(
            run_budgeted(&stack, Some(k)),
            run_budgeted(&reg, Some(k)),
            "budget {k} diverged"
        );
    }
}

/// A `new` of a plain function declaration is expanded in place: the copy
/// makes `this` from the constructor's `prototype` (a replaced one after
/// many calls, or one that is not an object, which falls back to
/// `Object.prototype`), sees `new.target`, gives back an object it returns
/// and `this` for anything else, leaves the call level and the trace on a
/// throw, and serves a subclass that calls it. A block that calls on the
/// hot path is copied with its call. Both tiers agree, under every op
/// budget too.
#[test]
fn inlined_constructors_behave_as_new() {
    let src = r#"
        var out = [];
        (function () {
            function P(a, b) { this.a = a; this.b = b; }
            P.prototype.sum = function () { return this.a + this.b; };
            function Q(x) { this.x = x; return { y: x }; }
            function R(x) { this.x = x; return 5; }
            function T() { this.t = new.target === T; }
            function E(x) { if (x > 3) throw new Error("bad" + x); this.x = x; }
            function U(x) { this.u = x; if (x > 2) return; this.v = x; }
            function twice(x) { return x * 2; }
            function V(x) { this.w = x > 1 ? twice(x) : -x; }
            function B(x) { P.call(this, x, 1); this.c = 3; }
            B.prototype = Object.create(P.prototype);
            class C extends P { constructor(x) { super(x, 2); this.d = 4; } }
            function run(n) {
                var s = 0;
                for (var i = 0; i < n; i++) {
                    var p = new P(i, 1); s += p.sum();
                    var q = new Q(i); s += q.y + (q.x === undefined ? 1 : 0) + (q instanceof Q ? 100 : 0);
                    var r = new R(i); s += r.x + (r instanceof R ? 1 : 0);
                    s += new T().t ? 1 : 0;
                    var u = new U(i); s += u.u + (u.v === undefined ? 10 : u.v);
                    s += new V(i).w;
                    var b = new B(i); s += b.sum() + b.c + (b instanceof P ? 1 : 0);
                    var c = new C(i); s += c.sum() + c.d;
                }
                return s;
            }
            out.push(run(20));
            var msg = "";
            for (var j = 0; j < 6; j++) {
                try { new E(j); msg += j; } catch (e) {
                    msg += "|" + e.message + "|" + /at E \(/.test(e.stack);
                }
            }
            out.push(msg);
            P.prototype = { sum: function () { return -1; } };
            out.push(run(3));
            P.prototype = 7;
            var o = new P(1, 2);
            out.push(Object.getPrototypeOf(o) === Object.prototype, o.a + o.b);
            function Count(x) { this.k = x; }
            var made = 0;
            Object.defineProperty(Count, "prototype", { value: { m: 1 }, writable: false });
            for (var k = 0; k < 5; k++) made += new Count(k).m + new Count(k).k;
            out.push(made);
        })();
        console.log(out.join(" "));
    "#;
    assert!(
        reg_ops(src)
            .iter()
            .any(|op| matches!(op, chidori_js::reg::ROp::InlineNew { .. })),
        "no `new` was expanded"
    );
    let [stack, reg] = both_tiers(src);
    let base = run_budgeted(&stack, None);
    assert_eq!(
        base.0,
        ["1990 0123|bad4|true|bad5|true 57 true 3 15"],
        "{base:?}"
    );
    assert_eq!(run_budgeted(&reg, None), base);
    let total = 1_000_000
        - run_budgeted(&stack, Some(1_000_000))
            .2
            .expect("budget installed");
    for k in (0..=total + 2).step_by(13) {
        assert_eq!(
            run_budgeted(&stack, Some(k)),
            run_budgeted(&reg, Some(k)),
            "budget {k} diverged"
        );
    }
}

/// A call whose callee is loaded from an upvalue just before it has the
/// load folded into its guard (`ROp::InlineCallUp`): the guard reads the
/// variable itself, and only a failing guard loads it for the original
/// call. A binding that comes to hold another function and then the first
/// one again, missing arguments, a throw that leaves the copy for the
/// original call, a caught throw, recursion through the copy and a throw's
/// stack all stay as the call has them. Both tiers agree, under every op
/// budget too.
#[test]
fn inlined_calls_read_their_callee_in_the_guard() {
    let src = r#"
        var out = [];
        (function () {
            var k = 2;
            function f(a, b) { return b === undefined ? a * k : a + b; }
            function g(a) { if (a < 0) throw new Error("neg" + a); return a + 1; }
            function h(n) { return n <= 0 ? 0 : n + h2(n - 1); }
            function h2(n) { return h(n); }
            function t(a) { try { return g(a); } catch (e) { return e.message; } }
            function user(n) {
                var s = [];
                for (var i = -2; i < n; i++) {
                    s.push(f(i), f(i, 3), t(i), h(i > 0 ? i : 0));
                    try { s.push(g(i)); } catch (e) { s.push(e.message, /at g/.test(e.stack)); }
                }
                return s.join(",");
            }
            out.push(user(5));
            var saved = f;
            f = function (a) { return "x" + a; };
            out.push(user(1));
            f = saved;
            k = 3;
            out.push(user(1));
        })();
        console.log(out.join(" "));
    "#;
    assert!(
        reg_ops(src)
            .iter()
            .any(|op| matches!(op, chidori_js::reg::ROp::InlineCallUp { .. })),
        "no guard reads its callee"
    );
    let [stack, reg] = both_tiers(src);
    let base = run_budgeted(&stack, None);
    assert_eq!(
        base.0,
        [
            "-4,1,neg-2,0,neg-2,true,-2,2,neg-1,0,neg-1,true,0,3,1,0,1,2,4,2,1,2,\
          4,5,3,3,3,6,6,4,6,4,8,7,5,10,5 \
          x-2,x-2,neg-2,0,neg-2,true,x-1,x-1,neg-1,0,neg-1,true,x0,x0,1,0,1 \
          -6,1,neg-2,0,neg-2,true,-3,2,neg-1,0,neg-1,true,0,3,1,0,1"
        ],
        "{base:?}"
    );
    assert_eq!(run_budgeted(&reg, None), base);
    let total = 1_000_000
        - run_budgeted(&stack, Some(1_000_000))
            .2
            .expect("budget installed");
    for k in (0..=total + 2).step_by(7) {
        assert_eq!(
            run_budgeted(&stack, Some(k)),
            run_budgeted(&reg, Some(k)),
            "budget {k} diverged"
        );
    }
}

/// The argument moves in front of an expanded call run only for the
/// original call: the copy reads what they would have moved, and a failing
/// guard or a throwing block that leaves the copy for the call runs them
/// first. Missing arguments, a binding that holds another function for a
/// while, recursion through the copy and a throw's message and stack all
/// stay as the call has them. Both tiers agree, under every op budget too.
#[test]
fn inlined_calls_read_their_arguments_where_they_are() {
    let src = r#"
        var out = [];
        (function () {
            function four(a, b, c, d) { return a * 1000 + b * 100 + c * 10 + (d === undefined ? 9 : d); }
            function chk(a, b, c, d) { if (a > b) throw new Error(a + ">" + b + c + d); return b - a + c - d; }
            function fib(n, a, b, c) { return n < 2 ? n : fib2(n - 1, a, b, c) + fib2(n - 2, c, b, a); }
            function fib2(n, a, b, c) { return fib(n, b, c, a); }
            function user(n) {
                var s = [];
                for (var i = 0; i < n; i++) {
                    var x = i, y = i * 2, z = n - i;
                    s.push(four(x, y, z, i), four(z, x, y), four(y, y, y, y));
                    try { s.push(chk(z, y, x, i)); } catch (e) { s.push(e.message, /at chk/.test(e.stack)); }
                    s.push(fib(x % 7, x, y, z));
                }
                return s.join(",");
            }
            out.push(user(6));
            var keep = four;
            four = function (a, b, c, d) { return [a, b, c, d].join("/"); };
            out.push(user(2));
            four = keep;
            out.push(user(2));
        })();
        console.log(out.join(" "));
    "#;
    fn moved(p: &chidori_js::bytecode::FuncProto) -> bool {
        use chidori_js::reg::ROp;
        let here = p.reg.as_ref().is_some_and(|reg| {
            reg.code.iter().any(|op| match op {
                ROp::InlineCall { fail, .. } | ROp::InlineCallUp { fail, .. } => {
                    matches!(reg.code.get(*fail as usize), Some(ROp::Mov { .. }))
                }
                _ => false,
            })
        });
        here || p.consts.iter().any(|c| match c {
            chidori_js::bytecode::Const::Func(f) => moved(f),
            _ => false,
        })
    }
    let proto = chidori_js::compiler::compile_script_regs(src, true).expect("compiles");
    assert!(moved(&proto), "no argument move went behind a copy");
    let [stack, reg] = both_tiers(src);
    let base = run_budgeted(&stack, None);
    assert_eq!(
        base.0,
        [
            "60,6009,0,6>000,true,0,1251,5129,2222,5>211,true,1,2442,4249,4444,0,1,\
          3633,3369,6666,3,2,4824,2489,8888,6,3,6015,1609,11110,9,5 \
          0/0/2/0,2/0/0/,0/0/0/0,2>000,true,0,1/2/1/1,1/1/2/,2/2/2/2,1,1 \
          20,2009,0,2>000,true,0,1211,1129,2222,1,1"
        ],
        "{base:?}"
    );
    assert_eq!(run_budgeted(&reg, None), base);
    let total = 1_000_000
        - run_budgeted(&stack, Some(1_000_000))
            .2
            .expect("budget installed");
    for k in (0..=total + 2).step_by(7) {
        assert_eq!(
            run_budgeted(&stack, Some(k)),
            run_budgeted(&reg, Some(k)),
            "budget {k} diverged"
        );
    }
}

/// An inline guard that knows its callee by the heap slot of the function
/// object it last let through forgets it once slots are freed: functions
/// allocated after the one it knew was collected (one of them in its slot)
/// never run that one's copy. A callee that captures the caller's own
/// variables, and a `new`, keep checking the function itself.
#[test]
fn inlined_call_guard_forgets_freed_slots() {
    let mut e = Engine::new();
    e.vm.gc_auto = false;
    // Register-tier code, so the calls are expanded.
    fn eval(e: &mut Engine, src: &str) -> chidori_js::Value {
        let proto = chidori_js::compiler::compile_script_regs(src, true).expect("compiles");
        let f = e.vm.make_closure(std::rc::Rc::new(proto), Vec::new());
        let v =
            e.vm.call(
                chidori_js::Value::Object(f),
                chidori_js::Value::Undefined,
                &[],
            )
            .expect("runs");
        e.vm.release_host_roots();
        v
    }
    let v = eval(
        &mut e,
        r#"
            function c(x) { return x + 1; }
            function P(x) { this.x = x; }
            function mk(m) { return (x) => x * m; }
            function user() { try { return c(0) + c(1) + c(2); } catch (e) { return -1; } }
            function made() { return new P(1).x + new P(2).x + new P(3).x; }
            function outer(n) {
                var k = n;
                function own(x) { return x + k; }
                return own(0) + own(1) + own(2);
            }
            user() + ":" + made() + ":" + outer(1) + ":" + outer(2);
            "#,
    );
    assert_eq!(e.vm.to_string_lossy(&v), "6:6:6:9");
    let v = eval(&mut e, "c");
    let chidori_js::Value::Object(old) = v else {
        panic!("{v:?}")
    };
    eval(&mut e, "c = null; 0");
    e.vm.release_host_roots();
    e.vm.collect_garbage();
    assert!(old.is_collected());
    // The first loop makes one function object a turn, and the first few
    // take the slots the collection freed, `c`'s among them. (Each `try`
    // keeps its code from running as a loop or function kernel, which
    // would make the calls itself.)
    let v = eval(
        &mut e,
        r#"
            var cs = [], r = [];
            for (var k = 0; k < 40; k++) cs.push(mk(k));
            for (var k = 0; k < 40; k++) { try { c = cs[k]; r.push(user()); } catch (e) {} }
            r.join(",")
            "#,
    );
    let want: Vec<String> = (0..40).map(|k| (3 * k).to_string()).collect();
    assert_eq!(e.vm.to_string_lossy(&v), want.join(","));
    let v = eval(
        &mut e,
        "P = function (x) { this.x = -x; }; made() + ':' + outer(3)",
    );
    assert_eq!(e.vm.to_string_lossy(&v), "-6:12");
}

/// A copy whose call's result nothing reads only leaves the call when it
/// returns (`ROp::InlineLeave`), and one that returns `undefined` into a
/// result that is read writes it without a separate op
/// (`ROp::InlineRetUndef`). Results read on one path but not another, read
/// after a branch or a loop, overwritten from themselves, discarded `new`s,
/// throws after a discarded call (caught by the caller's caller), and
/// callers with a `try` of their own all see what the call gives. Both
/// tiers agree, under every op budget too.
#[test]
fn inlined_calls_whose_result_is_unread_only_leave() {
    let src = r#"
        var out = [];
        (function () {
            var log = [];
            function note(x) { log.push(x); return x * 2; }
            function nothing(x) { log.push(-x); }
            function P(x) { this.x = x; log.push("P" + x); }
            function pick(a, b) { if (a > b) return a; return b; }
            function thrower(x) { if (x > 4) throw new Error("big" + x); return x; }
            function user(n) {
                var s = 0, r = 0, t;
                for (var i = 0; i < n; i++) {
                    note(i);
                    nothing(i);
                    new P(i);
                    r = note(i + 10);
                    r = i;
                    t = nothing(i);
                    if (i % 2) s += pick(i, 3); else pick(i, 3);
                    var u = pick(i, 2);
                    if (i > 2) u = 0;
                    s += u + r + (t === undefined ? 1 : 0);
                    thrower(i);
                }
                return s;
            }
            function guarded(n) {
                var r = 0;
                try { note(n); r = note(n + 1); nothing(n); } catch (e) { r = -1; }
                return r;
            }
            out.push(user(5), log.join(","));
            log.length = 0;
            try { user(7); } catch (e) { out.push(e.message, log.length); }
            out.push(guarded(3));
        })();
        console.log(out.join(" "));
    "#;
    let ops = reg_ops(src);
    for (what, found) in [
        (
            "InlineLeave",
            ops.iter()
                .any(|op| matches!(op, chidori_js::reg::ROp::InlineLeave { .. })),
        ),
        (
            "InlineRetUndef",
            ops.iter()
                .any(|op| matches!(op, chidori_js::reg::ROp::InlineRetUndef { .. })),
        ),
    ] {
        assert!(found, "no {what}");
    }
    let [stack, reg] = both_tiers(src);
    let base = run_budgeted(&stack, None);
    assert_eq!(
        base.0,
        ["27 0,0,P0,10,0,1,-1,P1,11,-1,2,-2,P2,12,-2,3,-3,P3,13,-3,4,-4,P4,14,-4 big5 30 8"],
        "{base:?}"
    );
    assert_eq!(run_budgeted(&reg, None), base);
    let total = 1_000_000
        - run_budgeted(&stack, Some(1_000_000))
            .2
            .expect("budget installed");
    for k in (0..=total + 2).step_by(7) {
        assert_eq!(
            run_budgeted(&stack, Some(k)),
            run_budgeted(&reg, Some(k)),
            "budget {k} diverged"
        );
    }
}

/// `hasOwnProperty` and `Function.prototype.call`, which a register-tier
/// call site runs without their closures when the callee is still exactly
/// that builtin (`NativeKind`): plain and exotic receivers, keys of every
/// kind, a key whose conversion runs code, getters (never run), missing
/// arguments, thrown errors with their stack text, `call` on native,
/// bytecode, bound and non-callable targets, recursion through `call` to
/// the depth limit, and both builtins replaced by user functions. Both
/// tiers agree, under every op budget too.
#[test]
fn builtin_calls_run_in_place_keep_their_semantics() {
    let src = r#"
        var out = [];
        (function () {
            var log = [];
            var hop = Object.prototype.hasOwnProperty;
            var o = { a: 1, get g() { log.push("get"); return 2; } };
            var sym = Symbol("s");
            o[sym] = 3;
            o[7] = 4;
            var dict = {};
            for (var i = 0; i < 40; i++) dict["k" + i] = i;
            delete dict.k3;
            var arr = [1, 2];
            var prox = new Proxy({ p: 1 }, {
                getOwnPropertyDescriptor: function (t, k) {
                    log.push("gopd:" + String(k));
                    return Object.getOwnPropertyDescriptor(t, k);
                }
            });
            var key = { toString: function () { log.push("ts"); return "a"; } };
            var res = [];
            for (var r = 0; r < 3; r++) {
                res.push(
                    o.hasOwnProperty("a"), o.hasOwnProperty("b"), o.hasOwnProperty("g"),
                    o.hasOwnProperty(sym), o.hasOwnProperty(7), o.hasOwnProperty("7"),
                    o.hasOwnProperty(key), o.hasOwnProperty(),
                    dict.hasOwnProperty("k2"), dict.hasOwnProperty("k3"),
                    arr.hasOwnProperty("length"), arr.hasOwnProperty(1), arr.hasOwnProperty("2"),
                    prox.hasOwnProperty("p"), "x".hasOwnProperty("length"),
                    hop.call(o, "a"), hop.call(o, "zz"), hop.call(o, sym), hop.call(o),
                    hop.call(dict, "k5"), hop.call(arr, 0), hop.call(prox, "q"), hop.call(o, key),
                    hop.call(o, "a", "extra")
                );
            }
            out.push(res.join(","), log.join(","));
            var errs = [];
            try { hop.call(null, "a"); } catch (e) { errs.push(e.name); }
            try { hop.call(); } catch (e) { errs.push(e.name); }
            try { hop.call(undefined, { toString: function () { throw new Error("key!"); } }); }
            catch (e) { errs.push(e.message); }
            try { Function.prototype.call.call({}); } catch (e) { errs.push(e.name); }
            out.push(errs.join(","));
            function f(a, b) { return [this === undefined ? "u" : this.n, a, b].join("/"); }
            var bound = f.bind({ n: "B" }, "x");
            var calls = [];
            for (var r = 0; r < 3; r++) {
                calls.push(
                    f.call({ n: 1 }, 2, 3), f.call(), f.call({ n: 4 }), bound.call({ n: 5 }, "y"),
                    Array.prototype.push.call(arr, r), Object.prototype.toString.call([]),
                    Function.prototype.call.call(f, { n: 6 }, 7), String.prototype.slice.call("abc", 1)
                );
            }
            out.push(calls.join(","), arr.length);
            function thrower(x) { if (x > 1) throw new Error("boom" + x); return x; }
            function viaCall(x) { return thrower.call(null, x); }
            try { viaCall(1); viaCall(2); } catch (e) {
                out.push(e.message, e.stack.split("\n").map(function (l) { return l.trim().split(" ")[1]; }).join(">"));
            }
            var depth = 0;
            function rec() { depth++; return rec.call(null); }
            try { rec(); } catch (e) { out.push(e.name, depth > 100); }
            var depth2 = 0;
            function rec2() { depth2++; return hop.call(o, "a") && rec2(); }
            try { rec2(); } catch (e) { out.push(e.name, depth2 > 100); }
            Object.prototype.hasOwnProperty = function (k) { return "own:" + k; };
            out.push(o.hasOwnProperty("a"), hop.call(o, "a"), Object.prototype.hasOwnProperty.call(o, "q"));
            Object.prototype.hasOwnProperty = hop;
            var realCall = Function.prototype.call;
            Function.prototype.call = function (t, k) { return "call:" + k; };
            out.push(hop.call(o, "a"), f.call(null, 1));
            Function.prototype.call = realCall;
            out.push(hop.call(o, "a"), o.hasOwnProperty("a"));
            // Each builtin call at the last few depths before the limit.
            var near = [], deepest = 0;
            function probe(d) {
                var r = [d > deepest - 4];
                try { r.push(hop.call(o, "a")); } catch (e) { r.push(e.name); }
                try { r.push(o.hasOwnProperty("a")); } catch (e) { r.push(e.name); }
                try { r.push(Object.prototype.toString.call(o)); } catch (e) { r.push(e.name); }
                try { r.push(f.call(null, 1)); } catch (e) { r.push(e.name); }
                try { r.push(Function.prototype.call.call(hop, o, "a")); } catch (e) { r.push(e.name); }
                near.push(r.join(","));
            }
            function down(d) {
                deepest = d;
                try { down(d + 1); } catch (e) { if (deepest - d < 4) probe(d); throw e; }
            }
            try { down(0); } catch (e) { out.push(e.name, near.join(";")); }
        })();
        console.log(out.join(" | "));
    "#;
    // The recursions go to the call-depth limit, which is set for a main
    // thread's stack (as in `native_calls_read_arguments_in_place`).
    std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(move || builtin_calls_check(src))
        .unwrap()
        .join()
        .unwrap();
}

fn builtin_calls_check(src: &str) {
    let [stack, reg] = both_tiers(src);
    let base = run_budgeted(&stack, None);
    let row = "true,false,true,true,true,true,true,false,true,false,true,true,false,true,true,\
               true,false,true,false,true,true,false,true,true";
    let want = format!(
        "{row},{row},{row} | ts,gopd:p,gopd:q,ts,ts,gopd:p,gopd:q,ts,ts,gopd:p,gopd:q,ts \
         | TypeError,TypeError,key!,TypeError \
         | 1/2/3,//,4//,B/x/y,3,[object Array],6/7/,bc,1/2/3,//,4//,B/x/y,4,[object Array],6/7/,bc,\
         1/2/3,//,4//,B/x/y,5,[object Array],6/7/,bc | 5 \
         | boom2 | boom2>thrower>viaCall \
         | RangeError | true | RangeError | true \
         | own:a | true | own:q | call:a | call:1 | true | true | RangeError \
         | true,RangeError,true,RangeError,RangeError,RangeError;true,true,true,[object Object],RangeError,RangeError"
    );
    assert_eq!(base.0, [want], "{base:?}");
    assert_eq!(run_budgeted(&reg, None), base);
    let total = 1_000_000
        - run_budgeted(&stack, Some(1_000_000))
            .2
            .expect("budget installed");
    for k in (0..=total + 2).step_by(97) {
        assert_eq!(
            run_budgeted(&stack, Some(k)),
            run_budgeted(&reg, Some(k)),
            "budget {k} diverged"
        );
    }
}

/// `hasOwnProperty`, called directly or through `Function.prototype.call`,
/// answers a plain object's string key without entering the builtin: the
/// answer, the errors and the depth at which the call stops fitting stay
/// those of the builtin itself. Accessors are reported, never run; a key
/// that must be converted, a receiver that is not plain and a missing key
/// take the builtin. Both tiers agree, under every op budget too.
#[test]
fn has_own_property_probe_needs_no_activation() {
    let src = r#"
        var out = [];
        (function () {
            var hop = Object.prototype.hasOwnProperty;
            var runs = 0;
            var o = { get g() { runs++; return 1; }, set s(v) { runs++; } };
            o.plain = 0;
            var keys = ["g", "s", "plain", "nope", "0"];
            var seen = [];
            for (var i = 0; i < 20; i++) {
                var k = keys[i % keys.length];
                seen.push(+o.hasOwnProperty(k) + +hop.call(o, k) + +hop.call([1], k)
                    + +hop.call("abc", k) + +hop.call(Object.create(o), k));
            }
            out.push(seen.join(""), runs, hop.call(o), o.hasOwnProperty(undefined));
            var e1 = "none";
            try { hop.call(null, "x"); } catch (e) { e1 = e.constructor.name + ":" + (e.stack.split("\n")[0]); }
            out.push(e1);
            // At each of the last levels before the limit: the direct call,
            // the call through `call`, and through `call` of `call`.
            var at = [], top = 0;
            function probe() {
                var r = [];
                try { r.push(o.hasOwnProperty("plain")); } catch (e) { r.push(e.name); }
                try { r.push(hop.call(o, "plain")); } catch (e) { r.push(e.name); }
                try { r.push(hop.call.call(hop, o, "plain")); } catch (e) { r.push(e.name); }
                return r.join("/");
            }
            function down(d) {
                top = d;
                try { down(d + 1); } catch (e) { if (top - d < 3) at.push(probe()); throw e; }
            }
            try { down(0); } catch (e) { out.push(e.name, at.join(";")); }
        })();
        console.log(out.join(" | "));
    "#;
    std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(move || {
            let [stack, reg] = both_tiers(src);
            let base = run_budgeted(&stack, None);
            assert_eq!(
                base.0,
                ["22202222022220222202 | 0 | false | false \
                  | TypeError:TypeError: Cannot convert undefined or null to object \
                  | RangeError | true/RangeError/RangeError"],
                "{base:?}"
            );
            assert_eq!(run_budgeted(&reg, None), base);
            let total = 1_000_000
                - run_budgeted(&stack, Some(1_000_000))
                    .2
                    .expect("budget installed");
            for k in (0..=total + 2).step_by(101) {
                assert_eq!(
                    run_budgeted(&stack, Some(k)),
                    run_budgeted(&reg, Some(k)),
                    "budget {k} diverged"
                );
            }
        })
        .unwrap()
        .join()
        .unwrap();
}

/// A copy goes as far as it can and then becomes the call it stands for
/// (`ROp::InlineExit`): after a getter has run, at a closure over the
/// callee's variables, at a block that throws after an effect, and at an
/// argument read by index. The callee's frame takes over the copy's
/// registers and goes on where the copy stopped, so a getter runs once,
/// closures capture cells of their own call, a throw names the callee's
/// frame (then the caller's) and recursion through the frame runs as
/// calls. Both tiers agree, under every op budget too.
#[test]
fn inlined_calls_become_calls_where_the_copy_stops() {
    let src = r#"
        var out = [];
        (function () {
            var log = [];
            function ref(o, k) {
                var a = o.ref;
                if (a !== null && typeof a !== "function") {
                    var e = a, f = "" + k;
                    if (k > 100) throw new Error("big " + k);
                    var g = function (z) { return e + f + z; };
                    g.tag = f;
                    return g;
                }
                return a;
            }
            function rec(n, o) {
                var t = o.p;
                if (n <= 0) return t;
                var f = function () { return n; };
                return rec(n - 1, o) + f();
            }
            function late(o, x) {
                var t = o.v;
                if (t > 0) { log.push("late" + t); throw new Error("late " + x); }
                return x;
            }
            function frames(e) {
                return e.stack.split("\n").slice(1).map(function (l) {
                    return l.trim().split(" ")[1];
                }).join(">");
            }
            var made = [];
            function user(i) {
                var o = { ref: i % 3 ? null : "r" + i }, s = "";
                var r = ref(o, i);
                if (r !== null) { made.push(r); s += r("z") + r.tag; }
                s += "/" + rec(i % 4, { p: i });
                return s + "/" + late({ v: i % 5 - 3 }, i);
            }
            for (var i = 0; i < 12; i++) {
                try { out.push(user(i)); } catch (e) { out.push(e.message + "@" + frames(e)); }
            }
            out.push(made.map(function (g) { return g(1); }).join(","));
            var g = { get ref() { log.push("get"); return "G"; } };
            out.push(ref(g, 3)("y"), log.join(","));
            var bad = { get ref() { log.push("bad"); throw new Error("getter"); } };
            function viaBad(k) { return ref(bad, k); }
            function viaBig(k) { return ref({ ref: "x" }, k); }
            try { viaBad(1); } catch (e) { out.push(e.message + "@" + frames(e)); }
            try { viaBig(200); } catch (e) { out.push(e.message + "@" + frames(e)); }
            (function () {
                "use strict";
                function count(a, b) {
                    var t = a.v;
                    if (t > 0) return arguments.length + ":" + arguments[arguments.length - 1] + ":" + arguments[1];
                    return t;
                }
                for (var i = 0; i < 6; i++) out.push(count({ v: i % 3 - 1 }, i, "x", i * 2), count({ v: i - 2 }));
            })();
        })();
        console.log(out.join(" "));
    "#;
    assert!(
        reg_ops(src)
            .iter()
            .filter(|op| matches!(op, chidori_js::reg::ROp::InlineExit { .. }))
            .count()
            >= 4,
        "too few exits"
    );
    let [stack, reg] = both_tiers(src);
    let base = run_budgeted(&stack, None);
    assert_eq!(
        base.0,
        ["r00z0/0/0 /2/1 /5/2 r33z3/9/3 late 4@late>user /6/5 r66z6/9/6 /13/7 /8/8 late 9@late>user /13/10 /17/11 r001,r331,r661,r991 G3y late1,late1,get getter@get>ref>viaBad big 200@ref>viaBig -1 -2 0 -1 4:4:2 0 -1 1:[object Object]:undefined 0 1:[object Object]:undefined 4:10:5 1:[object Object]:undefined"],
        "{base:?}"
    );
    assert_eq!(run_budgeted(&reg, None), base);
    let total = 1_000_000
        - run_budgeted(&stack, Some(1_000_000))
            .2
            .expect("budget installed");
    for k in (0..=total + 2).step_by(13).chain(total - 3..=total + 2) {
        assert_eq!(
            run_budgeted(&stack, Some(k)),
            run_budgeted(&reg, Some(k)),
            "budget {k} diverged"
        );
    }
}

/// Recursion whose every level leaves its copy for a real call reaches the
/// call-depth limit at the depth it does on the stack tier, and the copy's
/// state stays exact when a level returns into a copy that was itself left
/// from: a deep chain through exits unwinds to the same values.
#[test]
fn inlined_call_exits_count_toward_the_depth_limit() {
    let src = r#"
        var out = [];
        (function () {
            var depth = 0, o = { p: 1 };
            function deep(n) {
                var t = o.p;
                depth = n;
                if (n < 0) return t;
                var f = function () { return n; };
                return deep(n + 1) + f();
            }
            function sum(n) {
                var t = o.p;
                if (n <= 0) return t;
                var f = function () { return n; };
                return sum(n - 1) + f();
            }
            function go(k) { return deep(k); }
            function add(k) { return sum(k); }
            try { go(0); } catch (e) { out.push(e instanceof RangeError, depth); }
            out.push(add(300));
        })();
        console.log(out.join(" "));
    "#;
    let src = src.to_string();
    let got = std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(move || {
            let [stack, reg] = both_tiers(&src);
            (run_budgeted(&stack, None), run_budgeted(&reg, None))
        })
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(got.0, got.1);
    assert!(got.0 .0[0].starts_with("true "), "{got:?}");
    assert!(got.0 .0[0].ends_with(" 45151"), "{got:?}");
}

/// An async function whose calls are expanded in place, with exits, keeps
/// its state across awaits, and when it is suspended at a host effect and
/// imaged, the restored program finishes as the uninterrupted one does.
#[test]
fn inlined_call_exits_across_suspension_and_images() {
    use chidori_js::replay::{DriveOutcome, ReplayRuntime};
    use serde_json::{json, Value as Json};
    const BUNDLE: &str = r#"
        var made = [];
        function ref(o, k) {
            var a = o.ref;
            if (a !== null && typeof a !== "function") {
                var e = a, f = "" + k;
                var g = function (z) { return e + f + z; };
                return g;
            }
            return a;
        }
        async function main() {
            var s = "";
            for (var i = 0; i < 4; i++) {
                var r = ref({ ref: i % 2 ? null : "r" + i }, i);
                if (r !== null) made.push(r);
                var v = await fetchValue("k" + i);
                s += v + (r === null ? "-" : r(v)) + ";";
            }
            report(s + made.map(function (g) { return g("!"); }).join(","));
        }
        main();
    "#;
    let effects = ["fetchValue", "report"];
    let finish = |mut rt: ReplayRuntime, mut op: u64, first: u64| -> Vec<Json> {
        let mut reported = Vec::new();
        let mut value = first;
        loop {
            let mut handler = |name: &str, args: &Json| -> Option<Result<Json, String>> {
                match name {
                    "report" => {
                        reported.push(args[0].clone());
                        Some(Ok(json!(null)))
                    }
                    _ => None,
                }
            };
            match rt
                .provide_and_drive(op, Ok(json!(value)), &mut handler)
                .unwrap()
            {
                DriveOutcome::Suspended { op_id, .. } => op = op_id,
                DriveOutcome::Completed => break,
            }
            value += 1;
        }
        reported
    };
    let start = || {
        let mut rt = ReplayRuntime::record(BUNDLE, &effects);
        rt.enable_imaging();
        let mut handler = |name: &str, _: &Json| -> Option<Result<Json, String>> {
            (name != "fetchValue").then_some(Ok(json!(null)))
        };
        match rt.drive(&mut handler).unwrap() {
            DriveOutcome::Suspended { op_id, .. } => (rt, op_id),
            DriveOutcome::Completed => panic!("completed without suspending"),
        }
    };
    let (rt, op) = start();
    let straight = finish(rt, op, 10);
    assert_eq!(straight, vec![json!("10r0010;11-;12r2212;13-;r00!,r22!")]);
    let (rt, op) = start();
    let journal = rt.journal_bytes();
    let image = rt.to_image().expect("imageable at a host suspension");
    drop(rt);
    let rt = ReplayRuntime::from_image(&image, BUNDLE, &journal, &effects).expect("restores");
    assert_eq!(finish(rt, op, 10), straight);
}

/// Runs `src` on both tiers, checks the console lines against `want`, and
/// checks that every op budget up to the program's total leaves both tiers
/// with the same output, error and remaining budget.
fn tiers_match_under_every_budget(src: &str, want: &[&str]) {
    let [stack, reg] = both_tiers(src);
    let out = run_budgeted(&stack, None);
    assert_eq!(out, run_budgeted(&reg, None));
    assert_eq!(out.0, want, "{out:?}");
    let total = 1_000_000
        - run_budgeted(&stack, Some(1_000_000))
            .2
            .expect("budget installed");
    for k in 0..=total + 2 {
        assert_eq!(
            run_budgeted(&stack, Some(k)),
            run_budgeted(&reg, Some(k)),
            "budget {k} diverged"
        );
    }
}

/// Functions called back from natives (array callbacks, sort comparators,
/// `call`/`apply`, getters) enter a pooled frame directly: throws, stack
/// text, mutation of the array being walked, recursion, `arguments`,
/// `this`, generators, async functions, class constructors, bound
/// functions and proxies behave as through the general entry.
#[test]
fn native_callbacks_enter_lean_frames() {
    let src = r#"
        var out = [];
        function boom(x) { if (x === 3) throw new Error("bad " + x); return x * 2; }
        try { [1, 2, 3, 4].map(boom); } catch (e) { out.push(e.message, String(e.stack).indexOf("boom") >= 0); }
        try { [5, 3, 1].sort(function cmp(a, b) { if (a === 1 || b === 1) throw new TypeError("cmp"); return a - b; }); }
        catch (e) { out.push(e.name + ":" + e.message, String(e.stack).indexOf("cmp") >= 0); }
        var a = [1, 2, 3];
        a.forEach(function (x, i, arr) { if (i === 0) { arr.push(9); arr[2] = 7; } out.push(x); });
        out.push(a.join("/"));
        var b = [1, 2, 3, 4];
        out.push(b.filter(function (x, i, arr) { arr.pop(); return x % 2; }).join("/"));
        function fact(n) { return n <= 1 ? 1 : [n].map(function (k) { return k * fact(k - 1); })[0]; }
        out.push(fact(10));
        var nested = [[3, 1], [2, 0]].map(function (r) { return r.slice().sort(function (p, q) { return p - q; }).join(""); });
        out.push(nested.join("|"));
        out.push([1, 2, 3].reduce(function (acc, x) { return acc + x; }, 10));
        function withArgs() { return arguments.length + ":" + arguments[0]; }
        out.push([7].map(withArgs).join(""));
        out.push([1, 2].map(function (x) { "use strict"; return typeof this; }, undefined).join(","));
        out.push([1].map(function () { return this.k; }, { k: "kk" })[0]);
        out.push(Math.max.apply(null, [4, 8, 2]), (function (p, q) { return p + q + this.z; }).call({ z: 1 }, 2, 3));
        out.push((function (p) { return p + this; }).apply("s", ["t"]));
        var o = { get g() { return [1, 2].map(function (x) { return x + 1; }).join(""); } };
        out.push(o.g);
        var gen = function* () { yield 1; };
        out.push([gen].map(function (g) { return g().next().value; })[0]);
        class K { constructor() {} }
        try { [1].map(K); } catch (e) { out.push(e instanceof TypeError); }
        var asyncCb = async function (x) { return x; };
        out.push([1].map(asyncCb)[0] instanceof Promise);
        var bound = function (x, y) { return this.b + x + y; }.bind({ b: 1 }, 2);
        out.push([3].map(bound)[0]);
        var cnt = 0;
        try { [1, 2, 3].forEach(function (x) { cnt++; if (x === 2) throw x; }); } catch (e) { out.push("thrown " + e + " " + cnt); }
        out.push([3, 1, 2].sort(function (x, y) { return y - x; }).join(""));
        out.push(["b", "a", "c"].sort(function (x, y) { return x < y ? -1 : x > y ? 1 : 0; }).join(""));
        var p = new Proxy(function (x) { return x + 100; }, {});
        out.push([1].map(p)[0]);
        var ph = new Proxy(function (x) { return x; }, { apply: function (t, th, args) { return "ap" + args[0]; } });
        out.push([5].map(ph)[0]);
        console.log(out.join(" "));
    "#;
    tiers_match_under_every_budget(
        src,
        &[
            "bad 3 true TypeError:cmp true 1 2 7 1/2/7/9 1 3628800 13|02 16 3:7 \
           undefined,undefined kk 8 6 ts 23 1 true true 6 thrown 2 2 321 abc 101 ap5",
        ],
    );
}

/// A throw out of a callback records the same stack text, and recursion
/// through callbacks reaches the call-depth limit at the same depth.
#[test]
fn native_callback_stack_text_and_depth_limit() {
    let src = r#"
        function inner(x) { if (x > 1) throw new Error("deep " + x); return x; }
        function cb(x) { return inner(x); }
        function outer() { return [1, 2].map(cb); }
        try { outer(); } catch (e) { console.log(e.stack); }
        try { [3, 1].sort(function cmpf(a, b) { return inner(a + b); }); } catch (e) { console.log(e.stack); }
        try { (function viaCall() { return cb.call(null, 5); })(); } catch (e) { console.log(e.stack); }
    "#;
    tiers_match_under_every_budget(
        src,
        &[
            "Error: deep 2\n    at inner (2:46)\n    at cb (3:33)\n    at outer (4:35)",
            "Error: deep 4\n    at inner (2:46)\n    at cmpf (6:56)",
            "Error: deep 5\n    at inner (2:46)\n    at cb (3:33)\n    at viaCall (7:44)",
        ],
    );
    let src = r#"
        var d = 0, m = 0;
        function down(n) { d = n; return [n].map(function (k) { return down(k + 1); }); }
        try { down(0); } catch (e) { m = d; }
        var d2 = 0;
        function cmpdown(n) { d2 = n; return [n, n + 1].sort(function (a, b) { cmpdown(n + 1); return a - b; }); }
        try { cmpdown(0); } catch (e) {}
        var d3 = 0;
        function calldown(n) { d3 = n; return calldown.call(null, n + 1); }
        try { calldown(0); } catch (e) {}
        console.log(m, d2, d3);
    "#
    .to_string();
    let got = std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(move || {
            let [stack, reg] = both_tiers(&src);
            (run_budgeted(&stack, None), run_budgeted(&reg, None))
        })
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(got.0, got.1);
    assert_eq!(got.0 .0, ["666 666 999"]);
}

/// `typeof x === "<name>"` in a branch is decided by the value's kind: every
/// kind of value, callable and revoked proxies, classes, bound functions,
/// holes and `typeof` names built at run time (concatenated, sliced, with
/// the same bytes in a different string) answer as the materialized
/// `typeof` does.
#[test]
fn typeof_branch_by_value_kind() {
    let src = r#"
        var names = ["undefined", "object", "boolean", "number", "string", "symbol", "function", "bigint"];
        var vals = [undefined, null, true, 0, -0, NaN, 1.5, "", "s", "\u00e9\u{1F600}", Symbol("y"), 10n,
            {}, [], [1, , 3][1], function () {}, class {}, (function () {}).bind(null), Math.max,
            new Proxy({}, {}), new Proxy(function () {}, {}), Proxy.revocable(function () {}, {}).proxy,
            Object.create(null), new Date(0), /r/, new String("x"), Object(1n), (function () { return arguments; })()];
        var out = [];
        for (var i = 0; i < vals.length; i++) {
            var v = vals[i], s = "";
            if (typeof v === "undefined") s += "u";
            if (typeof v === "object") s += "o";
            if (typeof v === "boolean") s += "b";
            if (typeof v === "number") s += "n";
            if (typeof v !== "string") {} else s += "s";
            if (typeof v === "symbol") s += "y";
            if (typeof v == "function") s += "f";
            if (typeof v !== "bigint") {} else s += "g";
            var dyn = "";
            for (var j = 0; j < names.length; j++) {
                var nm = names[j].slice(0, 2) + names[j].slice(2);
                if (typeof v === nm) dyn += j;
            }
            out.push(s + dyn + (typeof v === typeof v ? "" : "!"));
        }
        var held = { k: 1 };
        delete held.k;
        out.push(typeof held.k === "undefined", typeof missingGlobal === "undefined", typeof "str" + "" === "string");
        console.log(out.join(" "));
    "#;
    tiers_match_under_every_budget(
        src,
        &["u0 o1 b2 n3 n3 n3 n3 s4 s4 s4 y5 g7 o1 o1 u0 f6 f6 f6 f6 o1 f6 f6 o1 o1 o1 o1 o1 o1 true true true"],
    );
}

/// `Object.keys` of an ordinary object reads its shape's key list: objects
/// whose keys change (added, deleted, re-added, integer-like, symbols,
/// non-enumerable), getters, proxies, arrays, primitives and dictionary
/// objects list the same keys; `Object.is`, `Array.isArray` and `String`
/// answer as before.
#[test]
fn object_keys_and_small_natives() {
    let src = r#"
        var out = [];
        function k(o) { return Object.keys(o).join(","); }
        function Pt(x, y) { this.x = x; this.y = y; }
        var a = new Pt(1, 2), b = new Pt(3, 4);
        out.push(k(a), k(b));
        b.z = 5; out.push(k(a), k(b));
        delete a.x; out.push(k(a), k(new Pt(0, 0)));
        var r = { b: 1, a: 2 }; out.push(k(r));
        delete r.b; r.b = 3; out.push(k(r));
        var n = { x: 1, 2: "two", 1: "one" }; out.push(k(n));
        var n2 = { x: 1 }; n2[0] = 0; out.push(k(n2));
        var s = { p: 1 }; s[Symbol("q")] = 2; s.t = 3; out.push(k(s));
        var ne = { u: 1, v: 2 }; Object.defineProperty(ne, "h", { value: 3, enumerable: false }); out.push(k(ne));
        Object.defineProperty(ne, "u", { enumerable: false }); out.push(k(ne));
        var g = { get gg() { return 1; }, w: 2 }; out.push(k(g));
        var px = new Proxy({ m: 1, n: 2 }, { ownKeys: function () { return ["n", "m", "zz"]; } }); out.push(k(px));
        var px2 = new Proxy({ m: 1 }, {}); out.push(k(px2));
        out.push(k([1, , 3]), k("ab"), k(5), k(function () {}));
        try { Object.keys(null); } catch (e) { out.push(e instanceof TypeError); }
        try { Object.keys(); } catch (e) { out.push(e instanceof TypeError); }
        var frozen = Object.freeze({ f1: 1, f2: 2 }); out.push(k(frozen));
        var proto = Object.create({ inh: 1 }); proto.own = 2; out.push(k(proto));
        var arr1 = Object.keys({ q: 1 }); arr1.push("x"); out.push(arr1.join(","), k({ q: 1 }));
        var many = {}; for (var i = 0; i < 40; i++) many["k" + i] = i; out.push(Object.keys(many).length);
        for (var i = 0; i < 30; i++) delete many["k" + i]; out.push(k(many));
        var cls = new (class { constructor() { this.c1 = 1; } m() {} })(); out.push(k(cls));
        out.push(k(Object.create(null)));
        var e = new Error("m"); out.push(k(e));
        out.push(Object.is(NaN, NaN), Object.is(0, -0), Object.is(-0, -0), Object.is("a", "a"), Object.is(a, a), Object.is(a, b), Object.is(), Object.is(undefined), Object.is(null, undefined), Object.is(1n, 1n));
        out.push(Array.isArray([]), Array.isArray(), Array.isArray({}), Array.isArray(new Proxy([], {})), Array.isArray("x"));
        var rv = Proxy.revocable([], {}); rv.revoke();
        try { Array.isArray(rv.proxy); } catch (e) { out.push(e instanceof TypeError); }
        out.push(String(), String(1), String(Symbol("d")), String({ toString: function () { return "ts"; } }), String(null));
        var seen = [];
        for (var i = 0; i < 6; i++) { var o = { a: 1, b: 2 }; if (i === 2) o.c = 3; if (i === 3) delete o.a; if (i === 4) o[5] = 1; if (i === 5) Object.defineProperty(o, "b", { enumerable: false }); seen.push(k(o)); }
        out.push(seen.join(";"));
        console.log(out.join(" | "));
    "#;
    tiers_match_under_every_budget(
        src,
        &[concat!(
            "x,y | x,y | x,y | x,y,z | y | x,y | b,a | a,b | 1,2,x | 0,x | p,t",
            " | u,v | v | gg,w | n,m | m | 0,2 | 0,1 |  |  | true | true | f1,f2",
            " | own | q,x | q | 40 | k30,k31,k32,k33,k34,k35,k36,k37,k38,k39 | c1",
            " |  |  | true | false | true | true | true | false | true | true",
            " | false | true | true | false | false | true | false | true |  | 1",
            " | Symbol(d) | ts | null | a,b;a,b;a,b,c;b;5,a,b;a",
        )],
    );
}

/// `push` appends in place only where nothing on the prototype chain can
/// see the new index: setters and index keys on `Array.prototype` or
/// `Object.prototype`, an exotic prototype, frozen or non-extensible
/// arrays, holes, several arguments and proxies behave as the generic
/// path does. `toUpperCase`/`toLowerCase` of ASCII strings (already in
/// case, mixed, long, empty, built by concatenation) match the general
/// mapping, as do non-ASCII strings and non-string receivers.
#[test]
fn array_push_and_ascii_case() {
    let src = r#"
        var out = [];
        var a = [];
        for (var i = 0; i < 20; i++) a.push(i);
        out.push(a.length, a.push(), a.push(1, 2, 3), a.slice(-4).join(","));
        var h = [1, , 3]; h.push(4); out.push(h.length, 1 in h, h.join("/"));
        var seen = [];
        Object.defineProperty(Array.prototype, "3", { set: function (v) { seen.push("set " + v); }, configurable: true });
        var b = [0, 1, 2]; b.push(9); out.push(b.length, b.hasOwnProperty(3), seen.join(";"));
        delete Array.prototype[3];
        var c = [0, 1, 2]; c.push(9); out.push(c.length, c[3]);
        Object.prototype[1] = "proto";
        var d = [7]; d.push(8); out.push(d.join(","), d.hasOwnProperty(1));
        Object.defineProperty(Object.prototype, "2", { get: function () { return "g"; }, set: function (v) { seen.push("oset " + v); }, configurable: true });
        var e = [7, 8]; e.push(5); out.push(e.length, e.hasOwnProperty(2), seen.join(";"));
        delete Object.prototype[1]; delete Object.prototype[2];
        var f = Object.freeze([1]);
        try { f.push(2); } catch (err) { out.push(err instanceof TypeError, f.length); }
        var g = Object.preventExtensions([1]);
        try { g.push(2); } catch (err) { out.push(err instanceof TypeError, g.length); }
        var pr = new Proxy([], { set: function (t, k, v) { seen.push("p" + String(k)); t[k] = v; return true; } });
        pr.push("x"); out.push(pr.length, seen.slice(-2).join(";"));
        var sub = Object.create(new Proxy([], {})); out.push(Array.prototype.push.call(sub, 1));
        var ol = { length: 2 }; Array.prototype.push.call(ol, "q"); out.push(ol.length, ol[2]);
        var fp = []; Object.setPrototypeOf(fp, new Proxy(Array.prototype, { set: function (t, k, v, r) { seen.push("ps" + String(k)); return Reflect.set(t, k, v, r); } }));
        fp.push(4); out.push(fp.length, seen[seen.length - 1]);
        var lenw = [1, 2]; Object.defineProperty(lenw, "length", { writable: false });
        try { lenw.push(3); } catch (err) { out.push(err instanceof TypeError, lenw.length); }
        var strs = ["abc", "ABC", "aBc-Z9", "", "already upper TEXT", "x".repeat(70) + "Y", "\u00e9t\u00e9", "stra\u00dfe", "\u0130I", "a" + "B"];
        var cs = [];
        for (var j = 0; j < strs.length; j++) cs.push(strs[j].toUpperCase() + "|" + strs[j].toLowerCase());
        out.push(cs.join(" "));
        out.push(String.prototype.toUpperCase.call(12), String.prototype.toLowerCase.call(true), new String("Ab").toUpperCase());
        try { String.prototype.toUpperCase.call(null); } catch (err) { out.push(err instanceof TypeError); }
        var lo = "keep"; out.push(lo.toLowerCase() === lo, lo.toUpperCase().length);
        console.log(out.join(" "));
    "#;
    tiers_match_under_every_budget(
        src,
        &[concat!(
            "20 20 23 19,1,2,3 4 false 1//3/4 4 false set 9 4 9 7,8 true 3 false set 9;oset 5",
            " true 1 true 1 1 p0;plength 1 3 q 1 ps0 true 2 ABC|abc ABC|abc ABC-Z9|abc-z9 |",
            " ALREADY UPPER TEXT|already upper text",
            " XXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXY",
            "|xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxy",
            " \u{c9}T\u{c9}|\u{e9}t\u{e9} STRASSE|stra\u{df}e \u{130}I|i\u{307}i AB|ab",
            " 12 true AB true true 4",
        )],
    );
}

/// Register-tier named reads answered from a site's polymorphic entries
/// (`ic::first_entry_into`), which store the value straight into the
/// destination register: further receiver shapes (past the hint-table
/// threshold), methods one level up, recorded absences, array `length`, and
/// a read whose destination is its own receiver register — with every
/// change that must turn a cached answer into a miss.
#[test]
fn polymorphic_reads_store_into_destination() {
    let src = r#"
        var out = [];
        function mk(i) {
            var o = {};
            for (var j = 0; j < i; j++) o["f" + j] = j;
            o.v = i;
            return o;
        }
        var objs = [];
        for (var i = 0; i < 9; i++) objs.push(mk(i));
        function readV(o) { return o.v; }
        var sum = 0;
        for (var r = 0; r < 40; r++) for (var i = 0; i < objs.length; i++) sum += readV(objs[i]);
        out.push(sum);
        // A getter replaces one shape's data property: never a plain value.
        Object.defineProperty(objs[4], "v", { get: function () { return 100; } });
        sum = 0;
        for (var i = 0; i < objs.length; i++) sum += readV(objs[i]);
        out.push(sum);
        // Methods one level up, then the prototype's method replaced.
        function A(x) { this.x = x; } A.prototype.m = function () { return this.x; };
        function B(x) { this.x = x; this.y = 1; } B.prototype.m = function () { return -this.x; };
        var ms = [];
        for (var r = 0; r < 30; r++) { ms.push(new A(r).m(), new B(r).m()); }
        out.push(ms.slice(-2).join(","));
        A.prototype.m = function () { return "re" + this.x; };
        out.push(new A(5).m(), new B(5).m());
        // An absent key, then added to Object.prototype, then shadowed.
        function readQ(o) { return o.q; }
        var qs = [];
        for (var r = 0; r < 30; r++) qs.push(readQ({ a: r }));
        Object.prototype.q = "proto";
        qs.push(readQ({ a: 1 }));
        var sh = { a: 1 }; Object.setPrototypeOf(sh, { q: "mid" });
        qs.push(readQ(sh));
        delete Object.prototype.q;
        qs.push(readQ({ a: 2 }));
        out.push(qs.slice(-4).join(","));
        // Array length, then an array with a reified own property.
        function len(a) { return a.length; }
        var ls = 0;
        for (var r = 0; r < 30; r++) ls += len([1, 2, r]);
        var ar = [1, 2]; ar.extra = 1; ls += len(ar);
        out.push(ls, len("abcd"), len({ length: 7 }));
        // Linked-list walk: the read's destination is its receiver's register.
        function Node(n, next) { this.n = n; this.next = next; }
        function Leaf(n) { this.n = n; this.next = null; this.leaf = true; }
        var list = new Leaf(0);
        for (var i = 1; i < 20; i++) list = i % 3 ? new Node(i, list) : new Leaf2(i, list);
        function Leaf2(n, next) { this.z = 0; this.n = n; this.next = next; }
        var p = list, ns = 0;
        while (p) { ns += p.n; p = p.next; }
        out.push(ns);
        // Frozen and dictionary-mode receivers keep reading the right value.
        var fr = Object.freeze({ v: "frozen" });
        var dict = { v: "dict", w: 1 }; delete dict.w;
        var mixed = [fr, dict, objs[0], objs[1], objs[2], objs[3]];
        var vs = [];
        for (var r = 0; r < 3; r++) for (var i = 0; i < mixed.length; i++) vs.push(readV(mixed[i]));
        out.push(vs.slice(-6).join(","));
        console.log(out.join(" "));
    "#;
    assert_eq!(
        console(src),
        "1440 132 29,-29 re5 -5 ,proto,mid, 92 4 7 190 frozen,dict,0,1,2,3"
    );
}

/// Objects of every property count from 0 to 10 (across any boundary where
/// the storage moves properties between the object's heap slot and a
/// separate buffer), built by literal, by assignment, by constructor and by
/// `defineProperty`, read back the same, enumerate in insertion order, and
/// survive deletes from the end followed by appends.
#[test]
fn property_storage_spill_and_unspill() {
    let src = r#"
        var out = [];
        function build(n, how) {
            var o;
            if (how === 0) { o = {}; for (var i = 0; i < n; i++) o["k" + i] = i * 10; }
            else if (how === 1) { o = {}; for (var i = 0; i < n; i++) Object.defineProperty(o, "k" + i, { value: i * 10, writable: true, enumerable: true, configurable: true }); }
            else { o = new (function () { for (var i = 0; i < n; i++) this["k" + i] = i * 10; })(); }
            return o;
        }
        function sum(o) { var s = 0; for (var k in o) s += o[k]; return s; }
        for (var how = 0; how < 3; how++) {
            for (var n = 0; n <= 10; n++) {
                var o = build(n, how);
                var keys = Object.keys(o).join("");
                out.push(n + ":" + sum(o) + ":" + keys.length);
                // Delete back across the boundary from the end, then grow.
                for (var d = n - 1; d >= 0 && d >= n - 4; d--) delete o["k" + d];
                o.z1 = 1; o.z2 = 2; o.z3 = 3; o.z4 = 4; o.z5 = 5;
                out.push(Object.keys(o).join(","), sum(o));
            }
        }
        var lit = [
            {}, { a: 1 }, { a: 1, b: 2 }, { a: 1, b: 2, c: 3, d: 4, e: 5, f: 6 },
            { a: 1, b: 2, c: 3, d: 4, e: 5, f: 6, g: 7 },
            { a: 1, b: 2, c: 3, d: 4, e: 5, f: 6, g: 7, h: 8, i: 9, j: 10, k: 11 }
        ];
        out.push(lit.map(function (o) { return JSON.stringify(o); }).join("|"));
        var big = lit[4];
        delete big.g; out.push(JSON.stringify(big)); big.g = 70; big.h = 80;
        out.push(JSON.stringify(big), big.a + big.f + big.g + big.h);
        console.log(out.join(" "));
    "#;
    let want = {
        let mut out: Vec<String> = Vec::new();
        for _how in 0..3 {
            for n in 0..=10usize {
                let s: usize = (0..n).map(|i| i * 10).sum();
                let keylen: usize = (0..n).map(|i| format!("k{i}").len()).sum();
                out.push(format!("{n}:{s}:{keylen}"));
                let kept = n.saturating_sub(4);
                let mut keys: Vec<String> = (0..kept).map(|i| format!("k{i}")).collect();
                keys.extend((1..=5).map(|i| format!("z{i}")));
                let s2: usize = (0..kept).map(|i| i * 10).sum::<usize>() + 15;
                out.push(keys.join(","));
                out.push(s2.to_string());
            }
        }
        out.push(
            concat!(
                r#"{}|{"a":1}|{"a":1,"b":2}|{"a":1,"b":2,"c":3,"d":4,"e":5,"f":6}"#,
                r#"|{"a":1,"b":2,"c":3,"d":4,"e":5,"f":6,"g":7}"#,
                r#"|{"a":1,"b":2,"c":3,"d":4,"e":5,"f":6,"g":7,"h":8,"i":9,"j":10,"k":11}"#
            )
            .to_string(),
        );
        out.push(r#"{"a":1,"b":2,"c":3,"d":4,"e":5,"f":6}"#.to_string());
        out.push(r#"{"a":1,"b":2,"c":3,"d":4,"e":5,"f":6,"g":70,"h":80}"#.to_string());
        out.push("157".to_string());
        out.join(" ")
    };
    assert_eq!(console(src), want);
}

/// Small and large objects under the operations that rewrite storage:
/// deletes from the middle (to a dictionary), integer-key spam, accessors,
/// attribute changes, freeze/seal, and inline caches that saw the object at
/// every size.
#[test]
fn property_storage_through_mode_changes() {
    let src = r#"
        var out = [];
        function get3(o) { return o.k3; }
        function set3(o, v) { o.k3 = v; }
        for (var n = 4; n <= 9; n++) {
            var o = {};
            for (var i = 0; i < n; i++) o["k" + i] = "v" + i;
            set3(o, "w" + n); out.push(get3(o));
            delete o.k1;                       // from the middle
            out.push(Object.keys(o).join(""), get3(o));
            o.k1 = "again"; out.push(Object.keys(o).join(""), o.k1);
            var q = {};
            for (var i = 0; i < n; i++) q["k" + i] = i;
            Object.defineProperty(q, "acc", { get: function () { return this.k0 + 100; }, configurable: true, enumerable: true });
            q[0] = "zero"; q[1] = "one";
            out.push(q.acc, q[0], Object.keys(q).join(""));
            Object.defineProperty(q, "k2", { enumerable: false });
            out.push(Object.keys(q).length, q.k2);
            Object.freeze(q);
            q.k0 = 99; q.extra = 1;
            out.push(q.k0, "extra" in q, Object.isFrozen(q));
            var s = Object.seal({ a: 1, b: 2, c: 3, d: 4, e: 5, f: 6, g: 7 });
            s.a = 10; delete s.b; s.h = 8;
            out.push(JSON.stringify(s));
        }
        var many = {};
        for (var i = 0; i < 40; i++) many["p" + i] = i;
        for (var i = 0; i < 38; i++) delete many["p" + i];
        out.push(JSON.stringify(many));
        for (var i = 0; i < 12; i++) many["r" + i] = i;
        out.push(Object.keys(many).length, many.r11, many.p39);
        console.log(out.join(" "));
    "#;
    let mut want: Vec<String> = Vec::new();
    for n in 4..=9 {
        want.push(format!("w{n}"));
        let ks: String = (0..n)
            .filter(|&i| i != 1)
            .map(|i| format!("k{i}"))
            .collect();
        want.push(ks.clone());
        want.push(format!("w{n}"));
        want.push(format!("{ks}k1"));
        want.push("again".into());
        let qk: String = std::iter::once("01".to_string())
            .chain((0..n).map(|i| format!("k{i}")))
            .chain(std::iter::once("acc".to_string()))
            .collect();
        want.push("100".into());
        want.push("zero".into());
        want.push(qk);
        want.push((n + 2).to_string());
        want.push("2".into());
        want.push("0".into());
        want.push("false".into());
        want.push("true".into());
        want.push(r#"{"a":10,"b":2,"c":3,"d":4,"e":5,"f":6,"g":7}"#.into());
    }
    want.push(r#"{"p38":38,"p39":39}"#.into());
    want.push("14".into());
    want.push("11".into());
    want.push("39".into());
    assert_eq!(console(src), want.join(" "));
}

/// The collector traces property values of objects of every size and of
/// dictionary-mode objects: objects reachable only through them survive
/// many collections, while the garbage around them (objects of every size,
/// torn down and their slots and buffers reused) is reclaimed.
#[test]
fn property_storage_survive_collections() {
    let src = r#"
        var keep = [];
        for (var n = 0; n <= 9; n++) {
            var o = {};
            for (var i = 0; i < n; i++) o["k" + i] = { id: n * 100 + i, tag: "t" + i };
            if (n === 8) delete o.k2;           // to a dictionary
            keep.push(o);
        }
        var junk = 0;
        for (var round = 0; round < 30; round++) {
            for (var j = 0; j < 4000; j++) {
                var g = { a: j, b: { c: j } };
                if (j % 3 === 0) { g.c = 1; g.d = 2; g.e = 3; g.f = 4; g.g = { h: j }; }
                if (j % 7 === 0) { delete g.a; }
                junk += g.b.c;
            }
            keep[round % 10]["late" + round] = { id: round };
        }
        var ids = [];
        for (var n = 0; n <= 9; n++) {
            var o = keep[n], s = 0;
            for (var k in o) s += o[k].id;
            ids.push(s);
        }
        console.log(junk, ids.join(","));
    "#;
    let mut ids = Vec::new();
    for n in 0..=9u64 {
        let mut s: u64 = (0..n)
            .filter(|&i| !(n == 8 && i == 2))
            .map(|i| n * 100 + i)
            .sum();
        s += (0..30u64).filter(|r| r % 10 == n).sum::<u64>();
        ids.push(s.to_string());
    }
    let junk: u64 = 30 * (0..4000u64).sum::<u64>();
    assert_eq!(console(src), format!("{junk} {}", ids.join(",")));
}

/// An image holds objects of every storage form — 0 to 9 properties, one
/// grown and shrunk back, a dictionary, accessors, frozen — and the
/// restored program sees them as the uninterrupted one does.
#[test]
fn property_storage_round_trip_through_images() {
    use chidori_js::replay::{DriveOutcome, ReplayRuntime};
    use serde_json::{json, Value as Json};
    const BUNDLE: &str = r#"
        var objs = [];
        for (var n = 0; n <= 9; n++) {
            var o = {};
            for (var i = 0; i < n; i++) o["k" + i] = n * 10 + i;
            objs.push(o);
        }
        var back = { a: 1, b: 2, c: 3, d: 4, e: 5, f: 6, g: 7, h: 8 };
        delete back.h; delete back.g;
        var dict = { a: 1, b: 2, c: 3, d: 4, e: 5, f: 6, g: 7 };
        delete dict.a;
        var acc = { x: 1, y: 2, z: 3, w: 4, v: 5, u: 6 };
        Object.defineProperty(acc, "sum", { get: function () { return this.x + this.u; }, enumerable: true });
        var frozen = Object.freeze({ p: 1, q: { r: 2 }, s: 3, t: 4, u: 5, v: 6, w: 7 });
        async function main() {
            var v = await fetchValue("k");
            back.g = v; dict.h = v; acc.u = v; objs[6].k6 = v; objs[7].k0 = v;
            frozen.p = v;
            report(JSON.stringify([objs, back, dict, acc, frozen]) + " " + acc.sum + " " + frozen.q.r);
        }
        main();
    "#;
    let effects = ["fetchValue", "report"];
    let finish = |mut rt: ReplayRuntime, op: u64| -> Vec<Json> {
        let mut reported = Vec::new();
        let mut handler = |name: &str, args: &Json| -> Option<Result<Json, String>> {
            match name {
                "report" => {
                    reported.push(args[0].clone());
                    Some(Ok(json!(null)))
                }
                _ => None,
            }
        };
        match rt
            .provide_and_drive(op, Ok(json!(50)), &mut handler)
            .unwrap()
        {
            DriveOutcome::Completed => {}
            DriveOutcome::Suspended { .. } => panic!("suspended again"),
        }
        reported
    };
    let start = || {
        let mut rt = ReplayRuntime::record(BUNDLE, &effects);
        rt.enable_imaging();
        let mut handler = |name: &str, _: &Json| -> Option<Result<Json, String>> {
            (name != "fetchValue").then_some(Ok(json!(null)))
        };
        match rt.drive(&mut handler).unwrap() {
            DriveOutcome::Suspended { op_id, .. } => (rt, op_id),
            DriveOutcome::Completed => panic!("completed without suspending"),
        }
    };
    let (rt, op) = start();
    let straight = finish(rt, op);
    let text = straight[0].as_str().expect("a string").to_string();
    assert!(
        text.contains(r#"{"a":1,"b":2,"c":3,"d":4,"e":5,"f":6,"g":50}"#),
        "{text}"
    );
    assert!(
        text.contains(r#"{"b":2,"c":3,"d":4,"e":5,"f":6,"g":7,"h":50}"#),
        "{text}"
    );
    assert!(text.ends_with(" 51 2"), "{text}");
    let (rt, op) = start();
    let journal = rt.journal_bytes();
    let image = rt.to_image().expect("imageable at a host suspension");
    drop(rt);
    let rt = ReplayRuntime::from_image(&image, BUNDLE, &journal, &effects).expect("restores");
    assert_eq!(finish(rt, op), straight);
}

#[test]
fn primitive_receiver_reads_follow_wrapper_prototype_changes() {
    // A property read on a string, number or boolean starts at the wrapper
    // prototype; the cached answer must track that prototype (and the
    // chain behind it) as user code changes it.
    let src = r#"
        var out = [];
        function m(s) { return s.slice; }
        function tf(n) { return n.toFixed; }
        function q(v) { return v.q; }
        function len(s) { return s.length; }
        var orig = String.prototype.slice, ok = 0;
        for (var r = 0; r < 40; r++) if (m("abc") === orig) ok++;
        out.push(ok);
        // Replacing the method: the next read sees the new value.
        String.prototype.slice = function () { return "patched"; };
        out.push(m("abc")());
        // A getter on the prototype: called with the primitive as `this`.
        Object.defineProperty(String.prototype, "slice", {
            get: function () { "use strict"; return "get:" + typeof this + ":" + this; },
            configurable: true
        });
        out.push(m("xy"));
        Object.defineProperty(String.prototype, "slice", {
            value: orig, writable: true, configurable: true
        });
        out.push(m("hello") === orig);
        // Number.prototype gains a getter after cached reads.
        var nf = Number.prototype.toFixed, nok = 0;
        for (var r = 0; r < 40; r++) if (tf(r) === nf) nok++;
        Object.defineProperty(Number.prototype, "toFixed", {
            get: function () { return "num:" + this; }, configurable: true
        });
        out.push(nok, tf(7));
        Object.defineProperty(Number.prototype, "toFixed", {
            value: nf, writable: true, configurable: true
        });
        // An absent key, then provided by Object.prototype, then shadowed on
        // the wrapper prototype, then deleted again.
        var qs = [];
        for (var r = 0; r < 30; r++) qs.push(q(r % 2 ? "s" : r));
        Object.prototype.q = "obj";
        qs.push(q("s"), q(1), q(true));
        Boolean.prototype.q = "bool";
        String.prototype.q = "str";
        qs.push(q("s"), q(1), q(true));
        delete String.prototype.q;
        delete Boolean.prototype.q;
        delete Object.prototype.q;
        qs.push(q("s"), q(1), q(true));
        out.push(qs.slice(-9).join(","));
        // Mixed primitive and object receivers at one site, and `length`.
        var ls = [];
        for (var r = 0; r < 30; r++) ls.push(len(r % 3 ? "abcd" : { length: r }));
        out.push(ls.slice(-3).join(","), len([1, 2, 3]));
        console.log(out.join(" "));
    "#;
    assert_eq!(
        console(src),
        "40 patched get:string:xy true 40 num:7 obj,obj,obj,str,obj,bool,,, 27,4,4 3"
    );
}

#[test]
fn hinted_read_sites_revalidate_copied_entries() {
    // One read site sees many receiver kinds, so it keeps a hint table of
    // entry copies; every later change to a receiver or to a prototype on a
    // cached chain must still be seen through those copies.
    let src = r#"
        function get(o) { return o.v; }
        var protos = [], objs = [];
        for (var i = 0; i < 12; i++) {
            var p = { ["pk" + i]: i };
            if (i % 3 === 0) p.v = "proto" + i;
            protos.push(p);
            var o = Object.create(i % 4 === 1 ? Object.create(p) : p);
            o["own" + i] = i;
            if (i % 3 === 1) o.v = "own" + i;
            objs.push(o);
        }
        function sweep() {
            var r = [];
            for (var k = 0; k < objs.length; k++) r.push(String(get(objs[k])));
            return r.join(",");
        }
        var out = [];
        for (var r = 0; r < 20; r++) sweep();
        out.push(sweep());
        // A prototype gains the key (shadowing absence), and another gets
        // a getter in place of its data property.
        protos[2].v = "late2";
        Object.defineProperty(protos[3], "v", { get: function () { return "getter3"; } });
        out.push(sweep());
        // A receiver loses its own key, another changes prototype, and one
        // more drops to dictionary mode.
        delete objs[4].v;
        Object.setPrototypeOf(objs[5], { v: "swapped5" });
        delete objs[7].own7;
        objs[7].v = "dict7";
        out.push(sweep());
        // A key added to Object.prototype answers every chain that ended
        // without it, and goes again.
        Object.prototype.v = "objproto";
        out.push(sweep());
        delete Object.prototype.v;
        out.push(sweep());
        // Enough distinct shapes to make the site give up caching: answers
        // stay right after it does.
        var mega = 0;
        for (var j = 0; j < 4100; j++) {
            var m = {};
            m["k" + j] = j;
            m.v = j;
            if (get(m) === j) mega++;
        }
        out.push(mega, sweep());
        console.log(out.join("\n"));
    "#;
    let first =
        "proto0,own1,undefined,proto3,own4,undefined,proto6,own7,undefined,proto9,own10,undefined";
    let changed =
        "proto0,own1,late2,getter3,own4,undefined,proto6,own7,undefined,proto9,own10,undefined";
    let moved = "proto0,own1,late2,getter3,undefined,swapped5,proto6,dict7,undefined,proto9,own10,undefined";
    let objp =
        "proto0,own1,late2,getter3,objproto,swapped5,proto6,dict7,objproto,proto9,own10,objproto";
    assert_eq!(
        console(src),
        [first, changed, moved, objp, moved, "4100", moved].join("\n")
    );
}

#[test]
fn reordered_write_entries_keep_their_checks() {
    // One property-adding site sees several receiver kinds, in runs and
    // interleaved, so its write entries trade places; each entry must still
    // only apply to its own shape and prototype, and changes to a chain or
    // to the receiver after caching must still be honoured.
    let src = r#"
        "use strict";
        function put(o, v) { o.x = v; return o; }
        var A = { a: 1 }, B = { b: 1 }, C = { c: 1 };
        function make(p, k) { var o = Object.create(p); o["k" + k] = k; return o; }
        var out = [], n = 0;
        for (var r = 0; r < 30; r++) {
            var p = r < 10 ? A : r < 20 ? B : [A, B, C][r % 3];
            var o = put(make(p, r % 4), r);
            if (o.x === r && Object.keys(o).length === 2) n++;
        }
        out.push(n);
        // A setter appears on one prototype: writes through it call it.
        var seen = [];
        Object.defineProperty(B, "x", {
            set: function (v) { seen.push(v); }, configurable: true
        });
        var ob = put(make(B, 1), 7), oa = put(make(A, 1), 8);
        out.push(seen.join(","), Object.keys(ob).length, oa.x);
        // A read-only data property on another prototype: strict TypeError.
        Object.defineProperty(C, "x", { value: "ro", writable: false });
        try { put(make(C, 2), 9); out.push("no error"); }
        catch (e) { out.push(e instanceof TypeError); }
        // Non-extensible and frozen receivers of a cached shape.
        var ne = Object.preventExtensions(make(A, 3));
        try { put(ne, 1); out.push("added"); } catch (e) { out.push("ne " + (e instanceof TypeError)); }
        var fr = make(A, 0); fr.x = 5; Object.freeze(fr);
        try { put(fr, 6); out.push("wrote"); } catch (e) { out.push("fr " + fr.x); }
        // A proxy prototype sees the write as a [[Set]] trap.
        var trapped = [];
        var px = new Proxy({}, { set: function (t, k, v, r) { trapped.push(k + "=" + v); return true; } });
        put(make(px, 1), 3);
        out.push(trapped.join(","));
        // And the plain receivers still take the cached add.
        var ok = 0;
        for (var r = 0; r < 12; r++) {
            var o2 = put(make(A, r % 4), r);
            if (o2.x === r && o2.hasOwnProperty("x")) ok++;
        }
        out.push(ok);
        console.log(out.join(" "));
    "#;
    assert_eq!(console(src), "30 7 1 8 true ne true fr 5 k1=1,x=3 12");
}

#[test]
fn cached_writes_of_every_value_kind() {
    // A site's cached overwrite and cached add store each kind of value
    // (some clone in place, some out of line) and release what they replace;
    // the objects then read back exactly what was written.
    let src = r#"
        "use strict";
        function Box(v) { this.a = 0; this.b = 0; this.c = v; }
        function set(o, v) { o.a = v; return o; }
        function show(v) {
            if (typeof v === "symbol") return "sym:" + v.description;
            if (typeof v === "bigint") return v + "n";
            if (typeof v === "object" && v !== null) return "obj:" + v.z;
            if (typeof v === "string" && v.length > 20) return "long:" + v.length;
            return String(v);
        }
        var heap = "h".repeat(40);
        var vals = [1, 2.5, true, null, undefined, "s", heap, Symbol.for("k"), 10n, {z: 1}, heap + "!"];
        var out;
        for (var r = 0; r < 3; r++) {
            out = [];
            for (var i = 0; i < vals.length; i++) {
                var o = new Box(vals[i]);
                set(o, vals[(i + 1) % vals.length]);
                set(o, vals[(i + 2) % vals.length]);
                out.push(show(o.a) + "|" + show(o.c));
            }
        }
        heap = null; vals = null;
        console.log(out.join(","));
    "#;
    assert_eq!(
        console(src),
        "true|1,null|2.5,undefined|true,s|null,long:40|undefined,sym:k|s,\
         10n|long:40,obj:1|sym:k,long:41|10n,1|obj:1,2.5|long:41"
    );
}

#[test]
fn cached_adds_respect_receiver_state() {
    // A constructor's cached adds, then receivers of the same shape that can
    // no longer take the add, and a prototype that later gains a setter or a
    // read-only property.
    let src = r#"
        function P() { this.a = 1; this.b = 2; this.c = 3; }
        var out = [];
        for (var i = 0; i < 5; i++) new P();
        // Sloppy writes to non-extensible / sealed / frozen receivers of the
        // cached shape fail silently.
        function addD(o) { o.d = "x" + "y".repeat(3); return o; }
        for (var i = 0; i < 4; i++) addD(new P());
        var ne = Object.preventExtensions(new P());
        addD(ne);
        out.push("d" in ne);
        var fr = Object.freeze(new P());
        addD(fr);
        out.push("d" in fr);
        // In strict code they throw.
        function addS(o) { "use strict"; o.d = 1; }
        for (var i = 0; i < 4; i++) addS(new P());
        try { addS(Object.seal(new P())); out.push("no"); } catch (e) { out.push(e.constructor.name); }
        // A setter appearing on the prototype is called by the cached add.
        var calls = 0;
        Object.defineProperty(P.prototype, "d", { set: function (v) { calls++; }, configurable: true });
        var q = addD(new P());
        out.push(calls, q.hasOwnProperty("d"));
        delete P.prototype.d;
        var r = addD(new P());
        out.push(r.d, r.hasOwnProperty("d"));
        // A read-only inherited property blocks the add.
        Object.defineProperty(P.prototype, "d", { value: 7, writable: false, configurable: true });
        var s = addD(new P());
        out.push(s.d, s.hasOwnProperty("d"));
        console.log(out.join(" "));
    "#;
    assert_eq!(
        console(src),
        "false false TypeError 1 false xyyy true 7 false"
    );
}

/// The VM's hashed caches (string-key lookups, keyed adds, the read sites'
/// hint tables) spread entries by each shape's number rather than its
/// address. Hundreds of shapes through one site, computed-key adds and
/// reads over them, and classes that share a shape but not a prototype all
/// still answer by shape identity.
#[test]
fn shape_numbered_caches_answer_by_identity() {
    let src = r#"
        var shapes = [];
        for (var i = 0; i < 300; i++) { var o = {}; o["k" + i] = i; o.x = i; shapes.push(o); }
        var sum = 0;
        for (var r = 0; r < 3; r++) for (var i = 0; i < 300; i++) sum += shapes[i].x;
        var keys = ["a", "b", "c", "d"];
        for (var r = 0; r < 2; r++) for (var i = 0; i < 300; i++) {
            var o = {}; o["k" + (i % 50)] = 1;
            for (var j = 0; j < 4; j++) o[keys[j]] = j + i;
            if (r == 1) sum += o.d;
        }
        var hits = 0;
        for (var i = 0; i < 300; i++) {
            if (shapes[i].hasOwnProperty("k" + i)) hits++;
            if (shapes[i]["k" + ((i + 1) % 300)] !== undefined) hits += 1000;
            if (shapes[i]["k" + i] !== i) hits += 1e6;
        }
        var cls = [];
        for (var c = 0; c < 40; c++) (function (c) {
            function K() { this.v = c; }
            K.prototype.m = function () { return this.v * 2 + c; };
            cls.push(K);
        })(c);
        var t = 0;
        for (var r = 0; r < 3; r++) for (var c = 0; c < 40; c++) t += new cls[c]().m();
        console.log(sum, hits, t);
    "#;
    assert_eq!(console(src), "180300 300 7020");
}

/// A RegExp's stored source and flags are read in place by exec, replace,
/// the copy constructor and the accessors (no copies): each still sees its
/// own regexp's pattern and flags, long sources included, and a flags
/// override in the copy constructor wins over the copied flags.
#[test]
fn regexp_source_and_flags_read_in_place() {
    let src = r#"
        var out = [];
        var long = /(alpha|beta|gamma|delta|epsilon|zeta)-(\d+)-(?:[a-z]+)/g;
        var s = "alpha-1-x beta-22-yy zeta-333-zzz";
        var m, seen = [];
        while ((m = long.exec(s)) !== null) seen.push(m[1] + m[2] + "@" + long.lastIndex);
        out.push(seen.join(","));
        out.push(s.replace(/-(\d+)-/g, function (_, d) { return "<" + d + ">"; }));
        out.push("a.b.c".replace(/\./, "/"));
        var copy = new RegExp(long), over = new RegExp(long, "iy");
        out.push(copy.source === long.source, copy.flags, over.flags, over.global, over.sticky);
        var sticky = /b/y; sticky.lastIndex = 1;
        out.push(sticky.test("abc"), sticky.lastIndex, sticky.test("abc"));
        var d = /(?<n>x+)/d.exec("aaxx");
        out.push(d.indices[0].join("-"), d.groups.n);
        out.push(/a/gimsuy.flags, /x/.source, RegExp.prototype.source, String(RegExp.prototype.global));
        console.log(out.join(" | "));
    "#;
    assert_eq!(
        console(src),
        "alpha1@9,beta22@20,zeta333@33 | alpha<1>x beta<22>yy zeta<333>zzz | a/b.c | true | g | iy | false | true | true | 2 | false | 2-4 | xx | gimsuy | x | (?:) | undefined"
    );
}

/// Property buffers of dead objects are handed to objects made after a
/// collection, many batches' worth of them (`value::SPARE_SLOTS_DEPTH`):
/// objects of every buffer size, built by literal and by adds, read back
/// exactly their own properties, never a dead object's, and closures made
/// meanwhile carry their own names, short (stored inline) and long.
#[test]
fn reused_property_buffers_hold_only_new_properties() {
    let mut e = Engine::new();
    let v = e
        .eval(
            r#"
            function build(round, n) {
                var o = { a: round, b: n };
                for (var i = 0; i < n; i++) o["p" + i] = round * 100 + i;
                return o;
            }
            function churn(round) {
                var keep = [];
                for (var i = 0; i < 6000; i++) {
                    var o = build(round, i % 30);
                    if (i % 97 == 0) keep.push(o);
                }
                return keep;
            }
            var kept1 = churn(1);
            kept1.length
            "#,
        )
        .unwrap();
    assert_eq!(e.vm.to_string_lossy(&v), "62");
    e.vm.release_host_roots();
    e.vm.collect_garbage();
    let v = e
        .eval(
            r#"
            var bad = 0;
            var kept2 = churn(2);
            function check(list, round) {
                for (var j = 0; j < list.length; j++) {
                    var o = list[j], keys = Object.keys(o);
                    if (o.a !== round || keys.length !== o.b + 2) bad++;
                    for (var i = 0; i < o.b; i++) if (o["p" + i] !== round * 100 + i) bad++;
                }
            }
            check(kept1, 1);
            check(kept2, 2);
            var fresh = {};
            var short = function s() {}, longer = function aRatherLongFunctionNameForTheTest() {};
            var anon = [function () {}][0];
            [bad, Object.keys(fresh).length, short.name, longer.name, JSON.stringify(anon.name), longer.length].join(" ")
            "#,
        )
        .unwrap();
    assert_eq!(
        e.vm.to_string_lossy(&v),
        "0 0 s aRatherLongFunctionNameForTheTest \"\" 0"
    );
}

/// The mark step takes objects off its worklist in batches: a heap with
/// long chains (the worklist runs deep), wide fan-out (many objects queued
/// at once), and every kind of object the tracer looks inside — arrays,
/// one-property and many-property objects, dictionary-mode objects, Maps,
/// Sets, closures over cells, bound functions, class instances with
/// private fields, promises and WeakMap entries — survives repeated
/// collections whole, while the garbage made between them goes.
#[test]
fn batched_marking_keeps_every_reachable_object() {
    let mut e = Engine::new();
    let build = r#"
        var root = { chain: null, wide: [], kinds: [] };
        for (var i = 0; i < 20000; i++) root.chain = { next: root.chain, i: i };
        for (var i = 0; i < 3000; i++) {
            var o = { only: { v: i } };
            if (i % 3 == 0) { o.a = [i, { w: i }]; o.b = "s" + i; o.c = i; o.d = null; }
            root.wide.push(o);
        }
        class P { #x; constructor(v) { this.#x = { v: v }; } get x() { return this.#x.v; } }
        var wm = new WeakMap();
        for (var i = 0; i < 500; i++) {
            var dict = { a: 1, b: 2 }; delete dict.a; dict["k" + i] = { v: i };
            var m = new Map([[{ k: i }, { v: i }]]);
            var s = new Set([{ v: i }]);
            var cell = { v: i };
            var clo = (function (c) { return function () { return c.v; }; })(cell);
            var bound = function (x) { return this.v + x; }.bind({ v: i }, 0);
            var key = { key: i };
            wm.set(key, { v: i });
            var pr = Promise.resolve({ v: i });
            root.kinds.push([dict, m, s, clo, bound, new P(i), key, pr]);
        }
        function churn() { var g = []; for (var i = 0; i < 20000; i++) g.push({ g: i }); return g.length; }
        function check() {
            var bad = 0, n = 0;
            for (var c = root.chain; c; c = c.next) { if (c.i !== 19999 - n) bad++; n++; }
            if (n !== 20000) bad++;
            for (var i = 0; i < 3000; i++) {
                var o = root.wide[i];
                if (o.only.v !== i) bad++;
                if (i % 3 == 0 && (o.a[1].w !== i || o.b !== "s" + i || o.c !== i)) bad++;
            }
            for (var i = 0; i < 500; i++) {
                var k = root.kinds[i];
                if (k[0]["k" + i].v !== i || "a" in k[0]) bad++;
                var mk = k[1].keys().next().value;
                if (mk.k !== i || k[1].get(mk).v !== i) bad++;
                if (k[2].values().next().value.v !== i) bad++;
                if (k[3]() !== i || k[4]() !== i || k[5].x !== i) bad++;
                if (wm.get(k[6]).v !== i) bad++;
            }
            return bad;
        }
        churn();
        check()
    "#;
    let v = e.eval(build).unwrap();
    assert_eq!(e.vm.to_string_lossy(&v), "0");
    for _ in 0..3 {
        e.vm.release_host_roots();
        let swept = e.vm.collect_garbage();
        assert!(swept > 0 || e.vm.gc_aborted_count() > 0);
        let v = e
            .eval("churn(); var out = []; root.kinds.forEach(function (k, i) { k[7].then(function (r) { if (r.v !== i) out.push(i); }); }); check()")
            .unwrap();
        assert_eq!(e.vm.to_string_lossy(&v), "0");
    }
    let v = e.eval("out.length").unwrap();
    assert_eq!(e.vm.to_string_lossy(&v), "0");
}

/// Cached property reads, polymorphic reads, cell and upvalue loads and
/// dense element reads copy each kind of value straight into a register
/// that may hold anything (a heap string included) beforehand.
#[test]
fn cached_reads_copy_every_kind_into_any_register() {
    let src = r#"
        var long = "a string long enough to live on the heap " + [1, 2, 3].join("-");
        var kinds = [{}, 1.5, true, null, undefined, "s", long, Symbol("y"), 10n];
        function show(v) {
            return typeof v === "symbol" ? v.description : typeof v === "object" && v !== null ? "obj" : String(v);
        }
        var out = [];
        // Monomorphic site, the register first holding a heap string.
        function mono(o) { var r = long + "!"; r = o.p; return r; }
        // A polymorphic site: the receivers have different shapes.
        function poly(o) { var r = long + "?"; r = o.p; return r; }
        var shapes = [function (v) { return { p: v }; },
                      function (v) { return { q: 0, p: v }; },
                      function (v) { return { q: 0, z: 1, p: v }; }];
        for (var round = 0; round < 3; round++) {
            for (var i = 0; i < kinds.length; i++) {
                var o = { p: kinds[i] };
                out.push(show(mono(o)));
                out.push(show(poly(shapes[(i + round) % 3](kinds[i]))));
            }
        }
        // A read the polymorphic entries answer from the prototype chain,
        // absent everywhere: undefined.
        function absent(o) { var r = long; r = o.nope; return r; }
        out.push(show(absent(Object.create(null))), show(absent({ a: 1 })));
        // Cells and upvalues.
        function cells() {
            var res = [];
            for (var i = 0; i < kinds.length; i++) {
                let c = kinds[i];
                var f = function () { var r = long; r = c; return r; };
                res.push(show(f()), show(c));
            }
            return res.join(",");
        }
        out.push(cells());
        // Dense element reads.
        var arr = kinds.slice();
        var el = [];
        for (var i = 0; i < arr.length; i++) { var r = long; r = arr[i]; el.push(show(r)); }
        out.push(el.join(","));
        // The heap string keeps its value after every overwrite above.
        out.push(long.length);
        out.join("|")
    "#;
    let row = "obj|obj|1.5|1.5|true|true|null|null|undefined|undefined|s|s|a string long enough to live on the heap 1-2-3|a string long enough to live on the heap 1-2-3|y|y|10|10";
    let mut want = [row; 3].join("|");
    want.push_str("|undefined|undefined|");
    let cells = [
        "obj",
        "1.5",
        "true",
        "null",
        "undefined",
        "s",
        "a string long enough to live on the heap 1-2-3",
        "y",
        "10",
    ];
    want.push_str(
        &cells
            .iter()
            .flat_map(|c| [*c, *c])
            .collect::<Vec<_>>()
            .join(","),
    );
    want.push('|');
    want.push_str(&cells.join(","));
    want.push_str("|46");
    assert_eq!(run(src), want);
}

/// Writes to captured bindings from inside closures: `var` and `let`
/// upvalues, values that own a reference count (heap strings) replacing one
/// another, and the TDZ check of a `let` written before its declaration ran
/// (a ReferenceError the closure's caller can catch, leaving the binding
/// uninitialised until the declaration).
#[test]
fn upvalue_writes_in_the_register_loop() {
    let src = r#"
        var out = [];
        function mk() {
            let n = 0;
            let s = "a string long enough to live on the heap:";
            function inc() { n = n + 1; s = s + n; return n; }
            return [inc, function () { return n + "/" + s; }];
        }
        var p = mk();
        for (var i = 0; i < 5; i++) p[0]();
        out.push(p[1]());
        function tdz() {
            function w(x) { v = x; }
            var caught = "none";
            try { w(1); } catch (e) { caught = e instanceof ReferenceError; }
            let v = 0;
            w(7);
            return caught + ":" + v;
        }
        out.push(tdz(), tdz());
        function counter() { var c = 0; return function () { c += 2; return c; }; }
        var f = counter();
        f(); f();
        out.push(f());
        function shared() {
            var x = "first";
            var set = function (v) { x = v; };
            var get = function () { return x; };
            set({ k: 1 }); var a = typeof get();
            set(null); var b = get();
            set("s" + 1); return a + "," + b + "," + get();
        }
        out.push(shared());
        out.join("|")
    "#;
    assert_eq!(
        run(src),
        "5/a string long enough to live on the heap:12345|true:7|true:7|6|object,null,s1"
    );
}

// ---------------------------------------------------------------------------
// Lazily made function `prototype` objects: an ordinary function's prototype
// object is only made when something can observe it. Every way of observing
// it must see exactly what an eager engine shows.
// ---------------------------------------------------------------------------

/// Runs `body` (which calls `check(name, cond)`) and returns "ok" or the
/// names of the failed checks.
fn lazy_proto_checks(body: &str) -> String {
    let src = format!(
        r#"
        var failed = [];
        function check(name, cond) {{ if (cond !== true) failed.push(name); }}
        function isFreshProto(F, p) {{
            return typeof p === "object" && p !== null
                && Object.getPrototypeOf(p) === Object.prototype
                && Object.isExtensible(p)
                && JSON.stringify(Object.getOwnPropertyNames(p)) === '["constructor"]'
                && p.constructor === F
                && JSON.stringify(Object.getOwnPropertyDescriptor(p, "constructor"))
                    === JSON.stringify({{ value: undefined, writable: true, enumerable: false, configurable: true }})
                        .replace('"value":undefined,', '')
                        .replace('{{"writable"', '{{"writable"');
        }}
        {body}
        failed.length ? "FAILED: " + failed.join(",") : "ok"
    "#
    );
    run(&src)
}

#[test]
fn lazy_prototype_get_paths() {
    let out = lazy_proto_checks(
        r#"
        function mk() { return function F() {}; }
        // [[Get]]: stable identity, constructor back-link, fresh object.
        var A = mk();
        var p1 = A.prototype, p2 = A.prototype;
        check("identity", p1 === p2);
        check("ctor", p1.constructor === A);
        check("fresh-proto", Object.getPrototypeOf(p1) === Object.prototype);
        check("own-names", JSON.stringify(Object.getOwnPropertyNames(p1)) === '["constructor"]');
        var cd = Object.getOwnPropertyDescriptor(p1, "constructor");
        check("ctor-attrs", cd.value === A && cd.writable && !cd.enumerable && cd.configurable);
        check("distinct", mk().prototype !== mk().prototype);
        check("tostring", String(mk().prototype) === "[object Object]");
        // Reflect.get, with and without a receiver.
        var B = mk();
        check("reflect-get", Reflect.get(B, "prototype").constructor === B);
        var C = mk();
        check("reflect-get-recv", Reflect.get(C, "prototype", {}) === C.prototype);
        // Inherited read: the function as a prototype-chain level.
        var D = mk();
        var o = Object.create(D);
        check("inherited", o.prototype === D.prototype && o.prototype.constructor === D);
        var D2 = mk();
        var o2 = {}; Object.setPrototypeOf(o2, D2);
        check("inherited-setproto", o2.prototype.constructor === D2);
        // Computed key read.
        var E = mk(); var k = "proto" + "type";
        check("computed", E[k] === E.prototype && E[k].constructor === E);
        // `with` scope lookup.
        var W = mk();
        var viaWith; with (W) { viaWith = prototype; }
        check("with", viaWith === W.prototype && viaWith.constructor === W);
        // Destructuring.
        var X = mk(); var { prototype: dp } = X;
        check("destructure", dp === X.prototype && dp.constructor === X);
        // Proxy wrapping a function (no traps, and a forwarding get trap).
        var P = mk();
        var px = new Proxy(P, {});
        check("proxy-get", px.prototype === P.prototype && px.prototype.constructor === P);
        var P2 = mk();
        var px2 = new Proxy(P2, { get(t, k, r) { return Reflect.get(t, k, r); } });
        check("proxy-trap-get", px2.prototype.constructor === P2);
        // __lookupGetter__ sees a data property.
        check("lookupGetter", mk().__lookupGetter__("prototype") === undefined);
        // isPrototypeOf / Symbol.hasInstance.
        var H = mk();
        check("hasInstance", Function.prototype[Symbol.hasInstance].call(H, new H()));
        var H2 = mk();
        check("hasInstance-neg", !Function.prototype[Symbol.hasInstance].call(H2, {}));
        // Function forms without / with their own prototype rules.
        check("arrow", !(() => 1).hasOwnProperty("prototype"));
        check("method", !({ m() {} }).m.hasOwnProperty("prototype"));
        check("async", !(async function () {}).hasOwnProperty("prototype"));
        var gen = function* () {};
        check("generator", Object.getPrototypeOf(gen.prototype)
            === Object.getPrototypeOf(function* () {}).prototype
            && !gen.prototype.hasOwnProperty("constructor"));
        var agen = async function* () {};
        check("async-generator", Object.getPrototypeOf(agen.prototype)
            === Object.getPrototypeOf(async function* () {}).prototype);
        class K {}
        var kd = Object.getOwnPropertyDescriptor(K, "prototype");
        check("class", !kd.writable && !kd.enumerable && !kd.configurable && K.prototype.constructor === K);
        var bound = mk().bind(null);
        check("bound", !bound.hasOwnProperty("prototype") && bound.prototype === undefined);
        // Declarations, expressions and nested closures all count.
        function decl() {}
        check("decl", decl.prototype.constructor === decl);
        check("nested", isFreshProto(mk(), mk.call(null).prototype) === false);
        var nf = mk(); check("fresh-helper", isFreshProto(nf, nf.prototype));
        "#,
    );
    assert_eq!(out, "ok");
}

#[test]
fn lazy_prototype_descriptor_and_key_paths() {
    let out = lazy_proto_checks(
        r#"
        function mk() { return function F(a, b) {}; }
        // [[GetOwnProperty]].
        var A = mk();
        var d = Object.getOwnPropertyDescriptor(A, "prototype");
        check("gopd-attrs", d.writable === true && d.enumerable === false && d.configurable === false);
        check("gopd-value", d.value === A.prototype && d.value.constructor === A);
        var B = mk();
        var rd = Reflect.getOwnPropertyDescriptor(B, "prototype");
        check("reflect-gopd", rd.value.constructor === B && rd.value === B.prototype);
        var C = mk();
        var ds = Object.getOwnPropertyDescriptors(C);
        check("gopds", ds.prototype.value === C.prototype && ds.prototype.value.constructor === C);
        check("gopds-keys", JSON.stringify(Object.keys(ds)) === '["length","name","prototype"]');
        // [[HasProperty]] / hasOwnProperty / propertyIsEnumerable.
        var D = mk();
        check("in", "prototype" in D);
        check("has-own", D.hasOwnProperty("prototype") && Object.hasOwn(D, "prototype"));
        check("reflect-has", Reflect.has(mk(), "prototype"));
        check("not-enumerable", !Object.prototype.propertyIsEnumerable.call(mk(), "prototype"));
        // [[OwnPropertyKeys]] and the enumeration order.
        check("names", JSON.stringify(Object.getOwnPropertyNames(mk())) === '["length","name","prototype"]');
        check("ownKeys", JSON.stringify(Reflect.ownKeys(mk())) === '["length","name","prototype"]');
        check("keys", Object.keys(mk()).length === 0);
        check("entries", Object.entries(mk()).length === 0 && Object.values(mk()).length === 0);
        var fi = []; for (var k in mk()) fi.push(k);
        check("for-in", fi.length === 0);
        var E = mk(); E.x = 1; E[0] = 2;
        check("names-added", JSON.stringify(Object.getOwnPropertyNames(E)) === '["0","length","name","prototype","x"]');
        check("added-proto", E.prototype.constructor === E);
        var fi2 = []; for (var k2 in E) fi2.push(k2);
        check("for-in-added", JSON.stringify(fi2) === '["0","x"]');
        var F2 = mk(); delete F2.name;
        check("names-deleted", JSON.stringify(Object.getOwnPropertyNames(F2)) === '["length","prototype"]');
        check("deleted-proto", F2.prototype.constructor === F2);
        var G = mk(); for (var i = 0; i < 20; i++) G["p" + i] = i; delete G.p3;
        check("dict-mode", G.prototype.constructor === G
            && Object.getOwnPropertyNames(G).indexOf("prototype") === 2);
        // Copying and serialising.
        var H = mk(); H.y = 3;
        check("assign", JSON.stringify(Object.assign({}, H)) === '{"y":3}');
        check("spread", JSON.stringify({ ...H }) === '{"y":3}');
        check("json-fn", JSON.stringify(mk()) === undefined && JSON.stringify({ f: mk() }) === "{}");
        var J = mk();
        check("json-proto", JSON.stringify(J.prototype) === "{}");
        check("json-replacer", JSON.stringify({ a: 1 }, function (k, v) { return v; }) === '{"a":1}');
        // Proxy traps that consult the target's descriptor (invariants).
        var P = mk();
        var px = new Proxy(P, {
            getOwnPropertyDescriptor(t, k) { return Reflect.getOwnPropertyDescriptor(t, k); },
        });
        var pd = Object.getOwnPropertyDescriptor(px, "prototype");
        check("proxy-gopd", pd.value === P.prototype && pd.value.constructor === P && !pd.configurable);
        var P2 = mk();
        var px2 = new Proxy(P2, { ownKeys(t) { return Reflect.ownKeys(t); } });
        check("proxy-ownKeys", JSON.stringify(Object.getOwnPropertyNames(px2)) === '["length","name","prototype"]');
        var P3 = mk();
        var px3 = new Proxy(P3, { has(t, k) { return k in t; } });
        check("proxy-has", "prototype" in px3);
        var P4 = mk();
        var px4 = new Proxy(P4, {});
        check("proxy-gopd-plain", Object.getOwnPropertyDescriptor(px4, "prototype").value.constructor === P4);
        "#,
    );
    assert_eq!(out, "ok");
}

#[test]
fn lazy_prototype_write_define_delete_paths() {
    let out = lazy_proto_checks(
        r#"
        function mk() { return function F() {}; }
        // [[Set]] before any read: the replaced object is never made.
        var A = mk(); var X = { tag: 1 };
        A.prototype = X;
        check("set", A.prototype === X && Object.getPrototypeOf(new A()) === X);
        var B = mk();
        check("reflect-set", Reflect.set(B, "prototype", 5) && B.prototype === 5);
        var B2 = mk(); B2["proto" + "type"] = 7;
        check("computed-set", B2.prototype === 7);
        var B3 = mk(); var px = new Proxy(B3, {}); px.prototype = 9;
        check("proxy-set", B3.prototype === 9);
        // Set through a receiver that inherits from the function.
        var C = mk(); var o = Object.create(C); o.prototype = 4;
        check("inherited-set", o.prototype === 4 && o.hasOwnProperty("prototype")
            && C.prototype.constructor === C);
        // [[DefineOwnProperty]].
        var D = mk();
        Object.defineProperty(D, "prototype", { value: X });
        check("define-value", D.prototype === X);
        var E = mk();
        Object.defineProperty(E, "prototype", { writable: false });
        var ed = Object.getOwnPropertyDescriptor(E, "prototype");
        check("define-ro", !ed.writable && ed.value.constructor === E && E.prototype === ed.value);
        var threw = false;
        try { Object.defineProperty(E, "prototype", { value: {} }); } catch (e) { threw = e instanceof TypeError; }
        check("define-ro-other-throws", threw);
        var same = true;
        try { Object.defineProperty(E, "prototype", { value: E.prototype }); } catch (e) { same = false; }
        check("define-ro-same-ok", same);
        var F = mk();
        var F_ro_first = mk();
        Object.defineProperty(F_ro_first, "prototype", { writable: false });
        var t2 = false;
        try { Object.defineProperty(F_ro_first, "prototype", { value: undefined }); } catch (e) { t2 = true; }
        check("define-ro-undefined-throws", t2 && typeof F_ro_first.prototype === "object");
        var t3 = false;
        try { Object.defineProperty(F, "prototype", { enumerable: true }); } catch (e) { t3 = e instanceof TypeError; }
        check("define-nonconfig", t3 && F.prototype.constructor === F);
        var G = mk();
        check("reflect-define", Reflect.defineProperty(G, "prototype", { value: 1 }) && G.prototype === 1);
        var G2 = mk();
        Object.defineProperties(G2, { prototype: { value: 2 } });
        check("define-properties", G2.prototype === 2);
        var G3 = mk();
        var px3 = new Proxy(G3, { defineProperty(t, k, d) { return Reflect.defineProperty(t, k, d); } });
        Object.defineProperty(px3, "prototype", { writable: false });
        check("proxy-define", G3.prototype.constructor === G3
            && !Object.getOwnPropertyDescriptor(G3, "prototype").writable);
        // [[Delete]] (non-configurable).
        var H = mk();
        check("delete", (delete H.prototype) === false && H.prototype.constructor === H);
        var H2 = mk();
        check("reflect-delete", Reflect.deleteProperty(H2, "prototype") === false);
        var H3 = mk(), t4 = false;
        (function () { "use strict"; try { delete H3.prototype; } catch (e) { t4 = e instanceof TypeError; } })();
        check("strict-delete", t4);
        "#,
    );
    assert_eq!(out, "ok");
}

#[test]
fn lazy_prototype_integrity_level_paths() {
    let out = lazy_proto_checks(
        r#"
        function mk() { return function F() {}; }
        var A = mk(); Object.freeze(A);
        var ad = Object.getOwnPropertyDescriptor(A, "prototype");
        check("freeze", Object.isFrozen(A) && !ad.writable && !ad.configurable
            && ad.value.constructor === A && A.prototype === ad.value);
        check("freeze-proto-unfrozen", !Object.isFrozen(A.prototype) && Object.isExtensible(A.prototype));
        var t = false;
        (function () { "use strict"; try { A.prototype = 1; } catch (e) { t = e instanceof TypeError; } })();
        check("frozen-strict-set", t && typeof A.prototype === "object");
        A.prototype = 2;
        check("frozen-sloppy-set", typeof A.prototype === "object");
        var B = mk(); Object.seal(B);
        check("seal", Object.isSealed(B) && !Object.isFrozen(B)
            && Object.getOwnPropertyDescriptor(B, "prototype").writable && B.prototype.constructor === B);
        var C = mk(); Object.preventExtensions(C);
        check("prevent", !Object.isExtensible(C) && C.prototype.constructor === C);
        var C2 = mk(); Object.preventExtensions(C2); C2.prototype = 3;
        check("prevent-set", C2.prototype === 3);
        check("isFrozen-fresh", !Object.isFrozen(mk()) && !Object.isSealed(mk()));
        var D = mk(); Reflect.preventExtensions(D);
        check("reflect-prevent", D.prototype.constructor === D);
        var E = mk(); var ep = new Proxy(E, {}); Object.freeze(ep);
        check("proxy-freeze", Object.isFrozen(E) && E.prototype.constructor === E);
        "#,
    );
    assert_eq!(out, "ok");
}

#[test]
fn lazy_prototype_construct_paths() {
    let out = lazy_proto_checks(
        r#"
        function mk() { return function F(v) { this.v = v; }; }
        // `new F` makes the object and links instances to it.
        var A = mk(); var a = new A(1);
        check("new", Object.getPrototypeOf(a) === A.prototype && a.constructor === A && a.v === 1);
        check("new-instanceof", a instanceof A);
        var A2 = mk(); var a2 = new A2(); var a3 = new A2();
        check("new-shared", Object.getPrototypeOf(a2) === Object.getPrototypeOf(a3));
        // Reflect.construct, including another new.target.
        var B = mk(); var b = Reflect.construct(B, [2]);
        check("construct", Object.getPrototypeOf(b) === B.prototype && b.v === 2);
        var B2 = mk(); var b2 = Reflect.construct(Object, [], B2);
        check("construct-newtarget", Object.getPrototypeOf(b2) === B2.prototype);
        var B3 = mk(); var b3 = Reflect.construct(Array, [], B3);
        check("construct-builtin-newtarget", Array.isArray(b3) && Object.getPrototypeOf(b3) === B3.prototype);
        var B4 = mk(); var b4 = Reflect.construct(function () {}, [], B4);
        check("construct-fn-newtarget", Object.getPrototypeOf(b4) === B4.prototype);
        // Class `extends` reads the parent's prototype.
        var C = mk();
        class Sub extends C { constructor() { super(5); } }
        var s = new Sub();
        check("extends", Object.getPrototypeOf(Sub.prototype) === C.prototype
            && s instanceof C && s.v === 5 && C.prototype.constructor === C);
        var C2 = mk();
        var Sub2 = class extends C2 {};
        check("extends-expr", Object.getPrototypeOf(Sub2.prototype) === C2.prototype);
        // `instanceof` (OrdinaryHasInstance).
        var D = mk();
        check("instanceof-neg", !({} instanceof D));
        var D2 = mk();
        check("instanceof-create", Object.create(D2.prototype) instanceof D2);
        var D3 = mk();
        check("instanceof-primitive", !(1 instanceof D3));
        // A proxy as constructor and as new.target.
        var P = mk(); var pp = new Proxy(P, {});
        var pi = new pp(3);
        check("proxy-new", Object.getPrototypeOf(pi) === P.prototype && pi.v === 3);
        var P2 = mk(); var pp2 = new Proxy(P2, {});
        check("proxy-instanceof", new P2() instanceof pp2);
        // Bound constructors use the target's prototype.
        var Q = mk(); var BQ = Q.bind(null, 8);
        var q = new BQ();
        check("bound-new", Object.getPrototypeOf(q) === Q.prototype && q.v === 8 && q instanceof BQ);
        // A non-object prototype falls back to %Object.prototype%.
        var R = mk(); R.prototype = 1;
        check("non-object-proto", Object.getPrototypeOf(new R()) === Object.prototype);
        // Hot constructor sites (inline caches, the inliner's `InlineNew`):
        // a fresh function per iteration, and one function many times.
        var ok = true;
        function build(F) { return new F(1); }
        for (var i = 0; i < 300; i++) {
            var G = mk();
            var g = build(G);
            if (Object.getPrototypeOf(g) !== G.prototype || G.prototype.constructor !== G) ok = false;
        }
        check("hot-fresh-new", ok);
        var H = mk(); var first = new H(0); var ok2 = true;
        for (var j = 0; j < 300; j++) {
            if (Object.getPrototypeOf(build(H)) !== Object.getPrototypeOf(first)) ok2 = false;
        }
        check("hot-same-new", ok2);
        function Point(x) { this.x = x; }
        var sum = 0;
        for (var n = 0; n < 500; n++) { sum += new Point(n).x; }
        check("hot-decl-new", sum === 124750 && new Point(1) instanceof Point);
        // Generators read their own prototype on every call.
        var gen = function* () { yield 1; };
        var it = gen();
        check("generator-instance", Object.getPrototypeOf(it) === gen.prototype);
        "#,
    );
    assert_eq!(out, "ok");
}

#[test]
fn lazy_prototype_inline_cache_paths() {
    // One read site sees many functions of the same shape, some with the
    // prototype pending and some with it made; the site must never hand out
    // a pending slot.
    let out = lazy_proto_checks(
        r#"
        function mk() { return function F() {}; }
        function readProto(f) { return f.prototype; }
        function readName(f) { return f.name; }
        function readKey(f, k) { return f[k]; }
        var ok = true;
        for (var i = 0; i < 400; i++) {
            var f = mk();
            if (i % 3 === 0) { var early = f.prototype; if (early.constructor !== f) ok = false; }
            if (readName(f) !== "F") ok = false;
            var p = readProto(f);
            if (typeof p !== "object" || p.constructor !== f || readProto(f) !== p) ok = false;
            var g = mk();
            var q = readKey(g, "prototype");
            if (typeof q !== "object" || q.constructor !== g || g.prototype !== q) ok = false;
            var h = mk(); h.extra = i;
            if (readProto(h).constructor !== h) ok = false;
            // An object inheriting from a function, through the chain cache.
            var o = Object.create(mk());
            if (readProto(o).constructor !== Object.getPrototypeOf(o)) ok = false;
        }
        check("ic-mixed", ok);
        // A site that writes `prototype` on fresh functions.
        function writeProto(f, v) { f.prototype = v; }
        var ok2 = true;
        for (var j = 0; j < 300; j++) {
            var w = mk(); var v = { j: j };
            if (j % 2) { var seen = w.prototype; if (seen.constructor !== w) ok2 = false; }
            writeProto(w, v);
            if (w.prototype !== v || Object.getPrototypeOf(new w()) !== v) ok2 = false;
        }
        check("ic-write", ok2);
        // `in`/hasOwnProperty sites before the first read.
        var ok3 = true;
        for (var k = 0; k < 200; k++) {
            var z = mk();
            if (!("prototype" in z) || !z.hasOwnProperty("prototype")) ok3 = false;
            if (z.prototype.constructor !== z) ok3 = false;
        }
        check("ic-has", ok3);
        // `.prototype.method = ...` idiom (ES5 classes) over many functions.
        var ok4 = true;
        for (var m = 0; m < 200; m++) {
            var C = mk();
            C.prototype.greet = function () { return "hi" + m; };
            var inst = new C();
            if (inst.greet() !== "hi" + m || inst.constructor !== C) ok4 = false;
        }
        check("es5-class", ok4);
        "#,
    );
    assert_eq!(out, "ok");
}

#[test]
fn lazy_prototype_survives_collection() {
    // Functions whose prototype is still pending live through collections,
    // and objects made after a collection are wired correctly.
    let mut e = Engine::new();
    e.eval(
        r#"
        var keep = [];
        for (var i = 0; i < 2000; i++) {
            var f = function F() {};
            if (i % 10 === 0) keep.push(f);
            var junk = { a: [i], b: function () {} };
        }
    "#,
    )
    .unwrap();
    e.vm.collect_garbage();
    let out = e
        .eval(
            r#"
        var ok = true;
        for (var j = 0; j < keep.length; j++) {
            var p = keep[j].prototype;
            if (p.constructor !== keep[j] || Object.getPrototypeOf(p) !== Object.prototype) ok = false;
        }
        ok
    "#,
        )
        .unwrap();
    assert_eq!(e.vm.to_string_lossy(&out), "true");
    e.vm.collect_garbage();
    let out = e
        .eval("keep.every(function (f) { return f.prototype.constructor === f && new f() instanceof f; })")
        .unwrap();
    assert_eq!(e.vm.to_string_lossy(&out), "true");
}

#[test]
fn lazy_prototype_vm_image_round_trip() {
    use chidori_js::replay::{DriveOutcome, ReplayRuntime};
    use serde_json::{json, Value as Json};
    // Functions made before the image: one whose prototype was never read,
    // one whose prototype was read and tagged, one with it overwritten.
    let bundle = r#"
        function Pending() {}
        function Read() {}
        Read.prototype.tag = "kept";
        function Replaced() {}
        Replaced.prototype = { tag: "other" };
        const made = [];
        for (let i = 0; i < 3; i++) made.push(function Inner() {});
        async function main() {
            await fetchValue("x");
            const p1 = Pending.prototype;
            report({
                pending: p1 === Pending.prototype && p1.constructor === Pending
                    && Object.getPrototypeOf(p1) === Object.prototype,
                names: Object.getOwnPropertyNames(Pending),
                read: Read.prototype.tag + ":" + (Read.prototype.constructor === Read),
                replaced: Replaced.prototype.tag,
                inner: made.every(f => f.prototype.constructor === f && new f() instanceof f),
            });
        }
        main();
    "#;
    let effects = ["fetchValue", "report"];
    let mut rt = ReplayRuntime::record(bundle, &effects);
    rt.enable_imaging();
    let mut first = |name: &str, _a: &Json| -> Option<Result<Json, String>> {
        if name == "fetchValue" {
            None
        } else {
            Some(Ok(json!(null)))
        }
    };
    let op_id = match rt.drive(&mut first).unwrap() {
        DriveOutcome::Suspended { op_id, .. } => op_id,
        DriveOutcome::Completed => panic!("did not suspend"),
    };
    let journal = rt.journal_bytes();
    let image = rt.to_image().expect("imageable");
    drop(rt);
    let mut rt2 = ReplayRuntime::from_image(&image, bundle, &journal, &effects).expect("restores");
    let mut reported = Vec::new();
    let mut second = |name: &str, args: &Json| -> Option<Result<Json, String>> {
        if name == "report" {
            reported.push(args[0].clone());
        }
        Some(Ok(json!(null)))
    };
    let outcome = rt2
        .provide_and_drive(op_id, Ok(json!(1)), &mut second)
        .unwrap();
    assert!(matches!(outcome, DriveOutcome::Completed));
    assert_eq!(
        reported,
        vec![json!({
            "pending": true,
            "names": ["length", "name", "prototype"],
            "read": "kept:true",
            "replaced": "other",
            "inner": true,
        })]
    );
}

// ---------------------------------------------------------------------------
// Shared closure slots: the closures over one function share their starting
// `length`/`name`/`prototype` slots until one of them is changed. Each
// closure must behave as if it had its own from the start.
// ---------------------------------------------------------------------------

#[test]
fn shared_closure_slots_reads() {
    let out = lazy_proto_checks(
        r#"
        function mk() { return function F(a, b, c = 1, ...r) {}; }
        function mkArrow() { return (x, y) => x; }
        function mkMethod() { return { m(a) {} }.m; }
        function mkAsync() { return async function af(a, b, c) {}; }
        function mkGetter() { return Object.getOwnPropertyDescriptor({ get g() { return 1; } }, "g").get; }
        var a = mk(), b = mk();
        check("length", a.length === 2 && b.length === 2);
        check("name", a.name === "F" && b.name === "F");
        check("distinct", a !== b && a.prototype !== b.prototype);
        var desc = (f, k) => JSON.stringify(Object.getOwnPropertyDescriptor(f, k));
        check("length-attrs", desc(a, "length") === '{"value":2,"writable":false,"enumerable":false,"configurable":true}');
        check("name-attrs", desc(b, "name") === '{"value":"F","writable":false,"enumerable":false,"configurable":true}');
        check("keys", JSON.stringify(Reflect.ownKeys(mk())) === '["length","name","prototype"]');
        check("arrow-keys", JSON.stringify(Reflect.ownKeys(mkArrow())) === '["length","name"]');
        check("arrow", mkArrow().length === 2 && mkArrow().name === "");
        check("method", mkMethod().length === 1 && mkMethod().name === "m");
        check("async", mkAsync().length === 3 && mkAsync().name === "af"
            && JSON.stringify(Object.getOwnPropertyNames(mkAsync())) === '["length","name"]');
        check("getter", mkGetter().name === "get g" && mkGetter().length === 0);
        var long = function aVeryLongFunctionNameThatDoesNotFitInlineAnywhereAtAll(q) {};
        var mkLong = () => function aVeryLongFunctionNameThatDoesNotFitInlineAnywhereAtAll(q) {};
        check("long-name", mkLong().name === long.name && mkLong().name.length === 54);
        check("in", "length" in mk() && "name" in mkArrow() && mk().hasOwnProperty("name"));
        check("descs", JSON.stringify(Object.keys(Object.getOwnPropertyDescriptors(mk()))) === '["length","name","prototype"]');
        check("tostring", mk().toString() === "function F(a, b, c = 1, ...r) {}");
        check("bind", mk().bind(null, 1).length === 1 && mk().bind(null).name === "bound F");
        check("bind-arrow", mkArrow().bind(null).name === "bound " && mkArrow().bind(null, 1, 2, 3).length === 0);
        check("frozen", !Object.isFrozen(mk()) && Object.isExtensible(mk()));
        check("not-enum", Object.keys(mk()).length === 0 && JSON.stringify(mk()) === undefined);
        var forin = []; for (var k in mk()) forin.push(k);
        check("for-in", forin.length === 0);
        check("assign", JSON.stringify(Object.assign({}, mk())) === "{}");
        check("spread", JSON.stringify({ ...mkArrow() }) === "{}");
        var px = new Proxy(mk(), {});
        check("proxy", px.length === 2 && px.name === "F"
            && JSON.stringify(Reflect.ownKeys(px)) === '["length","name","prototype"]');
        var seen = [];
        var px2 = new Proxy(mk(), { getOwnPropertyDescriptor(t, k) { seen.push(k); return Reflect.getOwnPropertyDescriptor(t, k); } });
        Object.getOwnPropertyDescriptors(px2);
        check("proxy-gopd", seen.join() === "length,name,prototype");
        check("sealed-check", !Object.isSealed(mkArrow()));
        "#,
    );
    assert_eq!(out, "ok");
}

#[test]
fn shared_closure_slots_writes_stay_per_closure() {
    let out = lazy_proto_checks(
        r#"
        function mk() { return function F(a, b) {}; }
        function mkArrow() { return (x) => x; }
        // defineProperty on one closure leaves its siblings alone.
        var a = mk(), b = mk(), c = mk();
        Object.defineProperty(a, "name", { value: "renamed" });
        check("define-name", a.name === "renamed" && b.name === "F" && mk().name === "F");
        Object.defineProperty(b, "length", { value: 9, writable: true });
        check("define-length", b.length === 9 && a.length === 2 && c.length === 2 && mk().length === 2);
        b.length = 10;
        check("writable-now", b.length === 10 && mk().length === 2);
        var gd = Object.getOwnPropertyDescriptor(b, "length");
        check("define-attrs", gd.writable === true && gd.enumerable === false && gd.configurable === true);
        // Plain assignment to a non-writable property fails (strict: throws).
        var d = mk();
        d.name = "nope";
        check("assign-ignored", d.name === "F");
        var threw = false;
        try { (function () { "use strict"; d.length = 5; })(); } catch (e) { threw = e instanceof TypeError; }
        check("strict-throws", threw && d.length === 2);
        // Delete, then re-add: the key moves to the end.
        var e1 = mk(), e2 = mk();
        check("delete", delete e1.name && !e1.hasOwnProperty("name"));
        check("deleted-inherits", e1.name === "");
        check("sibling-kept", e2.name === "F" && e2.hasOwnProperty("name"));
        e1.name2 = 1;
        Object.defineProperty(e1, "name", { value: "back", configurable: true });
        check("readd-order", JSON.stringify(Reflect.ownKeys(e1)) === '["length","prototype","name2","name"]');
        var e3 = mk();
        check("delete-length", delete e3.length && e3.length === 0 && mk().length === 2);
        check("keys-after-delete", JSON.stringify(Reflect.ownKeys(e3)) === '["name","prototype"]');
        check("delete-absent", delete e2.nothing && JSON.stringify(Reflect.ownKeys(e2)) === '["length","name","prototype"]');
        // Expando properties.
        var f1 = mk(), f2 = mk();
        f1.extra = 7; f1.more = 8;
        check("expando", f1.extra === 7 && f2.extra === undefined && f1.length === 2 && f1.name === "F");
        check("expando-keys", JSON.stringify(Reflect.ownKeys(f1)) === '["length","name","prototype","extra","more"]');
        var a1 = mkArrow(); a1.x = 1;
        check("arrow-expando", JSON.stringify(Reflect.ownKeys(a1)) === '["length","name","x"]' && mkArrow().x === undefined);
        // prototype written before ever being read.
        var g1 = mk(), g2 = mk();
        g1.prototype = 5;
        check("proto-write", g1.prototype === 5 && g2.prototype.constructor === g2 && mk().prototype !== g2.prototype);
        // Freeze / seal / preventExtensions.
        var h1 = mk(), h2 = mk();
        Object.freeze(h1);
        check("freeze", Object.isFrozen(h1) && !Object.isFrozen(h2) && h1.prototype.constructor === h1);
        var hd = Object.getOwnPropertyDescriptor(h1, "name");
        check("freeze-attrs", !hd.configurable && !hd.writable && hd.value === "F");
        check("freeze-sibling", Object.getOwnPropertyDescriptor(h2, "name").configurable === true);
        var s1 = mkArrow(); Object.seal(s1);
        check("seal", Object.isSealed(s1) && !Object.isSealed(mkArrow()) && s1.length === 1);
        var p1 = mk(); Object.preventExtensions(p1); p1.z = 1;
        check("prevent-ext", p1.z === undefined && !Object.isExtensible(p1) && Object.isExtensible(mk()));
        // Reflect.defineProperty / deleteProperty.
        var r1 = mk();
        check("reflect-define", Reflect.defineProperty(r1, "name", { value: "R" }) && r1.name === "R" && mk().name === "F");
        check("reflect-delete", Reflect.deleteProperty(r1, "length") && !("length" in mk() === false) && mk().length === 2);
        // Proxy traps that write through.
        var t1 = mk();
        var px = new Proxy(t1, {});
        Object.defineProperty(px, "name", { value: "P" });
        check("proxy-define", t1.name === "P" && mk().name === "F");
        delete px.length;
        check("proxy-delete", !t1.hasOwnProperty("length") && mk().hasOwnProperty("length"));
        // Object.setPrototypeOf on a closure keeps its own slots.
        var sp = mk(); Object.setPrototypeOf(sp, null);
        check("setproto", sp.name === "F" && sp.length === 2 && Object.getPrototypeOf(mk()) === Function.prototype);
        "#,
    );
    assert_eq!(out, "ok");
}

#[test]
fn shared_closure_slots_names_given_at_run_time() {
    let out = lazy_proto_checks(
        r#"
        // SetFunctionName for anonymous functions, computed keys and symbols.
        function mk() { return function () {}; }
        function mkA() { return () => {}; }
        check("anon", mk().name === "" && mkA().name === "");
        var named = mk();
        var obj = {};
        var keys = ["alpha", "beta"];
        for (var i = 0; i < keys.length; i++) obj[keys[i]] = (0, function () {});
        var o2 = {};
        for (var j = 0; j < 3; j++) { var k = "k" + j; o2 = { [k]: function () {}, [k + "a"]: () => 1 }; }
        check("computed", o2.k2.name === "k2" && o2.k2a.name === "k2a");
        var sym = Symbol("desc");
        var o3 = { [sym]: function () {} };
        check("symbol", o3[sym].name === "[desc]");
        var fns = [];
        for (var n = 0; n < 4; n++) fns.push({ ["f" + n]: () => n }["f" + n]);
        check("loop-computed", fns.map(f => f.name).join() === "f0,f1,f2,f3");
        var v1 = function () {}; let v2 = () => {}; const v3 = async () => {};
        check("binding", v1.name === "v1" && v2.name === "v2" && v3.name === "v3");
        var { d1 = function () {} } = {};
        check("default", d1.name === "d1");
        // Classes: static name / length members override.
        function mkClass(n) {
            return class C { static name() { return n; } };
        }
        check("class-static-name", typeof mkClass(1).name === "function" && mkClass(2).name() === 2);
        class L { static length = 42; }
        check("class-static-length", L.length === 42);
        class M { constructor(a, b) {} }
        check("class-length", M.length === 2 && M.name === "M");
        var anonCls = (0, class {});
        check("anon-class", anonCls.name === "");
        var namedCls = class {};
        check("named-class", namedCls.name === "namedCls");
        // Methods of object literals made in a loop.
        var ms = [];
        for (var q = 0; q < 3; q++) ms.push({ meth(a, b) { return q; } });
        check("methods", ms.every(o => o.meth.name === "meth" && o.meth.length === 2));
        Object.defineProperty(ms[0].meth, "name", { value: "x" });
        check("method-rename", ms[1].meth.name === "meth" && ms[0].meth.name === "x");
        // Function.prototype.toString is unaffected by renames.
        var ts = function tsf(a) { return a; };
        Object.defineProperty(ts, "name", { value: "other" });
        check("tostring-renamed", ts.toString() === "function tsf(a) { return a; }");
        "#,
    );
    assert_eq!(out, "ok");
}

#[test]
fn shared_closure_slots_survive_collection() {
    let mut e = Engine::new();
    e.eval(
        r#"
        var keep = [];
        for (var i = 0; i < 3000; i++) {
            var f = function Shared(a, b, c) {};
            var g = (x) => x;
            if (i % 7 === 0) keep.push(f, g);
            if (i % 11 === 0) { f.tag = i; Object.defineProperty(g, "name", { value: "g" + i }); keep.push(f, g); }
            var junk = { a: [i], b: function () {} };
        }
    "#,
    )
    .unwrap();
    e.vm.collect_garbage();
    let out = e
        .eval(
            r#"
        var ok = true;
        for (var j = 0; j < keep.length; j++) {
            var f = keep[j];
            if (f.name === "Shared") {
                if (f.length !== 3 || JSON.stringify(Reflect.ownKeys(f).slice(0, 3)) !== '["length","name","prototype"]') ok = "a" + j;
                if (f.prototype.constructor !== f) ok = "b" + j;
            } else if (f.name === "g") {
                if (f.length !== 1 || f.hasOwnProperty("prototype")) ok = "c" + j;
            } else if (!/^g\d+$/.test(f.name)) ok = "d" + j;
        }
        ok
    "#,
        )
        .unwrap();
    assert_eq!(e.vm.to_string_lossy(&out), "true");
    e.vm.collect_garbage();
    let out = e
        .eval("keep.filter(f => typeof f.tag === 'number').every(f => f.tag % 11 === 0 && f.name === 'Shared')")
        .unwrap();
    assert_eq!(e.vm.to_string_lossy(&out), "true");
}

#[test]
fn shared_closure_slots_vm_image_round_trip() {
    use chidori_js::replay::{DriveOutcome, ReplayRuntime};
    use serde_json::{json, Value as Json};
    let bundle = r#"
        const made = [];
        for (let i = 0; i < 4; i++) made.push(function Shared(a, b) {}, (x) => x);
        Object.defineProperty(made[2], "name", { value: "renamed" });
        made[4].extra = 1;
        delete made[6].length;
        async function main() {
            await fetchValue("x");
            report({
                names: made.map(f => f.name),
                lengths: made.map(f => f.length),
                keys: made.map(f => Reflect.ownKeys(f).join()),
                protos: made.filter((f, i) => i % 2 === 0).every(f => f.prototype.constructor === f),
                fresh: [0, 1].map(() => function Shared(a, b) {}).every(f => f.name === "Shared" && f.length === 2),
            });
        }
        main();
    "#;
    let effects = ["fetchValue", "report"];
    let mut rt = ReplayRuntime::record(bundle, &effects);
    rt.enable_imaging();
    let mut first = |name: &str, _a: &Json| -> Option<Result<Json, String>> {
        if name == "fetchValue" {
            None
        } else {
            Some(Ok(json!(null)))
        }
    };
    let op_id = match rt.drive(&mut first).unwrap() {
        DriveOutcome::Suspended { op_id, .. } => op_id,
        DriveOutcome::Completed => panic!("did not suspend"),
    };
    let journal = rt.journal_bytes();
    let image = rt.to_image().expect("imageable");
    drop(rt);
    let mut rt2 = ReplayRuntime::from_image(&image, bundle, &journal, &effects).expect("restores");
    let mut reported = Vec::new();
    let mut second = |name: &str, args: &Json| -> Option<Result<Json, String>> {
        if name == "report" {
            reported.push(args[0].clone());
        }
        Some(Ok(json!(null)))
    };
    let outcome = rt2
        .provide_and_drive(op_id, Ok(json!(1)), &mut second)
        .unwrap();
    assert!(matches!(outcome, DriveOutcome::Completed));
    assert_eq!(
        reported,
        vec![json!({
            "names": ["Shared", "", "renamed", "", "Shared", "", "Shared", ""],
            "lengths": [2, 1, 2, 1, 2, 1, 0, 1],
            "keys": [
                "length,name,prototype", "length,name",
                "length,name,prototype", "length,name",
                "length,name,prototype,extra", "length,name",
                "name,prototype", "length,name",
            ],
            "protos": true,
            "fresh": true,
        })]
    );
}

#[test]
fn shared_closure_slots_inline_cache_paths() {
    let out = lazy_proto_checks(
        r#"
        // One read site sees many closures over the same function: the cache
        // entry recorded for the first must answer for the rest, and for a
        // closure whose slots became its own.
        function mk(i) { return function F(a, b) { return i; }; }
        function readAll(fs) {
            var s = [];
            for (var i = 0; i < fs.length; i++) s.push(fs[i].length + ":" + fs[i].name);
            return s.join();
        }
        var fs = [];
        for (var i = 0; i < 50; i++) fs.push(mk(i));
        var want = fs.map(() => "2:F").join();
        check("reads", readAll(fs) === want && readAll(fs) === want);
        Object.defineProperty(fs[10], "name", { value: "ten" });
        Object.defineProperty(fs[20], "length", { value: 7 });
        fs[30].extra = 1;
        var got = readAll(fs).split(",");
        check("mixed", got[10] === "2:ten" && got[20] === "7:F" && got[30] === "2:F" && got[11] === "2:F");
        // Inherited reads through a closure as a prototype-chain level.
        var objs = fs.map(f => Object.create(f));
        var inh = objs.map(o => o.name).join();
        check("inherited", inh.split(",")[10] === "ten" && inh.split(",")[0] === "F");
        // prototype reads through the same site.
        var protos = fs.map(f => f.prototype);
        check("protos", protos.every((p, i) => p.constructor === fs[i]) && new Set(protos).size === 50);
        // Writes through one site: [[Set]] of the writable `prototype`.
        var gs = [];
        for (var j = 0; j < 20; j++) gs.push(mk(j));
        for (var j = 0; j < 20; j++) gs[j].prototype = { n: j };
        check("set-proto", gs.every((g, j) => g.prototype.n === j && new g() instanceof g));
        // Expando writes through one site, then reads.
        var hs = [];
        for (var j = 0; j < 20; j++) { var h = mk(j); h.tag = j; hs.push(h); }
        check("expando", hs.every((h, j) => h.tag === j && h.name === "F" && h.length === 2));
        check("expando-keys", hs.every(h => Reflect.ownKeys(h).join() === "length,name,prototype,tag"));
        // Arrow functions through one site.
        var as = [];
        for (var j = 0; j < 30; j++) as.push((x, y, z) => j);
        check("arrows", as.every(a => a.length === 3 && a.name === ""));
        // Computed-key reads and writes.
        var k1 = "len" + "gth", k2 = "na" + "me";
        check("computed", fs.slice(0, 5).every(f => f[k1] === 2 && f[k2] === "F"));
        var c = mk(0);
        c[k2] = "ignored";
        check("computed-write", c.name === "F");
        // for-in / Object.entries over closures with and without expandos.
        var keysSeen = [];
        for (var key in hs[0]) keysSeen.push(key);
        check("for-in", keysSeen.join() === "tag" && Object.entries(fs[0]).length === 0);
        "#,
    );
    assert_eq!(out, "ok");
}
