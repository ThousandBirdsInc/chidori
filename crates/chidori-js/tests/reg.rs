//! Differential + structural tests for the register-bytecode tier (`reg.rs`,
//! docs/js-performance-roadmap.md §3.5).
//!
//! The guarantee: register execution is a pure optimization. Running any
//! program with the register tier on must produce byte-identical observable
//! behavior — same console output, same thrown error — as the stack
//! interpreter. The corpus concentrates on exactly what the translation must
//! never break: virtual-stack shuffles (ternaries, logical operators,
//! optional chains, method calls, compound assignments), TDZ checks and the
//! init dataflow that elides them, the shared inline-cache paths, dense-array
//! element fast paths, every call shape (plain, method, native, bound,
//! proxy, construct, spread, function-kernel callees, recursion at the depth
//! limit), closures and per-iteration capture, `arguments` aliasing, the
//! try/catch/finally handler machinery (rethrow, nested finallys,
//! return-in-finally, break/continue crossing finally regions, for-of and
//! destructuring iterator close), and the decline boundaries (`with`,
//! direct eval, generators, real awaits, `using`) where the stack tier
//! keeps the frame.

use std::rc::Rc;

use chidori_js::bytecode::{Const, FuncProto};
use chidori_js::compiler::{compile_script, compile_script_regs};
use chidori_js::{Engine, Value};

fn run(src: &str, regs: bool) -> (bool, Vec<String>, String) {
    let proto = Rc::new(compile_script_regs(src, regs).expect("compiles"));
    let mut engine = Engine::new();
    let func = engine.vm.make_closure(proto, Vec::new());
    let res = engine.vm.call(Value::Object(func), Value::Undefined, &[]);
    let _ = engine.vm.run_jobs_until_blocked();
    let console = engine.console().to_vec();
    match res {
        Ok(_) => (false, console, String::new()),
        Err(e) => (true, console, engine.vm.error_to_string(&e)),
    }
}

const CORPUS: &[&str] = &[
    // ---- compares against a constant, `null` and `undefined` in place ----
    // (ROp::CmpK / CmpNil / CmpBrNil) and `return undefined` (ROp::RetUndef).
    // Every operand kind on the left, strict and loose, value and branch
    // position; an object's `valueOf` must still run for the ordering forms.
    "function f(x) { return [x === null, x !== null, x == null, x != null, x === undefined, x !== undefined, x == undefined, x != undefined, x < null, x >= undefined]; } var vs = [null, undefined, 0, NaN, '', 'a', false, {}, [], 1n, Symbol.iterator]; for (var i = 0; i < vs.length; i++) console.log(JSON.stringify(f(vs[i])));",
    "function f(x) { var r = []; if (x == null) r.push('a'); if (x != null) r.push('b'); if (x === null) r.push('c'); if (x !== undefined) r.push('d'); if (x === undefined) r.push('e'); return r.join(''); } console.log(f(null), f(undefined), f(0), f({}), f(''));",
    "function f(x) { return [x < 3, x > 3, x <= 3, x >= 3, x === 3, x !== 3, x == 3, x != 3, x === 'k', x !== 'k', x == 'k', x < 'k', x == true, x === false]; } var log = []; var o = { valueOf: function () { log.push('v'); return 3; } }; var vs = [3, 2.5, NaN, -0, '3', 'k', 'j', true, null, undefined, o, 3n]; for (var i = 0; i < vs.length; i++) console.log(JSON.stringify(f(vs[i]))); console.log(log.join(''));",
    // Assignment statements to locals: an initialized `let`, a `var`, a
    // `let` still in its dead zone (must throw), a self-referencing read,
    // and a getter that throws (the local keeps its old value).
    "function f(a) { let x = 1; x = a.p; var y; y = x; x = x + y; x = { n: x }; x = x.n; return x + ':' + y; } console.log(f({ p: 5 }));",
    "function f() { try { x = 1; } catch (e) { console.log(e.name); } let x = 2; x = 3; return x; } console.log(f());",
    "function f(o) { let x = 'old'; try { x = o.boom; } catch (e) { console.log('caught', x); } return x; } console.log(f({ get boom() { throw new Error('b'); } }));",
    "function f(n) { let s = 0; let last; for (let i = 0; i < n; i++) { last = i * 2; s = s + last; } return s + ':' + last; } console.log(f(5), f(0));",
    // The same with the constant written first, as minifiers emit it.
    "function f(x) { return [null === x, null !== x, null == x, null != x, void 0 === x, void 0 == x, null < x, void 0 >= x, 3 < x, 3 > x, 3 <= x, 3 >= x, 3 === x, 3 != x, 'k' === x, 'k' == x, 'k' < x, true == x, 3n < x]; } var log = []; var o = { valueOf: function () { log.push('v'); return 3; } }; var vs = [null, undefined, 3, 2.5, 4, NaN, '3', 'k', 'l', true, {}, o, 3n, 4n]; for (var i = 0; i < vs.length; i++) console.log(JSON.stringify(f(vs[i]), function (k, v) { return typeof v === 'bigint' ? String(v) : v; })); console.log(log.join(''));",
    "function f(x) { var r = []; if (null == x) r.push('a'); if (null !== x) r.push('b'); if (void 0 === x) r.push('c'); if (3 < x) r.push('d'); if (3 >= x) r.push('e'); if ('k' === x) r.push('f'); if ('k' != x) r.push('g'); return r.join(''); } console.log(f(null), f(undefined), f(0), f(5), f('k'), f({}), f(NaN));",
    "function f(a) { var t = a < 10 && a !== null; var u = a == null || a > 2; return t + ':' + u; } console.log(f(1), f(5), f(20), f(null), f(undefined));",
    "function f(a) { if (a) return undefined; try { return undefined; } finally { console.log('fin'); } } console.log(f(1), f(0)); function g(a) { if (a) { return void 0; } return undefined; } console.log(g(1), g(0));",
    // ---- `await` suspends and resumes a REGISTER frame (ROp::Await) ----
    // Result lands in the await's destination; live temps and locals
    // survive the suspension in the frame's registers.
    "async function f(a) { const x = await a; const y = (await (x + 1)) * 2; return x + y; } f(20).then(function (v) { console.log(v); });",
    // Await in argument and operand position: values evaluated BEFORE the
    // await must still be there after it, in order.
    "function g(a, b, c) { return a + '|' + b + '|' + c; } async function f() { let i = 0; return g(i++, await Promise.resolve(i++), i++) + [i, await 7, i + 1].join(','); } f().then(function (v) { console.log(v); });",
    // A rejection is thrown AT the await: catch and finally in the same
    // frame, then a rejection that escapes the function.
    "async function f() { let log = ''; try { log += await Promise.resolve('a'); await Promise.reject(new TypeError('boom')); log += 'never'; } catch (e) { log += e.name + ':' + e.message; } finally { log += '|fin'; } return log; } f().then(function (v) { console.log(v); }); async function g() { try { await Promise.reject(1); } finally { console.log('g-fin'); } } g().catch(function (e) { console.log('escaped', e); });",
    // Awaits in loops, interleaved between two activations of one function.
    "async function f(tag, n) { let s = 0; for (let i = 0; i < n; i++) { s += await i; if (i % 2) { console.log(tag, i, s); } } return s; } f('a', 5).then(function (v) { console.log('a', v); }); f('b', 4).then(function (v) { console.log('b', v); });",
    // Nested async calls, a thenable, and a non-promise operand.
    "async function inner(x) { await null; return x * 2; } async function outer() { const a = await inner(1); const b = await { then: function (r) { r(a + 1); } }; const c = await inner(await inner(b)); return [a, b, c]; } outer().then(function (v) { console.log(v.join(',')); });",
    // Closures captured before an await observe writes made after it; a
    // return inside try runs finally across a suspension.
    "async function f() { let n = 1; const get = function () { return n; }; await 0; n = 5; try { return get() + (await 10); } finally { console.log('fin', n); } } f().then(function (v) { console.log(v); });",
    // `this`, arguments and default parameters across a suspension.
    "const o = { k: 3, m: async function (a, b = a * 2) { await 0; return this.k + a + b + arguments.length; } }; o.m(1).then(function (v) { console.log(v); }); (async () => { await 0; console.log(typeof this); })();",

    // typeof-dispatch over a DYING TEMP (call result), fused to TypeofBr: the
    // transplanted operand must not keep the take bit. Covers all eight
    // typeof names, the negated edge, and an operand that outlives the test.
    // (Wrapped in called functions: only functions get register protos, and
    // `TypeofBr` needs a BRANCH context — a typeof compare in value position
    // stays a generic compare — so neither a toplevel nor a value-position
    // spelling would reach the op under test.)
    "function id(x) { return x; } function f(v) { if (typeof id(v) === 'number') return 'num'; if (typeof id(v) === 'string') return 'str'; if (typeof id(v) === 'undefined') return 'undef'; if (typeof id(v) === 'boolean') return 'bool'; return 'other'; } console.log([1, 's', undefined, true, {}].map(f).join(','));",
    "function id(x) { return x; } function f(v) { if (typeof id(v) === 'function') return 'fn'; if (typeof id(v) === 'bigint') return 'big'; if (typeof id(v) === 'symbol') return 'sym'; if (typeof id(v) === 'object') return 'obj'; return 'other'; } console.log([f, 10n, Symbol('x'), null].map(f).join(','));",
    // Negated edge (br_on_eq inverted) and a ternary branch context.
    "function id(x) { return x; } function f(v) { return typeof id(v) !== 'string' ? 'not-str' : 'str'; } console.log(f(1), f('a'));",
    // The taken temp must not be observable as consumed: the same call result
    // is tested and then used on the taken edge.
    "function id(x) { return x; } function f(v) { if (typeof id(v) === 'string') return id(v).toUpperCase(); return 'NO'; } console.log(f('keep'), f(1));",
    // ---- virtual-stack shuffles ----
    // Ternaries nested in call arguments (branch joins mid-expression).
    "function f(a, b) { return (a > b ? a : b) + (a < b ? 'x' : 'y'); } console.log(f(1, 2), f(2, 1));",
    // Logical operators: peek-branches keep/pop the value per edge.
    "console.log(0 || 'a', 1 && 'b', null ?? 'c', 'd' ?? 'e', 0 && 'f', '' || (() => 'g')());",
    // Logical assignment operators.
    "let a = 0, b = 1, c = null; a ||= 10; b &&= 20; c ??= 30; console.log(a, b, c);",
    // Optional chains: short-circuit leaves undefined; calls included.
    "const o = { m() { return { n: 1 }; } }; console.log(o.m?.().n, o.x?.y?.z, o.q?.());",
    // Comma/sequence expressions and chained assignment.
    "let x, y, z; x = y = z = (1, 2, 3); console.log(x, y, z);",
    // Compound assignment on properties (Dup/GetProp/SetProp shuffle).
    "const p = { n: 1 }; p.n += 2; p.n *= 3; p['n'] -= 4; console.log(p.n);",
    // Method-call fusion window (`Dup; GetProp; Swap`) on every receiver
    // kind: local, this, temp result, constant-ish.
    "const arr = [3, 1, 2]; console.log(arr.sort().join('-'), [4, 5].concat(6).length, 'ab'.toUpperCase());",
    "const obj = { v: 2, m() { return this.v; }, chain() { return this.m() + this.m(); } }; console.log(obj.chain());",
    // Swap without the fusion window (computed method key).
    "const k = 'm'; const o2 = { m(v) { return v * 2; } }; console.log(o2[k](21));",
    // ZERO-arg call whose argument window starts one past every touched
    // register (Test262 S13.2.2_A10 shape): `at` may exceed `num_regs`, so
    // the executor must not slice `locals[at..at]` (pre-existing panic,
    // masked while budgeted runs took the stack tier).
    "function FACTORY() { this.id = 0; this.func = function () { return 5; }; this.id = this.func(); } \
     console.log(new FACTORY().id);",
    // Deeply nested call expressions (argument ranges stay contiguous).
    "function add(a, b) { return a + b; } console.log(add(add(1, add(2, 3)), add(add(4, 5), 6)));",

    // ---- TDZ and the init dataflow ----
    "try { t1; } catch (e) { console.log('read', e.constructor.name); } let t1 = 1; console.log(t1);",
    "try { t2 = 5; } catch (e) { console.log('write', e.constructor.name); } let t2; console.log(t2);",
    // Conditional TDZ: initialized on one path only — the check must stay.
    "function ct(f) { if (f) { var r; let v = 1; r = v; } try { { let w; if (f) w = 1; console.log('w', w); } } catch (e) { console.log(e.constructor.name); } } ct(true); ct(false);",
    // Loop-carried init: reads inside the body are provably initialized.
    "let s0 = 0; for (let i = 0; i < 5; i++) { s0 += i + i * 2; } console.log(s0);",
    // const assignment through the checked-store path.
    "const cc = 1; try { cc = 2; } catch (e) { console.log(e.constructor.name); } console.log(cc);",
    // TDZ in a closure-captured cell (upvalue checked path).
    "try { (() => tz)(); } catch (e) { console.log('cell', e.constructor.name); } let tz = 9; console.log((() => tz)());",

    // ---- operand-consume (TAKE) discipline ----
    // `return x` of a LOCAL under finally: the local must stay readable in
    // the finalizer (regression: the register tier's Ret cleared it).
    "function rf() { let x = 1; try { return x; } finally { console.log('fin', x); } } console.log('ret', rf());",
    // `throw y` of a local: catch and finally both still read it.
    "function tf() { let y = 5; try { throw y; } catch (e) { console.log('c', e, y); } finally { console.log('f', y); } return y; } console.log(tf());",
    // Nested finallys re-reading the returned local at each level.
    "function nf() { let v = 'k'; try { try { return v; } finally { console.log('inner', v); } } finally { console.log('outer', v); } } console.log(nf());",
    // Locals as arithmetic operands are NOT consumed: reuse after ops.
    "let ta = 2, tb = 3; let tc = ta + tb; let td = ta * tb; console.log(ta, tb, tc, td, ta + tb + tc + td);",
    // An op that throws AFTER its operands were consumed (Symbol coercion
    // in +) must leave surrounding locals intact for the catch.
    "let sym = Symbol('s'); let keep = 'ok'; try { console.log(sym + ''); } catch (e) { console.log(e.constructor.name, keep); }",
    // Consumed temps in property traffic: computed get/set chains where
    // every obj/key/src is a dying temp.
    "const bag = { a: 1 }; bag[('k' + 1)] = ('v' + 2); console.log(bag['k' + 1], bag.a + 1);",
    // Spread/rest paths (ObjectSpread + CopyDataPropsExcept consume src).
    "const base = { p: 1, q: 2, r: 3 }; const { q, ...rest } = { ...base, s: 4 }; console.log(q, JSON.stringify(rest));",
    // for-of (IterStepValue consumes next/it clones) then local reuse.
    "let acc = ''; const src2 = ['a', 'b', 'c']; for (const ch of src2) { acc += ch; } console.log(acc, src2.length);",
    // instanceof / delete / in operands as dying temps.
    "class Kls {} const inst = new Kls(); console.log(inst instanceof Kls, ('p' + '') in { p: 1 }, delete ({ z: 1 }).z);",

    // ---- property access / inline caches ----
    // Monomorphic own-property get/set loop (IC hits).
    "const po = { a: 0, b: 0 }; for (let i = 0; i < 20; i++) { po.a = i; po.b = po.a + 1; } console.log(po.a, po.b);",
    // IC invalidation: same site sees different shapes.
    "function rd(o) { return o.v; } console.log(rd({ v: 1 }), rd({ w: 0, v: 2 }), rd(Object.create({ v: 3 })));",
    // Prototype-holder IC (method lookup pattern) + shadowing.
    "class C { constructor() { this.n = 1; } m() { return this.n; } } const ci = new C(); let t = 0; for (let i = 0; i < 10; i++) t += ci.m(); ci.m = () => 100; console.log(t + ci.m());",
    // Accessors through the IC-miss path; setter observation order.
    "const log = []; const ao = { get g() { log.push('get'); return 1; }, set s(v) { log.push('set' + v); } }; ao.s = ao.g + 1; console.log(log.join(','));",
    // Strict-mode write failures (frozen object, non-writable).
    "'use strict'; const fo = Object.freeze({ a: 1 }); try { fo.a = 2; } catch (e) { console.log('frozen', e.constructor.name); } console.log(fo.a);",
    // Sloppy silent failure on frozen.
    "const fs = Object.freeze({ a: 1 }); fs.a = 2; console.log(fs.a);",
    // Getter that THROWS mid-expression (register state unwinds cleanly).
    "const gt = { get boom() { throw new Error('bang'); } }; try { const v = 1 + gt.boom + 2; } catch (e) { console.log('caught', e.message); } console.log('after');",
    // delete: named, dynamic, strict failure.
    "const dl = { a: 1, b: 2 }; console.log(delete dl.a, delete dl['b'], dl.a, 'a' in dl);",
    "'use strict'; try { delete Object.prototype; } catch (e) { console.log('del', e.constructor.name); }",
    // `in` operator and Symbol keys.
    "const sym = Symbol('s'); const so = { [sym]: 1 }; console.log(sym in so, 'x' in so, so[sym]);",

    // ---- dense-array element fast paths ----
    "const da = [1, 2, 3]; da[1] = 20; da[3] = 40; let ds = 0; for (let i = 0; i < da.length; i++) ds += da[i]; console.log(ds, da.length);",
    // Holes read through the prototype; OOB reads.
    "const ha = [1, , 3]; Array.prototype[1] = 99; console.log(ha[1], ha[5]); delete Array.prototype[1];",
    // Sealed array rejects appends (generic path owns semantics).
    "const sa = Object.seal([1, 2]); sa[2] = 3; console.log(sa.length); 'use strict';",
    "'use strict'; const sb = Object.seal([1]); try { sb[1] = 2; } catch (e) { console.log('seal', e.constructor.name); }",
    // Float/negative/string keys take the spec path.
    "const fk = [1, 2]; fk[-1] = 'neg'; fk[0.5] = 'half'; fk['01'] = 'pad'; console.log(fk[-1], fk[0.5], fk['01'], fk.length);",

    // ---- calls: every shape ----
    // Plain, methodless, natives, bound, proxied.
    "function pf(a, b, c) { return a + b * c; } console.log(pf(1, 2, 3), pf(1, 2), pf());",
    "const bf = function (a, b) { return this.v + a + b; }.bind({ v: 10 }, 1); console.log(bf(2));",
    "const px = new Proxy(function (a) { return a * 2; }, { apply(t, _th, args) { return t(...args) + 1; } }); console.log(px(21));",
    // Constructors: New, NewSpread, class ctor without new throws.
    "function Ctor(v) { this.v = v; } console.log(new Ctor(7).v, new Ctor(...[8]).v);",
    "class K { constructor() {} } try { K(); } catch (e) { console.log('ctor', e.constructor.name); }",
    // Spread calls with custom iterator (observable iteration order).
    "const it = { *[Symbol.iterator]() { yield 1; yield 2; } }; function sc(a, b) { return a + b; } console.log(sc(...it));",
    // `this` binding: sloppy boxes primitives, strict does not.
    "function sloppyThis() { return typeof this; } console.log(sloppyThis(), sloppyThis.call('s'), sloppyThis.call(null));",
    "'use strict'; function strictThis() { return this === undefined ? 'undef' : typeof this; } console.log(strictThis(), strictThis.call('s'));",
    // new.target with and without new.
    "function nt() { return new.target === undefined ? 'plain' : 'new'; } console.log(nt(), new nt() instanceof nt ? 'new' : '?');",
    // arguments object: mapped aliasing both directions (reg frame, cells).
    "function ma(p) { arguments[0] = 9; const before = p; p = 3; return before + ',' + arguments[0] + ',' + arguments.length; } console.log(ma(1, 2));",
    // rest params + defaults evaluated per call.
    "function rp(a = 1, ...rest) { return a + rest.length; } console.log(rp(), rp(5), rp(5, 6, 7));",
    // Not-callable error through the generic path.
    "try { (undefined)(); } catch (e) { console.log('call', e.constructor.name); } try { ({}).nope(); } catch (e) { console.log('method', e.constructor.name); }",
    // Function-kernel callee (comparator) invoked from a reg frame.
    "const ks = [5, 1, 4, 2, 3].sort((a, b) => a - b); console.log(ks.join(''));",

    // ---- closures / cells / per-iteration capture ----
    "const fns = []; for (let i = 0; i < 3; i++) fns.push(() => i); console.log(fns.map(f => f()).join(','));",
    "function counter() { let n = 0; return { inc() { return ++n; }, dec() { return --n; } }; } const c1 = counter(); c1.inc(); c1.inc(); console.log(c1.inc(), c1.dec());",
    // Captured accumulator mutated through an upvalue (checked stores).
    "let acc = 0; const bump = () => { acc += 2; }; for (let i = 0; i < 4; i++) bump(); console.log(acc);",
    // Deep transitive capture.
    "function ta() { let v = 'deep'; return () => () => v; } console.log(ta()()());",

    // ---- globals ----
    "var gv = 1; function gf() { return gv + 1; } gv = 5; console.log(gf(), typeof gundef, typeof gv);",
    "try { missing_global; } catch (e) { console.log('ref', e.constructor.name); }",
    "'use strict'; try { undeclared_w = 1; } catch (e) { console.log('sw', e.constructor.name); }",
    "sloppy_global = 42; console.log(sloppy_global);",

    // ---- literals / templates / regexp ----
    // Object literals: computed keys, methods, accessors, __proto__.
    "const base = { kind: 'base' }; const ol = { __proto__: base, a: 1, ['c' + 'k']: 2, m() { return 3; }, get g() { return 4; }, set g(v) {} }; console.log(ol.kind, ol.a, ol.ck, ol.m(), ol.g);",
    // Object/array spread and rest destructuring (object pattern).
    "const src = { a: 1, b: 2, c: 3 }; const { a: ra, ...rest } = src; const merged = { ...src, d: 4 }; console.log(ra, JSON.stringify(rest), JSON.stringify(merged));",
    "const asp = [0, ...[1, 2], 3, ...'ab']; console.log(asp.join('|'), asp.length);",
    // Array holes / elisions.
    "const el = [1, , 3]; console.log(el.length, 1 in el, el[1]);",
    // Tagged templates: frozen template object identity across calls.
    "function tag(s) { return s === tag.last ? 'same' : ((tag.last = s), 'fresh'); } function go() { return tag`a${1}b`; } console.log(go(), go());",
    // Template literal concatenation with coercing parts.
    "const tv = { toString() { return 'T'; } }; console.log(`x=${1 + 1} ${tv} ${'s'}`);",
    // Anonymous function naming from computed keys.
    "const key = 'named'; const nf = { [key]: function () {} }; console.log(nf[key].name);",
    // RegExp literal construction + use.
    "const re = /a(b+)c/; console.log(re.test('abbc'), 'xabbcx'.match(re)[1]);",

    // ---- control flow without handlers ----
    "let sw = ''; for (let i = 0; i < 4; i++) { switch (i) { case 0: sw += 'z'; break; case 2: { let q = 't'; sw += q; break; } default: sw += i; } } console.log(sw);",
    "let lb = ''; outer: for (let i = 0; i < 3; i++) { for (let j = 0; j < 3; j++) { if (j === 2) continue outer; if (i === 2) break outer; lb += `${i}${j},`; } } console.log(lb);",
    "let wl = 0, dw = 0; while (wl < 5) wl += 2; do { dw += 3; } while (dw < 9); console.log(wl, dw);",
    // for-in: enumeration order, shadowing, nested.
    "const fi = { b: 1, a: 2 }; Object.defineProperty(fi, 'h', { value: 3, enumerable: false }); let ks2 = ''; for (const k in fi) ks2 += k; for (const k in [10, 20]) ks2 += k; console.log(ks2);",

    // ---- operators / coercions ----
    "console.log(1 + '2', '3' * '4', 5 % 3, 2 ** 10, 7 / 2 | 0, -'8', +true, ~1, !0);",
    "console.log(1 < '2', 'a' < 'b', null == undefined, null === undefined, NaN === NaN, 0 === -0);",
    "console.log(3n + 4n, 2n ** 10n, typeof 5n); let bi = 1n; bi++; console.log(bi);",
    // valueOf ordering in binary ops and updates.
    "const ord = []; const va = { valueOf() { ord.push('a'); return 1; } }, vb = { valueOf() { ord.push('b'); return 2; } }; console.log(va < vb, va + vb, ord.join(''));",
    "let mv = { valueOf() { mv = 100; return 7; } }; mv++; console.log(mv);",
    // instanceof with Symbol.hasInstance.
    "class HI { static [Symbol.hasInstance](v) { return v === 42; } } console.log(42 instanceof HI, 41 instanceof HI);",
    // typeof on every kind.
    "console.log(typeof 1, typeof 's', typeof true, typeof undefined, typeof null, typeof {}, typeof [], typeof (() => 0), typeof Symbol(), typeof 1n);",
    // ---- typeof-dispatch branches (the TypeofBr fusion) ----
    // Every tag in branch position, against a value of every kind.
    "function tf(v) { if (typeof v === 'number') return 'n'; if (typeof v === 'string') return 's'; if (typeof v === 'boolean') return 'b'; if (typeof v === 'undefined') return 'u'; if (typeof v === 'object') return 'o'; if (typeof v === 'function') return 'f'; if (typeof v === 'symbol') return 'y'; if (typeof v === 'bigint') return 'g'; return '?'; } console.log([1, 'x', true, undefined, null, {}, [], tf, Symbol(), 9n].map(tf).join(''));",
    // Negated and loose forms; literal on the left is NOT the fused shape
    // (Typeof lands as the K-fold operand) — must still agree.
    "const nn = (v) => typeof v !== 'number'; const lo = (v) => typeof v == 'string'; console.log(nn(1), nn('a'), lo('a'), lo(1), 'number' === typeof 5, 'x' === typeof 5);",
    // The literal on the left in branch position, every tag, both
    // polarities, loose and strict, over a local and over a dying temp.
    "function id(x) { return x; } function tl(v) { var r = ''; if ('number' === typeof v) r += 'n'; if ('string' == typeof v) r += 's'; if ('boolean' !== typeof v) r += 'B'; if ('undefined' != typeof v) r += 'U'; if ('object' === typeof id(v)) r += 'o'; if ('function' === typeof id(v)) r += 'f'; if ('symbol' === typeof v) r += 'y'; if ('bigint' !== typeof id(v)) r += 'G'; return r; } console.log([1, 's', true, undefined, null, {}, tl, Symbol.iterator, 10n].map(tl).join(' '));",
    // A flush before the fused branch (a lazy operand below it), and a
    // join between the typeof and the compare (must NOT fuse).
    "function g() { return 'number'; } function fl(a, v) { return [a, 'string' === typeof v ? 1 : 2, typeof v !== 'string' ? 3 : 4].join(''); } function jn(c, x) { if ((c ? g() : typeof x) === 'number') return 1; if ('number' === (c ? typeof x : g())) return 2; return 0; } console.log(fl('a', 's'), fl('b', 1), jn(true, 's'), jn(false, 's'), jn(false, 1), jn(true, 1));",
    // `!` of a constant (the minifier's `!0`/`!1`) in every position, and a
    // `!` whose operand comes from a join.
    "function f(c) { var t = !0, u = !1; var r = [t, u, !'', !'a', !null, !void 0, !0.5, !0n, !!0, !(c ? 0 : 1), !(c && 0)]; if (!0) r.push('a'); if (!1) r.push('b'); r.push(typeof !0, !0 === true, (!0) + 1); return r.join(','); } console.log(f(true), f(false)); function g() { return !0; } function h(o) { o.k = !1; return o.k; } console.log(g(), h({}));",
    // Sloppy `this` rebinding in the prologue: global, boxed primitive,
    // object; a strict function and an arrow leave it alone.
    "var G = this; function k() { return this === G ? 'g' : typeof this + Object.prototype.toString.call(this); } function s() { 'use strict'; return typeof this; } function a() { return (() => typeof this)(); } function C(v) { this.v = v; } console.log(k(), k.call(null), k.call(5), k.call('s'), k.call({}), s(), s.call(5), a.call(3), new C(4).v);",
    // Runs of strict compares against constants (ROp::Switch): a switch
    // with fallthrough, duplicates, a default in the middle and every kind
    // of case constant, over a value of every kind; `||`/`&&` chains; a
    // jump landing inside the run; a loop whose test is the run.
    "function sw(x) { switch (x) { case 0: return 'zero'; case 1: return 'one'; case 2: case 3: return 'two-three'; case 1: return 'dup'; case 255: return 'max'; case 256: return 'over'; case -1: return 'neg'; case 1.5: return 'frac'; case NaN: return 'nan'; case '1': return 's1'; case 'a': return 'sa'; case '': return 'empty'; default: return 'default'; case 7: return 'after'; } } function fall(x) { var r = ''; switch (x) { case 1: r += '1'; case 2: r += '2'; break; case 3: r += '3'; default: r += 'd'; case 4: r += '4'; } return r; } function ors(x) { return x === 1 || x === 2 || x === 'a' || x === 300 ? 'in' : 'out'; } function ands(x) { if (x !== 0 && x !== 1 && x !== 'b' && x !== 256) return 'none'; return 'some'; } function mid(c, x) { if ((c && x === 0) || x === 1 || x === 2 || x === 3) return 'y'; return 'n'; } function loop(x) { var n = 0; while (x !== 3 && x !== 4 && x !== 5 && n < 10) { x++; n++; } return n; } var calls = 0; var o = { valueOf: function () { calls++; return 1; } }; var vs = [0, -0, 1, 2, 3, 4, 7, 255, 256, 300, -1, 1.5, NaN, '0', '1', 'a', 'b', '', true, null, undefined, o, [1], 1n]; for (var i = 0; i < vs.length; i++) { var v = vs[i]; console.log(sw(v), fall(v), ors(v), ands(v), mid(true, v), mid(false, v), typeof v === 'number' ? loop(v) : '-'); } console.log(calls);",
    // A literal OUTSIDE the eight names stays a generic (false) compare.
    "const w = (v) => typeof v === 'Number' || typeof v === 'numbre'; console.log(w(1), w('Number'));",
    // typeof result flowing into a NON-branch consumer (no fusion: stored,
    // concatenated, returned).
    "const t = typeof 42; const u = t + '!'; console.log(t, u, (typeof 'a').length);",
    // typeof in a ternary chain (the mixed_helpers normalize shape).
    "function dis(v) { return typeof v === 'number' ? v + 1 : typeof v === 'string' ? v + '!' : 'other'; } console.log(dis(1), dis('a'), dis(true));",
    // typeof of an UNDECLARED global (LoadGlobalTypeof path, unfused).
    "console.log(typeof totally_undeclared === 'undefined', typeof totally_undeclared !== 'undefined');",
    // String building via += (rope path through op_add).
    "let sb2 = ''; for (let i = 0; i < 50; i++) sb2 += 'ab'; console.log(sb2.length, sb2.slice(0, 4), sb2.charCodeAt(99));",

    // ---- classes (no extends — those decline) ----
    "class Pt { constructor(x, y) { this.x = x; this.y = y; } dist() { return Math.abs(this.x) + Math.abs(this.y); } static of(x, y) { return new Pt(x, y); } get sum() { return this.x + this.y; } } const pt = Pt.of(-1, 4); console.log(pt.dist(), pt.sum);",

    // ---- decline boundaries: identical behavior via the stack tier ----
    "function* gg() { yield 1; yield 2; } console.log([...gg()].join(','));",
    "(async () => { const v = await Promise.resolve(41); console.log('await', v + 1); })();",
    "function ev() { let v = 3; return eval('v * 7'); } console.log(ev());",
    "with ({ wv: 5 }) { console.log(wv); }",

    // ---- try/catch/finally (register-mode handler machinery) ----
    // Plain catch, rethrow, nested handlers, error identity.
    "let tf1 = ''; try { tf1 += 'a'; throw new Error('x'); tf1 += 'never'; } catch (e) { tf1 += 'b' + e.message; } finally { tf1 += 'c'; } console.log(tf1);",
    "try { try { throw new TypeError('inner'); } catch (e) { throw new RangeError('re:' + e.message); } } catch (e) { console.log(e.constructor.name, e.message); }",
    "let nst = ''; try { try { nst += '1'; throw 'x'; } finally { nst += '2'; } } catch (e) { nst += '3' + e; } console.log(nst);",
    // finally runs on the normal path; completion value flows through.
    "function fn1() { try { return 'ret'; } finally { console.log('fin'); } } console.log(fn1());",
    // return-in-finally OVERRIDES the parked completion.
    "function fn2() { try { return 1; } finally { return 2; } } console.log(fn2());",
    "function fn3() { try { throw new Error('gone'); } finally { return 'swallowed'; } } console.log(fn3());",
    // break/continue crossing one and two finally regions (CompletionJump).
    "let bc = ''; for (let i = 0; i < 4; i++) { try { if (i === 2) break; if (i === 1) continue; bc += i; } finally { bc += 'f' + i; } } console.log(bc);",
    "let bc2 = ''; outer: for (let i = 0; i < 3; i++) { for (let j = 0; j < 3; j++) { try { if (j === 1) continue outer; bc2 += `${i}${j}`; } finally { bc2 += 'f'; } } } console.log(bc2);",
    // throw from a nested CALL caught by this frame's handler.
    "function boom() { throw new Error('deep'); } let ct2 = ''; try { boom(); } catch (e) { ct2 = 'caught ' + e.message; } console.log(ct2);",
    // catch binding shadowing + TDZ interaction inside catch.
    "let cb = 'outer'; try { throw 'in'; } catch (cb2) { let inner = cb2 + '!'; console.log(cb, inner); } console.log(cb);",
    // Exception value replaces mid-expression register state cleanly.
    "const trap = { get g() { throw 'mid'; } }; let ms = 0; try { ms = 1 + trap.g + 100; } catch (e) { ms = 'e:' + e; } console.log(ms);",
    // Conditional TDZ observed FROM catch code (conservative handler-entry set).
    "function ctz(f) { try { if (f) throw 'early'; } catch (e) { try { tv; console.log('init?'); } catch (e2) { console.log('tdz', e2.constructor.name); } } let tv = 1; return tv; } console.log(ctz(true));",
    // Deep finally chain unwinding a return.
    "function deep() { try { try { try { return 'r'; } finally { console.log('f1'); } } finally { console.log('f2'); } } finally { console.log('f3'); } } console.log(deep());",
    // while(true) whose ONLY exit crosses a finally (declines translation —
    // parked-jump-only label — and must behave identically on the stack tier).
    "function wt() { let n = 0; while (true) { try { n++; if (n > 2) break; } finally { n += 10; } } return n; } console.log(wt());",

    // ---- for-of / destructuring (iterator-close landing pads) ----
    "let fo3 = ''; for (const v of [10, 20, 30]) { fo3 += v + ','; } console.log(fo3);",
    "let fo4 = 0; for (const v of [1, 2, 3, 4, 5]) { if (v === 4) break; fo4 += v; } console.log(fo4);",
    // Custom iterator observes return() on break and NOT on exhaustion.
    "const seen = []; function mkIt(n) { let i = 0; return { [Symbol.iterator]() { return this; }, next() { return { value: i, done: i++ >= n }; }, return(v) { seen.push('ret@' + i); return { done: true }; } }; } for (const v of mkIt(3)) {} for (const v of mkIt(9)) { if (v === 1) break; } console.log(seen.join('|'));",
    // Iterator return() that THROWS during a break (spec: propagates).
    "const badRet = { [Symbol.iterator]() { let i = 0; return { next: () => ({ value: i++, done: false }), return() { throw new Error('badret'); } }; } }; try { for (const v of badRet) { if (v === 1) break; } } catch (e) { console.log('close', e.message); }",
    // Iterator return() error is SUPPRESSED when the body threw.
    "const badRet2 = { [Symbol.iterator]() { let i = 0; return { next: () => ({ value: i++, done: false }), return() { throw new Error('masked'); } }; } }; try { for (const v of badRet2) { if (v === 1) throw new Error('body'); } } catch (e) { console.log('won', e.message); }",
    // next() throwing mid-loop (no close on next-throw, per spec).
    "const badNext = { [Symbol.iterator]() { let i = 0; return { next() { if (i === 2) throw new Error('next!'); return { value: i++, done: false }; } }; } }; let bn = 0; try { for (const v of badNext) bn += v; } catch (e) { console.log(bn, e.message); }",
    // Array destructuring: holes, defaults, rest, iterator close.
    "const [d3, , d4 = 7, ...dr] = [1, 2, undefined, 4, 5]; console.log(d3, d4, dr.join('+'));",
    "function swapd(a, b) { [a, b] = [b, a]; return a + '/' + b; } console.log(swapd(1, 2));",
    // Nested destructuring in for-of over entries (the idiomatic shape).
    "const m = { x: 1, y: 2 }; let ent = ''; for (const [k, v] of Object.entries(m)) ent += k + '=' + v + ';'; console.log(ent);",
    // String iteration (surrogate pairs stay whole).
    "let si = []; for (const ch of 'a\u{1F600}b') si.push(ch.length); console.log(si.join(','));",
    // for-of over a Map/Set (native iterators through the reg frame).
    "const mp = new Map([[1, 'a'], [2, 'b']]); let mo = ''; for (const [k, v] of mp) mo += k + v; const st2 = new Set([3, 4]); for (const v of st2) mo += v; console.log(mo);",

    // ---- mixed tiers: throws crossing reg/stack frames ----
    // reg frame throws → stack frame (try) catches.
    "function thrower() { return missing_in_reg_frame; } function catcher() { try { return thrower(); } catch (e) { return 'caught ' + e.constructor.name; } } console.log(catcher());",
    // stack frame (for-of) calls reg callbacks.
    "function cb(x) { return x * 3; } let mt = 0; for (const v of [1, 2].map(cb)) mt += v; console.log(mt);",
    // Await-free async function: runs whole through the register tier and
    // resolves its promise from the returned value.
    "async function af(n) { return n * 2; } af(21).then(v => console.log('async', v));",
    "async function ar() { throw new Error('rej'); } ar().catch(e => console.log('rejected', e.message));",

    // ---- misc semantics the shuffles must preserve ----
    // Assignment result values (SetProp/SetElem push the VALUE).
    "const rv = {}; console.log(rv.a = 5, rv['b'] = 6, (rv.c = 7) + 1);",
    // JSON round-trip through native calls from reg frames.
    "console.log(JSON.stringify(JSON.parse('{\"a\":[1,2,{\"b\":null}]}')));",
    // getter/setter defined via literal then hit through IC sites.
    "let gs = 0; const gso = { get v() { return ++gs; }, set v(x) { gs = x; } }; gso.v; gso.v; gso.v = 10; console.log(gso.v);",
    // Number formatting edge cases through ToString sites.
    "console.log(`${-0} ${1e21} ${0.1 + 0.2} ${2 ** 53}`);",
    // ---- switch: the discriminant is a temp, so jumps may leave freely ----
    "function sc(x) { let log = ''; for (let i = 0; i < 4; i++) { switch (x + i) { case 1: log += 'a'; continue; case 2: log += 'b'; break; case 3: log += 'c'; default: log += 'd'; } log += '.'; } return log; } console.log(sc(0), sc(1), sc(5));",
    "function sl(x) { let a = ''; outer: { switch (x) { case 1: a += 'one'; break outer; case 2: a += 'two'; default: a += 'dflt'; } a += '+tail'; } return a; } console.log(sl(1), sl(2), sl(3));",
    "function nest(x, y) { let r = ''; l: for (let i = 0; i < 3; i++) { switch (x) { case 0: switch (y + i) { case 1: r += 'p'; continue l; case 2: r += 'q'; break l; } r += 'r'; break; default: r += 's'; } r += '|'; } return r; } console.log(nest(0, 0), nest(0, 5), nest(1, 0));",
    "function sw(v) { switch (typeof v) { case 'number': return v + 1; case 'string': return v + '!'; } return null; } console.log(sw(1), sw('a'), sw(true));",
    "function side() { let n = 0; const d = () => ++n; switch (d()) { case d(): return 'no' + n; case 1: return 'yes' + n; } return 'none' + n; } console.log(side());",
    "function* sg(x) { switch (x) { case 1: yield 'a'; case 2: yield 'b'; break; default: yield 'c'; } yield 'end'; } console.log([...sg(1)].join(), [...sg(2)].join(), [...sg(9)].join());",
    "function st(x) { let log = ''; for (let i = 0; i < 3; i++) { try { switch (x + i) { case 1: continue; case 2: throw new Error('two'); } log += 'n'; } catch (e) { log += 'c'; } finally { log += 'f'; } } return log; } console.log(st(0), st(1));",
    "function ts(x) { let log = ''; for (let i = 0; i < 3; i++) { switch (x) { case 1: try { if (i === 1) continue; log += 't'; } finally { log += 'f'; } break; default: log += 'd'; } log += '.'; } return log; } console.log(ts(1), ts(2));",
    // ---- try/catch/finally: the exception is parked before the catch body's handler ----
    "function t1(f) { let log = ''; try { f(); log += 'ok'; } catch (e) { log += 'c:' + e; } finally { log += ' f'; } return log; } console.log(t1(() => 1), t1(() => { throw 'x'; }));",
    "function t2() { try { throw 1; } catch { return 'caught'; } finally { console.log('fin'); } } console.log(t2());",
    "function t3() { try { throw { a: 1, b: [2, 3] }; } catch ({ a, b: [, c] }) { return a + c; } finally { console.log('fin3'); } } console.log(t3());",
    "function t4() { try { try { throw 'in'; } catch (e) { throw e + '+re'; } finally { console.log('inner fin'); } } catch (e2) { return e2; } finally { console.log('outer fin'); } } console.log(t4());",
    "function t5() { let log = ''; for (let i = 0; i < 4; i++) { try { if (i === 1) throw i; log += 't' + i; } catch (e) { log += 'c' + e; if (e === 1) continue; } finally { log += 'f'; if (i === 2) break; } log += '.'; } return log; } console.log(t5());",
    "function t6() { try { return 'try'; } catch (e) { return 'catch'; } finally { console.log('f6'); } } function t7() { try { throw 0; } catch (e) { return 'catch'; } finally { return 'finally'; } } console.log(t6(), t7());",
    "function t8() { let e = 'outer'; try { throw 'inner'; } catch (e) { e += '!'; console.log(e); } finally { console.log(e); } return e; } console.log(t8());",
    "function t9(f) { try { f(); } catch (err) { try { throw err + 1; } catch (err2) { return err2; } finally { console.log('nested'); } } finally { console.log('done'); } return 'none'; } console.log(t9(() => { throw 1; }), t9(() => 0));",
];

#[test]
fn register_tier_preserves_observable_behavior() {
    for (n, src) in CORPUS.iter().enumerate() {
        let baseline = run(src, false);
        let got = run(src, true);
        assert_eq!(
            baseline, got,
            "register tier changed behavior for corpus[{n}]:\n  {src}\n  baseline={baseline:?}\n  got={got:?}"
        );
    }
}

/// Deep recursion through register frames must raise the exact spec
/// RangeError at the same depth as the stack tier (the `call_depth` guard is
/// shared), and recover cleanly.
#[test]
fn reg_depth_overflow_matches_stack() {
    std::thread::Builder::new()
        .stack_size(32 * 1024 * 1024)
        .spawn(|| {
            let src = "function rec(n) { return n <= 0 ? 0 : 1 + rec(n - 1); } \
                 try { console.log(rec(1000)); } catch (e) { console.log('deep', e.constructor.name); } \
                 console.log(rec(10));";
            let mut outs = Vec::new();
            for regs in [true, false] {
                let proto = Rc::new(compile_script_regs(src, regs).expect("compiles"));
                let mut engine = Engine::new();
                engine.vm.max_call_depth = 64;
                let func = engine.vm.make_closure(proto, Vec::new());
                let res = engine.vm.call(Value::Object(func), Value::Undefined, &[]);
                assert!(res.is_ok(), "caught in-script (regs={regs})");
                outs.push(engine.console().to_vec());
            }
            assert_eq!(outs[0], outs[1], "depth overflow diverged");
            assert_eq!(outs[0][0], "deep RangeError");
        })
        .expect("spawns")
        .join()
        .expect("no panic");
}

/// An installed op budget must keep per-stack-op accounting EXACT. The
/// register tier now runs UNDER the budget (`RegProto::costs` charges each
/// register op its exact stack-op units), so a budgeted run terminates with
/// the same uncatchable RangeError and the same drain on both compiles —
/// including for call-heavy programs whose callees carry register programs.
#[test]
fn op_budget_stays_exact_with_reg_protos() {
    let src =
        "function work(n) { let s = 0; for (let i = 0; i < n; i++) s += helper(i); return s; } \
               function helper(i) { return i % 3; } \
               let t = 0; while (true) { t = work(100) + t; }";
    for regs in [true, false] {
        let proto = Rc::new(compile_script_regs(src, regs).expect("compiles"));
        let mut engine = Engine::new();
        engine.vm.op_budget = Some(200_000);
        let func = engine.vm.make_closure(proto, Vec::new());
        let res = engine.vm.call(Value::Object(func), Value::Undefined, &[]);
        let err = res.expect_err("budget must trip");
        let msg = engine.vm.error_to_string(&err);
        assert!(
            msg.contains("execution budget exceeded"),
            "unexpected error (regs={regs}): {msg}"
        );
        // Identical budget consumption on both compiles: the remaining
        // budget after the abort must match exactly.
        assert_eq!(engine.vm.op_budget, Some(0), "budget drained (regs={regs})");
    }
}

/// THE budget gate for the register tier: for EVERY budget value from 0 to
/// past the program's total cost, a budgeted run must be observably
/// IDENTICAL on both compiles — same console output, same completion
/// (success or error message), same remaining budget. This pins both the
/// exact-drain property (completed runs, the tail of the sweep) and the
/// exhaustion BOUNDARY: the uncatchable throw fires between the same two
/// observable effects on both tiers, including inside the fused
/// `Dup; GetProp; Swap` method-call window, whose logging getter must run
/// iff the stack tier's per-op check would have reached the `GetProp` —
/// even when the budget dies exactly at the window's trailing `Swap`.
#[test]
fn op_budget_sweep_differential() {
    let src = r#"
        function tag(x) { console.log("t" + x); return x; }
        const o = {
            n: 40,
            get m() { console.log("getter"); return function () { return this.n; }; },
        };
        let s = 0;
        for (let i = 0; i < 4; i++) {
            s += i % 2 ? tag(i) : i;
            console.log("i" + i + ":" + s);
        }
        s += o.m();
        // Direct calls whose arguments are bound without running the
        // parameter loads: their units are charged in one step, and a
        // budget that cannot cover them must die inside the callee exactly
        // where the stack tier's does (short, exact and surplus arity).
        function add3(a, b, c) { return a + b + (c === undefined ? 1 : c); }
        s += add3(1, 2);
        s += add3(1, 2, 3);
        s += add3(1, 2, 3, tag(9));
        const t = s > 3 ? "hi" : "lo";
        try { null.x; } catch (e) { console.log("caught"); }
        console.log("end:" + t + s);
    "#;
    let protos = [
        Rc::new(compile_script_regs(src, false).expect("compiles")),
        Rc::new(compile_script_regs(src, true).expect("compiles")),
    ];
    let run_budgeted = |proto: &Rc<FuncProto>, k: u64| {
        let mut engine = Engine::new();
        engine.vm.op_budget = Some(k);
        let func = engine.vm.make_closure(proto.clone(), Vec::new());
        let res = engine.vm.call(Value::Object(func), Value::Undefined, &[]);
        let err = match res {
            Ok(_) => String::new(),
            Err(e) => engine.vm.error_to_string(&e),
        };
        (engine.console().to_vec(), err, engine.vm.op_budget)
    };
    // Total cost measured on the stack tier; the sweep's tail (k >= total)
    // asserts completed runs drain identically.
    let big = 1_000_000u64;
    let (_, err, left) = run_budgeted(&protos[0], big);
    assert!(err.is_empty(), "must complete under a large budget: {err}");
    let total = big - left.expect("budget still installed");
    assert!(total > 50 && total < 10_000, "sane sweep bound: {total}");
    for k in 0..=total + 2 {
        let stack = run_budgeted(&protos[0], k);
        let reg = run_budgeted(&protos[1], k);
        assert_eq!(stack, reg, "budget {k} diverged");
    }
}

/// The fused typeof branch charges what the stack tier charges for the
/// `typeof`, the constant and the compare-and-branch, at the same point: a
/// full sweep of every budget from 0 to completion over both operand orders,
/// a branch that needs a flush before it, and a join between the `typeof`
/// and the compare (where the fusion must not apply).
#[test]
fn typeof_branch_budget_sweep() {
    let src = r#"
        function tag(v) { console.log("t:" + v); return v; }
        function a(v) { if (typeof v === "number") return "n"; if ("string" === typeof v) return "s"; return "?"; }
        function b(v, w) { return tag(w) + ("function" !== typeof v ? "x" : "f") + (typeof tag(v) == "object" ? "o" : "p"); }
        function c(k, v) { if ((k ? tag("number") : typeof v) === "number") return 1; return 0; }
        const vals = [1, "s", null, tag, undefined];
        for (let i = 0; i < vals.length; i++) {
            console.log(a(vals[i]) + b(vals[i], i) + c(i % 2, vals[i]));
        }
    "#;
    let protos = [
        Rc::new(compile_script_regs(src, false).expect("compiles")),
        Rc::new(compile_script_regs(src, true).expect("compiles")),
    ];
    let run_budgeted = |proto: &Rc<FuncProto>, k: u64| {
        let mut engine = Engine::new();
        engine.vm.op_budget = Some(k);
        let func = engine.vm.make_closure(proto.clone(), Vec::new());
        let res = engine.vm.call(Value::Object(func), Value::Undefined, &[]);
        let err = match res {
            Ok(_) => String::new(),
            Err(e) => engine.vm.error_to_string(&e),
        };
        (engine.console().to_vec(), err, engine.vm.op_budget)
    };
    let big = 1_000_000u64;
    let (out, err, left) = run_budgeted(&protos[0], big);
    assert!(err.is_empty(), "must complete under a large budget: {err}");
    assert_eq!(out.len(), 5 + 5 * 2 + 2, "{out:?}");
    let total = big - left.expect("budget still installed");
    assert!(total > 50 && total < 10_000, "sane sweep bound: {total}");
    for k in 0..=total + 2 {
        let stack = run_budgeted(&protos[0], k);
        let reg = run_budgeted(&protos[1], k);
        assert_eq!(stack, reg, "budget {k} diverged");
    }
}

/// A run of compares decided by one table lookup charges, for each
/// outcome, exactly the compares the stack tier executes to reach it: a
/// full sweep of every budget from 0 to completion over a switch (matched
/// early, late, by a string, not at all), an `||` chain and a run entered
/// in the middle.
#[test]
fn compare_run_budget_sweep() {
    use chidori_js::reg::ROp;
    let src = r#"
        function tag(v) { console.log("t:" + v); return v; }
        function sw(x) {
            switch (x) {
                case 0: return tag("zero");
                case 1: return tag("one");
                case 2:
                case 3: return tag("two-three");
                case "a": return tag("sa");
                case 300: return tag("big");
                default: return tag("default");
            }
        }
        function ors(x) { return x === 1 || x === 2 || x === "a" || x === 300 ? tag("in") : tag("out"); }
        function mid(c, x) { if ((c && x === 0) || x === 1 || x === 2 || x === 3) return tag("y"); return tag("n"); }
        const vals = [0, 3, "a", 300, null, 1.5, "zz"];
        for (let i = 0; i < vals.length; i++) {
            console.log(sw(vals[i]) + ors(vals[i]) + mid(i % 2, vals[i]));
        }
    "#;
    let protos = [
        Rc::new(compile_script_regs(src, false).expect("compiles")),
        Rc::new(compile_script_regs(src, true).expect("compiles")),
    ];
    let mut tables = 0;
    walk_protos(&protos[1], &mut |p| {
        if let Some(reg) = &p.reg {
            let n = reg
                .code
                .iter()
                .filter(|op| matches!(op, ROp::Switch { .. }))
                .count();
            assert_eq!(n, reg.switches.len());
            tables += n;
        }
    });
    assert_eq!(tables, 3, "each of the three runs is one table");
    let run_budgeted = |proto: &Rc<FuncProto>, k: u64| {
        let mut engine = Engine::new();
        engine.vm.op_budget = Some(k);
        let func = engine.vm.make_closure(proto.clone(), Vec::new());
        let res = engine.vm.call(Value::Object(func), Value::Undefined, &[]);
        let err = match res {
            Ok(_) => String::new(),
            Err(e) => engine.vm.error_to_string(&e),
        };
        (engine.console().to_vec(), err, engine.vm.op_budget)
    };
    let big = 1_000_000u64;
    let (out, err, left) = run_budgeted(&protos[0], big);
    assert!(err.is_empty(), "must complete under a large budget: {err}");
    assert_eq!(out.len(), 7 * 4, "{out:?}");
    let total = big - left.expect("budget still installed");
    assert!(total > 50 && total < 10_000, "sane sweep bound: {total}");
    for k in 0..=total + 2 {
        let stack = run_budgeted(&protos[0], k);
        let reg = run_budgeted(&protos[1], k);
        assert_eq!(stack, reg, "budget {k} diverged");
    }
}

/// Two compares are not worth a table, and a loose compare or a compare
/// against anything but a number or string constant never joins a run.
#[test]
fn compare_runs_that_stay_compares() {
    use chidori_js::reg::ROp;
    let count = |src: &str| {
        let proto = compile_script_regs(src, true).expect("compiles");
        let mut n = 0;
        walk_protos(&proto, &mut |p| {
            if let Some(reg) = &p.reg {
                n += reg
                    .code
                    .iter()
                    .filter(|op| matches!(op, ROp::Switch { .. }))
                    .count();
            }
        });
        n
    };
    let chain = |cmp: &str, ks: [&str; 4]| {
        format!(
            "function f(x, y) {{ return x {cmp} {} || x {cmp} {} || x {cmp} {} || x {cmp} {} ? 1 : 0; }}",
            ks[0], ks[1], ks[2], ks[3]
        )
    };
    // The last compare of an `||` test branches the other way, so four
    // compares make a run of three.
    assert_eq!(count(&chain("===", ["1", "2", "3", "4"])), 1);
    assert_eq!(count(&chain("===", ["'a'", "2", "'c'", "4"])), 1);
    assert_eq!(
        count("function f(x) { return x === 1 || x === 2 || x === 3 ? 1 : 0; }"),
        0
    );
    assert_eq!(count(&chain("==", ["1", "2", "3", "4"])), 0);
    assert_eq!(count(&chain("<", ["1", "2", "3", "4"])), 0);
    assert_eq!(count(&chain("===", ["true", "false", "null", "void 0"])), 0);
    assert_eq!(count(&chain("===", ["1n", "2n", "3n", "4n"])), 0);
    assert_eq!(
        count("function f(x, y) { return x === 1 || y === 2 || x === 3 || x === 4 ? 1 : 0; }"),
        0
    );
    assert_eq!(
        count("function f(x) { switch (x) { case 1: return 'a'; case 'b': return 'b'; case 3: return 'c'; } }"),
        1
    );
}

/// Budget differential over the WHOLE corpus at strategic budget values
/// (start, midpoints, and the exhaustion/completion boundary): every
/// translated op shape must charge exactly. A full 0..=total sweep per
/// program would dominate CI time; the boundary probes catch per-op cost
/// errors (they shift `total`) and the midpoints catch divergent
/// exhaustion behavior.
#[test]
fn op_budget_corpus_differential() {
    for src in CORPUS {
        let protos = [
            Rc::new(compile_script_regs(src, false).expect("compiles")),
            Rc::new(compile_script_regs(src, true).expect("compiles")),
        ];
        let run_budgeted = |proto: &Rc<FuncProto>, k: u64| {
            let mut engine = Engine::new();
            engine.vm.op_budget = Some(k);
            let func = engine.vm.make_closure(proto.clone(), Vec::new());
            let res = engine.vm.call(Value::Object(func), Value::Undefined, &[]);
            let _ = engine.vm.run_jobs_until_blocked();
            let err = match res {
                Ok(_) => String::new(),
                Err(e) => engine.vm.error_to_string(&e),
            };
            (engine.console().to_vec(), err, engine.vm.op_budget)
        };
        let big = 50_000_000u64;
        let (_, _, left) = run_budgeted(&protos[0], big);
        let total = big - left.expect("budget still installed");
        let mut probes = vec![0, 1, 2, total / 3, total / 2, 2 * total / 3];
        for d in 0..=4 {
            probes.push((total + 2).saturating_sub(d));
        }
        probes.sort_unstable();
        probes.dedup();
        for k in probes {
            let stack = run_budgeted(&protos[0], k);
            let reg = run_budgeted(&protos[1], k);
            assert_eq!(stack, reg, "budget {k} diverged on: {src}");
        }
    }
}

fn walk_protos(p: &FuncProto, f: &mut impl FnMut(&FuncProto)) {
    f(p);
    for c in &p.consts {
        if let Const::Func(nested) = c {
            walk_protos(nested, f);
        }
    }
}

/// The typeof-dispatch idiom compiles to the fused [`chidori_js::reg::ROp::TypeofBr`]
/// (no typeof string materialized, no compare) — and near-miss shapes do not.
#[test]
fn typeof_branches_fuse() {
    use chidori_js::reg::ROp;
    fn count_ops(p: &FuncProto, pred: &dyn Fn(&ROp) -> bool) -> usize {
        let mut n = 0;
        walk_protos(p, &mut |p| {
            if let Some(reg) = &p.reg {
                n += reg.code.iter().filter(|op| pred(op)).count();
            }
        });
        n
    }
    // The mixed_helpers normalize shape: both dispatches fuse.
    let proto = compile_script_regs(
        "function f(v) { if (typeof v === 'number') return 1; else if (typeof v !== 'string') return 2; return 3; }",
        true,
    )
    .expect("compiles");
    assert_eq!(
        count_ops(&proto, &|op| matches!(op, ROp::TypeofBr { .. })),
        2,
        "typeof-dispatch branches must fuse to TypeofBr"
    );
    // A literal outside the eight names must NOT fuse (generic compare).
    let proto = compile_script_regs(
        "function g(v) { if (typeof v === 'Number') return 1; return 2; }",
        true,
    )
    .expect("compiles");
    assert_eq!(
        count_ops(&proto, &|op| matches!(op, ROp::TypeofBr { .. })),
        0,
        "non-typeof-name literals must stay generic"
    );
    // The literal written first, as minifiers emit it, fuses the same way;
    // and with nothing to flush before the branch, the branch stands where
    // the `typeof` op stood, with no budget landing left behind.
    let proto = compile_script_regs(
        "function m(v) { if ('function' === typeof v) return 1; if ('object' != typeof v) return 2; return 3; }",
        true,
    )
    .expect("compiles");
    assert_eq!(
        count_ops(&proto, &|op| matches!(op, ROp::TypeofBr { .. })),
        2,
        "a typeof compare with the literal on the left must fuse"
    );
    assert_eq!(
        count_ops(&proto, &|op| matches!(
            op,
            ROp::Charge | ROp::Unary { .. } | ROp::CmpBrK { .. }
        )),
        0,
        "the fused branch replaces the typeof op outright"
    );
    // An ordering compare is not a type test, on either side.
    let proto = compile_script_regs(
        "function o(v) { if ('number' < typeof v) return 1; if (typeof v >= 'object') return 2; return 3; }",
        true,
    )
    .expect("compiles");
    assert_eq!(
        count_ops(&proto, &|op| matches!(op, ROp::TypeofBr { .. })),
        0,
        "ordering compares against a typeof name stay generic"
    );
    // The operand is a DYING TEMP (a call result), not a local: the
    // fused-away `Unary` read it through the take-aware `rd!`, so its `src`
    // carried `TAKE`. `TypeofBr` tests by reference and indexes the field
    // raw, so the bit must be stripped when it is transplanted — leaving it
    // on indexed past the register file and panicked at runtime. The shape
    // above can't catch this: a parameter is a `Local`, never taken.
    let proto = compile_script_regs(
        "function h(v) { function id(x) { return x; } if (typeof id(v) === 'number') return 1; return 2; }",
        true,
    )
    .expect("compiles");
    assert_eq!(
        count_ops(&proto, &|op| matches!(op, ROp::TypeofBr { .. })),
        1,
        "a typeof over a temp operand must still fuse"
    );
    assert_eq!(
        count_ops(&proto, &|op| matches!(
            op,
            ROp::TypeofBr { src, .. } if src & chidori_js::reg::TAKE != 0
        )),
        0,
        "TypeofBr.src is read raw, so it must never carry the TAKE bit"
    );
}

/// Structural pins: the canonical shapes MUST carry register programs, and
/// the excluded shapes must NOT — so coverage can't silently evaporate.
#[test]
fn structural_translation_pins() {
    // Must translate: plain functions with calls, property access, loops
    // over cells, closures, object literals, for-in, method calls, and (round
    // 2) try/catch/finally, for-of, and array destructuring. Each pin names
    // the function that must carry a register program — the top-level script
    // proto almost always translates, so an any-function check would be
    // vacuous.
    for (name, needle, src) in [
        ("props+calls", "f", "function f(o) { o.a = 1; return f2(o.a + o.b); } function f2(x) { return x * 2; } f({ b: 1 });"),
        ("method call", "m", "function m(a) { return a.slice(1).concat(9).length; } m([1, 2, 3]);"),
        ("closure", "mk", "function mk(x) { return (y) => x + y; } mk(1)(2);"),
        ("for-in", "fi", "function fi(o) { let s = ''; for (const k in o) s += k; return s; } fi({ a: 1 });"),
        ("obj literal", "ol", "function ol() { return { a: 1, m() { return 2; }, get g() { return 3; } }; } ol();"),
        ("ternary+logic", "tl", "function tl(a, b) { return (a ?? b) ? a && b : a || b; } tl(1, 2);"),
        ("try/catch", "tc", "function tc() { try { return this.x; } catch (e) { return 2; } } tc();"),
        ("try/finally", "tf", "function tf(f) { try { return f(); } finally { console.log('x'); } } tf(() => 1);"),
        ("for-of", "fo", "function fo(a) { let s = 0; for (const v of a) s += v; return s; } fo([1]);"),
        // Shapes that used to leave a value on the operand stack across a
        // jump (the switch discriminant, the caught exception) and so
        // failed the translator's one-depth-per-join check.
        ("switch+continue", "sc", "function sc(x) { for (let i = 0; i < 3; i++) { switch (x) { case 1: continue; case 2: return 5; } x++; } return x; } sc(0);"),
        ("switch+labelled break", "sl", "function sl(x) { let a; e: { switch (x) { case 1: a = 1; break e; default: a = 2; } a += 10; } return a; } sl(1);"),
        ("try/catch/finally", "tcf", "function tcf(f) { try { f(); } catch (e) { f(e); } finally { f(1); } return 3; } tcf(() => 1);"),
        ("destructuring", "ad", "function ad(a) { const [x, , y = 9] = a; return x + y; } ad([1, 2]);"),
    ] {
        let proto = compile_script(src).expect("compiles");
        let mut found = false;
        walk_protos(&proto, &mut |p| {
            if p.name == needle && p.reg.is_some() {
                found = true;
            }
        });
        assert!(found, "{name}: `{needle}` must carry a register program:\n{src}");
    }
    // Loop-KERNELIZED functions now translate too (§6.10.2 embedding): the
    // register program carries `ROp::LoopKernel` + its fallback twin, and
    // kernel exits resume at mapped register pcs. Bail-capable kernels
    // (element access) must also publish a resume map.
    for (name, needle, src, want_resumes) in [
        (
            "numeric kernel",
            "k",
            "function k(n) { let s = 0; for (let i = 0; i < n; i++) s += i * 2; return s; } k(3);",
            false,
        ),
        (
            "array kernel",
            "ka",
            "function ka(a) { let s = 0; for (let i = 0; i < a.length; i++) s += a[i]; return s; } ka([1, 2, 3]);",
            true,
        ),
        (
            "kernel nested in for-of",
            "kf",
            "function kf(rows) { let t = 0; for (const r of rows) { let s = 0; for (let i = 0; i < r.length; i++) s += r[i]; t += s; } return t; } kf([[1, 2], [3]]);",
            true,
        ),
    ] {
        let proto = compile_script(src).expect("compiles");
        let mut ok = false;
        walk_protos(&proto, &mut |p| {
            if p.name == needle {
                assert!(
                    !p.kernels.is_empty(),
                    "{name}: `{needle}` should have kernelized:
{src}"
                );
                let Some(reg) = &p.reg else {
                    panic!("{name}: `{needle}` must carry a register program:
{src}");
                };
                let probes = reg
                    .code
                    .iter()
                    .filter(|o| matches!(o, chidori_js::reg::ROp::LoopKernel { .. }))
                    .count();
                assert_eq!(
                    probes,
                    p.kernels.len(),
                    "{name}: every kernel embeds exactly one ROp::LoopKernel"
                );
                if want_resumes {
                    assert!(
                        !reg.kernel_resume.is_empty(),
                        "{name}: bail-capable kernel must publish a resume map"
                    );
                }
                ok = true;
            }
        });
        assert!(ok, "{name}: `{needle}` not found:
{src}");
    }
    // Must NOT translate: with, direct eval, generators (async ones too),
    // `using` declarations, and super class wiring.
    for (name, needle, src) in [
        (
            "with",
            "w",
            "function w(o) { with (o) { return v; } } w({ v: 1 });",
        ),
        (
            "eval",
            "ev",
            "function ev() { let v = 1; return eval('v'); } ev();",
        ),
        ("generator", "g", "function* g() { yield 1; } [...g()];"),
        (
            "async generator",
            "ag",
            "async function* ag() { yield await 1; } ag().next();",
        ),
        (
            "extends",
            "D",
            "class B0 {} class D extends B0 { constructor() { super(); } } new D();",
        ),
    ] {
        let proto = compile_script(src).expect("compiles");
        walk_protos(&proto, &mut |p| {
            if p.name == needle {
                assert!(
                    p.reg.is_none(),
                    "{name}: `{needle}` must DECLINE register translation:\n{src}"
                );
            }
        });
    }
    // A function-kernel comparator still carries a register program too:
    // the kernel guard declining (e.g. non-Number args) falls back to the
    // register tier, not the stack loop.
    let proto = compile_script("[3, 1].sort((a, b) => a - b);").expect("compiles");
    let mut both = false;
    walk_protos(&proto, &mut |p| {
        if p.fn_kernel.is_some() && p.reg.is_some() {
            both = true;
        }
    });
    assert!(
        both,
        "fn-kernel callee should also carry a register program"
    );
}

/// Deterministic fuzz: generate random whole programs — mixed-type
/// arithmetic, property get/set on shared objects, nested helper calls,
/// ternaries and short-circuits, string building, occasional for-in and
/// dynamic element traffic — and require reg-on/off equivalence on every
/// one. Unlike the kernel fuzz (numeric loops), this exercises the
/// whole-body translation: virtual-stack shuffles, IC sites, the call
/// paths, and the TDZ dataflow.
#[test]
fn reg_fuzz_differential() {
    // Tiny LCG — the test must be deterministic (fixed seed, no host RNG).
    let mut state: u64 = 0x9E3779B97F4A7C15;
    let mut rnd = move |n: u64| -> u64 {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (state >> 33) % n
    };

    for case in 0..300 {
        let nvars = 2 + rnd(3) as usize;
        let mut body = String::new();
        let stmts = 2 + rnd(6);
        for _ in 0..stmts {
            let v = rnd(nvars as u64);
            let w = rnd(nvars as u64);
            let ops = ["+", "-", "*", "%", "|", "^"];
            let op = ops[rnd(ops.len() as u64) as usize];
            match rnd(10) {
                0 => body.push_str(&format!("v{v} = v{v} {op} v{w};\n")),
                1 => body.push_str(&format!("o.p{v} = v{w} {op} i;\n")),
                2 => body.push_str(&format!("v{v} = (o.p{w} ?? 0) {op} 2;\n")),
                3 => body.push_str(&format!("v{v} = helper(v{w}, i) {op} 1;\n")),
                4 => body.push_str(&format!("v{v} = i % 2 ? v{w} : o.m(v{v});\n")),
                5 => body.push_str(&format!("s += '' + v{v} + ',';\n")),
                6 => body.push_str(&format!("arr[i % arr.length] = v{v};\n")),
                7 => body.push_str(&format!("v{v} = arr[(i + {w}) % arr.length] {op} v{v};\n")),
                8 => {
                    let cmps = ["<", "<=", ">", ">=", "===", "!=="];
                    let c = cmps[rnd(6) as usize];
                    body.push_str(&format!(
                        "if (v{v} {c} v{w}) {{ v{v} = v{w} {op} 3; }} else {{ o.p{w} = v{v}; }}\n"
                    ));
                }
                _ => body.push_str(&format!("v{v} = (v{v} {op} 5) || v{w};\n")),
            }
        }
        if case % 7 == 0 {
            body.push_str("for (const k in o) { s += k; break; }\n");
        }
        if case % 11 == 0 {
            body.push_str("if (i === 3) continue;\n");
        }
        if case % 13 == 0 {
            let v = rnd(nvars as u64);
            body.push_str(&format!("v{v} = 'poison' + i;\n"));
        }
        if case % 5 == 0 {
            let v = rnd(nvars as u64);
            body.push_str(&format!("v{v} = mk(v{v})();\n"));
        }
        // Handler machinery: try/catch/finally around mixed statements,
        // throws caught in-loop, for-of with early exits.
        if case % 3 == 1 {
            let v = rnd(nvars as u64);
            match rnd(4) {
                0 => body.push_str(&format!(
                    "try {{ if (i === 5) throw v{v}; v{v} += 1; }} catch (e) {{ v{v} = ('' + e).length; }}\n"
                )),
                1 => body.push_str(&format!(
                    "try {{ v{v} = helper(v{v}, i); }} finally {{ s += 'f'; }}\n"
                )),
                2 => body.push_str(&format!(
                    "for (const q of arr) {{ v{v} = (v{v} | 0) + (q | 0); if (q === 6) break; }}\n"
                )),
                _ => body.push_str(&format!(
                    "try {{ try {{ if (v{v} > 20) throw 'deep'; }} finally {{ s += 'g'; }} }} catch (e) {{ v{v} = 0; }}\n"
                )),
            }
        }
        let decls: Vec<String> = (0..nvars)
            .map(|v| format!("let v{v} = {};", [0, 1, -1, 42][v % 4]))
            .collect();
        let prints: Vec<String> = (0..nvars).map(|v| format!("v{v}")).collect();
        let src = format!(
            "function helper(a, b) {{ return a % 7 + b; }}\n\
             function mk(x) {{ return () => (x | 0) + 1; }}\n\
             const o = {{ p0: 1, p1: 2, p2: 3, m(x) {{ return (x | 0) - 1; }} }};\n\
             const arr = [2, 4, 6, 8];\n\
             let s = '';\n\
             {}\nfor (let i = 0; i < 12; i++) {{\n{body}}}\n\
             console.log({}, s, JSON.stringify(o), arr.join('|'));",
            decls.join(" "),
            prints.join(", ")
        );
        let with = run(&src, true);
        let without = run(&src, false);
        assert_eq!(with, without, "fuzz case {case} diverged:\n{src}");
    }
}

/// The register translator's own corpus-independent invariants: the
/// top-level script of every corpus entry either translates or declines,
/// and translated programs never carry a zero-length code vector.
#[test]
fn translated_programs_are_wellformed() {
    for src in CORPUS {
        let proto = compile_script_regs(src, true).expect("compiles");
        walk_protos(&proto, &mut |p| {
            if let Some(reg) = &p.reg {
                assert!(!reg.code.is_empty(), "empty register program:\n{src}");
                assert!(
                    reg.num_regs as u32 >= p.num_locals,
                    "register file smaller than locals:\n{src}"
                );
            }
        });
    }
}

/// A function that needs more registers than the interpreter's fixed
/// register window stays on the stack tier and behaves the same; one just
/// inside the window still runs on the register tier.
#[test]
fn functions_larger_than_the_register_window_stay_on_the_stack_tier() {
    fn program(locals: usize) -> String {
        let decls: String = (0..locals)
            .map(|i| format!("let v{i} = {i} + k;"))
            .collect();
        let sum: String = (0..locals).map(|i| format!("s += v{i};")).collect();
        format!(
            "function big(k) {{ {decls} let s = 0; {sum} return s; }} console.log(big(1), big(2));"
        )
    }
    for locals in [40, 200, 300, 600] {
        let src = program(locals);
        assert_eq!(run(&src, true), run(&src, false), "{locals} locals");
        let script = compile_script_regs(&src, true).expect("compiles");
        let mut widest = 0usize;
        let mut on_stack_tier = false;
        walk_protos(&script, &mut |p| match &p.reg {
            Some(r) => widest = widest.max(r.num_regs as usize),
            None => on_stack_tier |= p.name == "big",
        });
        assert!(
            widest <= chidori_js::reg::REG_WINDOW,
            "{locals} locals: {widest}"
        );
        assert_eq!(on_stack_tier, locals >= 300, "{locals} locals");
    }
}

/// Direct calls move arguments straight into parameter registers when the
/// function reads them only through its leading argument loads. Missing,
/// surplus and reassigned arguments, and every shape that has to fall back
/// to the argument buffer, behave as on the stack tier.
#[test]
fn direct_argument_passing_matches_the_stack_tier() {
    let src = r#"
        function two(a, b) { return [a, b, typeof a, typeof b].join("|"); }
        function reassign(a, b) { a = a + "!"; b = b || "dflt"; return a + b; }
        function loopFirst(n, acc) { while (n > 0) { acc += n; n--; } return acc; }
        function captured(a, b) { return () => a + b; }
        function rest(a, ...more) { return a + ":" + more.join(","); }
        function usesArguments(a) { return arguments.length + ":" + a + ":" + arguments[1]; }
        function defaults(a, b = a + 1) { return a + b; }
        function none() { return "none"; }
        const big = "a string long enough to live outside the value itself";
        for (let i = 0; i < 3; i++) {
            console.log(two(), two(1), two(1, "x"), two(big, {}, "surplus", big + i));
            console.log(reassign("p"), reassign("p", "q"), reassign(big, big, big));
            console.log(loopFirst(4, 0), loopFirst(0, "s"), loopFirst());
            console.log(captured(1, 2)(), captured("a")(), captured(big, i)());
            console.log(rest(), rest(1), rest(1, 2, 3), usesArguments(), usesArguments(1, 2, 3));
            console.log(defaults(1), defaults(1, 5), defaults(), none(1, 2, big));
        }
    "#;
    assert_eq!(run(src, true), run(src, false));
    let script = compile_script_regs(src, true).expect("compiles");
    let mut direct = Vec::new();
    walk_protos(&script, &mut |p| {
        if let Some(r) = &p.reg {
            direct.push((p.name.clone(), r.direct_args.as_ref().map(|d| d.len())));
        }
    });
    let of = |name: &str| direct.iter().find(|(n, _)| n == name).map(|(_, d)| *d);
    assert_eq!(of("two"), Some(Some(2)));
    assert_eq!(of("loopFirst"), Some(Some(2)));
    assert_eq!(of("none"), Some(Some(0)));
    assert_eq!(of("rest"), Some(None));
    assert_eq!(of("usesArguments"), Some(None));
}

/// An async function with real awaits carries a register program, one
/// `ROp::Await` per `await`: agent code is async from top to bottom, so
/// without this the register tier never runs where durable runs spend their
/// time.
#[test]
fn awaits_translate_to_register_suspensions() {
    let proto = compile_script_regs(
        "async function f(a) { const x = await a; return x + (await 1); }",
        true,
    )
    .expect("compiles");
    let mut awaits = 0;
    walk_protos(&proto, &mut |p| {
        if let Some(reg) = &p.reg {
            awaits += reg
                .code
                .iter()
                .filter(|op| matches!(op, chidori_js::reg::ROp::Await { .. }))
                .count();
        }
    });
    assert_eq!(awaits, 2, "each await is one register suspension point");
}

/// Compares against a constant, `null` or `undefined` read their right
/// operand in place, and `return undefined` is one op: none of them loads
/// the constant into a register first.
#[test]
fn constant_compares_and_undefined_returns_are_fused() {
    use chidori_js::reg::ROp;
    let proto = compile_script_regs(
        "function f(x) { var a = x < 3; var b = x === null; if (x != null) return; return a + b; }",
        true,
    )
    .expect("compiles");
    let (mut k, mut nil, mut brnil, mut ret, mut loads) = (0, 0, 0, 0, 0);
    walk_protos(&proto, &mut |p| {
        if let Some(reg) = &p.reg {
            for op in &reg.code {
                match op {
                    ROp::CmpK { .. } => k += 1,
                    ROp::CmpNil { .. } => nil += 1,
                    ROp::CmpBrNil { .. } => brnil += 1,
                    ROp::RetUndef => ret += 1,
                    ROp::Null { .. } | ROp::Undef { .. } | ROp::Const { .. } => loads += 1,
                    _ => {}
                }
            }
        }
    });
    assert_eq!((k, nil, brnil), (1, 1, 1), "one fused compare of each kind");
    assert!(ret >= 1, "a bare `return` is a single op");
    assert_eq!(loads, 0, "no operand constant is loaded into a register");
}

/// A method call's receiver is produced directly in the slot the call reads
/// it from: `o.m()` on a freshly loaded `o` costs a load and a property
/// read, with no register move between them.
#[test]
fn method_call_receivers_are_not_moved() {
    use chidori_js::reg::ROp;
    let proto = compile_script_regs(
        "function outer() { var o = { m: function () { return 1; } }; return function () { return o.m() + o.m(); }; }",
        true,
    )
    .expect("compiles");
    let (mut calls, mut movs) = (0, 0);
    walk_protos(&proto, &mut |p| {
        if let Some(reg) = &p.reg {
            for op in &reg.code {
                match op {
                    ROp::Call { has_this: true, .. } => calls += 1,
                    ROp::Mov { .. } => movs += 1,
                    _ => {}
                }
            }
        }
    });
    assert_eq!(calls, 2, "both method calls translate");
    assert_eq!(movs, 0, "no receiver is moved");
}

/// An assignment statement to an initialized local writes the local from
/// the op that computes the value: no checked-store op and no move.
#[test]
fn assignment_statements_store_directly() {
    use chidori_js::reg::ROp;
    let proto = compile_script_regs(
        "function f(a) { let x = 1; x = a.p; x = a.q; return x; }",
        true,
    )
    .expect("compiles");
    let (mut props, mut stores, mut movs) = (0, 0, 0);
    walk_protos(&proto, &mut |p| {
        if let Some(reg) = &p.reg {
            for op in &reg.code {
                match op {
                    ROp::GetProp { .. } => props += 1,
                    ROp::StoreLocalChecked { .. } => stores += 1,
                    ROp::Mov { .. } => movs += 1,
                    _ => {}
                }
            }
        }
    });
    assert_eq!(props, 2, "both property reads translate");
    assert_eq!((stores, movs), (0, 0), "each read writes the local itself");
}

/// A global load caches the global object's shape and slot. A lexical
/// declared by a later script shadows the property, and a property that is
/// deleted, replaced or redefined as an accessor must be seen as such.
#[test]
fn cached_global_loads_see_later_changes() {
    let mut engine = Engine::new();
    let mut eval = |src: &str| {
        let v = engine.eval(src).expect("runs");
        engine.vm.to_string_lossy(&v)
    };
    assert_eq!(
        eval("globalThis.g = 1; function f() { return g; } f(); f(); f()"),
        "1"
    );
    assert_eq!(eval("g = 2; f()"), "2");
    assert_eq!(eval("var other = 0; f()"), "2");
    assert_eq!(
        eval("Object.defineProperty(globalThis, 'g', { get() { return 3; }, configurable: true }); f()"),
        "3"
    );
    assert_eq!(eval("delete globalThis.g; globalThis.g = 4; f()"), "4");
    assert_eq!(
        eval("function h() { return Object; } h(); h(); typeof h()"),
        "function"
    );
    assert_eq!(eval("let Object = 5; h()"), "5");
    assert_eq!(
        eval("delete globalThis.g; try { f() } catch (e) { e.name }"),
        "ReferenceError"
    );
}
