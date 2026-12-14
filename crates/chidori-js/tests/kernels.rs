//! Differential + structural tests for the typed loop-kernel pass
//! (`kernel.rs`).
//!
//! The guarantee: kernelization is a pure optimization. Every program must
//! produce byte-identical observable behavior with kernels on and off — same
//! console output, same completion value, same thrown error. The corpus
//! concentrates on what the kernels must never break: exact numeric semantics
//! (NaN, -0, infinities, `%`, `>>>`, shift masking, float precision),
//! control flow (break/continue/labels, nested loops, short-circuits,
//! ternaries, do/while), guard bail-outs and LATE ENTRY (a binding that warms
//! from undefined to a number mid-loop), and the boundary between kernel and
//! generic execution (calls, strings, property access inside loops disable
//! the kernel without changing results).

use std::rc::Rc;

use chidori_js::bytecode::{Const, FuncProto, KOp, Op};
use chidori_js::compiler::{compile_script, compile_script_kernels};
use chidori_js::{Engine, Value};

fn run(src: &str, kernels: bool) -> (bool, Vec<String>, String) {
    let proto = Rc::new(compile_script_kernels(src, kernels).expect("compiles"));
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
    // The canonical counting loop (mirrors the arith_loop workload).
    "let s = 0; for (let i = 0; i < 1000; i++) { s += i * 2 - (i % 3); } console.log(s);",
    // while / do-while shapes (conditional back-edge).
    "let i = 0, s = 0; while (i < 500) { s = (s + i) | 0; i++; } console.log(s);",
    "let i = 10, n = 0; do { n += i; i--; } while (i > 0); console.log(n);",
    "let i = 0; do { i++; } while (false); console.log(i);",
    // break / continue / labeled break out of nested loops.
    "let s = 0; for (let i = 0; i < 100; i++) { if (i === 7) continue; if (i > 20) break; s += i; } console.log(s);",
    "let s = 0; outer: for (let i = 0; i < 10; i++) { for (let j = 0; j < 10; j++) { if (i * j > 30) break outer; s += j; } } console.log(s);",
    // Nested numeric loops: the inner one kernels; the outer stays generic.
    "let s = 0; for (let i = 0; i < 50; i++) { for (let j = 0; j < 50; j++) { s += i ^ j; } } console.log(s);",
    // Exact float semantics: NaN, -0, infinities, precision.
    "let x = 0; for (let i = 0; i < 10; i++) { x += 0.1; } console.log(x);",
    "let s = 0; for (let i = -5; i < 5; i++) { s += 1 / i; } console.log(s, 1 / s);",
    "let z = 0; for (let i = 0; i < 3; i++) { z = -0 * i + z; } console.log(Object.is(z, -0), Object.is(z, 0));",
    "let n = 0; for (let i = 0; i < 4; i++) { n = n + (i === 2 ? NaN : i); } console.log(n, n === n);",
    // Modulo sign / integer fast path vs fmod, ** precedence, division.
    "let s = ''; for (let i = -6; i <= 6; i += 3) { s += (i % 4) + ','; } console.log(s);",
    "let p = 0; for (let i = 1; i < 6; i++) { p += 2 ** i; } console.log(p, (-8) % 3, 7 / 2);",
    // 32-bit ops: shifts mask their count, >>> produces unsigned, ~ truncates.
    "let h = 123456789; for (let i = 0; i < 100; i++) { h = (h * 31 + i) | 0; } console.log(h);",
    "let u = 0; for (let i = 0; i < 40; i++) { u = (u + (1 << i)) >>> 0; } console.log(u);",
    "let b = 0; for (let i = 0; i < 10; i++) { b ^= ~i & (i >> 1) | (i >>> 2); } console.log(b);",
    "let seed = 123456789, c = 0; for (let r = 0; r < 6; r++) { seed = (seed * 1103515245 + 12345) >>> 0; c = (c + seed) >>> 0; } console.log(c);",
    // Comparisons in all branch polarities, equality with NaN.
    "let c = 0; for (let i = 0; i < 20; i++) { if (i >= 10) c++; if (i <= 3) c--; if (i === 5) c += 100; if (i !== 5) c += 2; } console.log(c);",
    "let c = 0, x = NaN; for (let i = 0; i < 5; i++) { if (x < i) c += 1; if (x >= i) c += 2; if (x === x) c += 4; } console.log(c);",
    // Short-circuits and ternaries inside the loop body (peek jumps).
    "let s = 0; for (let i = 0; i < 30; i++) { s += i % 2 && i; } console.log(s);",
    "let s = 1; for (let i = 0; i < 10; i++) { s = i || s; } console.log(s);",
    "let s = 0; for (let i = 0; i < 25; i++) { s += i > 12 ? i * 2 : -i; } console.log(s);",
    // Compound assignments and update expressions in expression position.
    "let a = 1, b = 2, s = 0; for (let i = 0; i < 10; i++) { a *= 1.5; b -= 0.25; s = a + b + s; } console.log(s);",
    "let i = 0, s = 0; while (i < 10) { s += i++; } console.log(s, i);",
    "let i = 10, s = 0; while (i > 0) { s += --i; } console.log(s, i);",
    // Multiple locals, swaps via temporaries (fibonacci iteration).
    "let a = 0, b = 1; for (let i = 0; i < 30; i++) { const t = a + b; a = b; b = t; } console.log(a, b);",
    // Empty / single-iteration / zero-iteration loops.
    "let s = 0; for (let i = 0; i < 0; i++) { s += i; } console.log(s);",
    "for (let i = 0; i < 3; i++) {} console.log('done');",
    // Infinite loop broken from inside.
    "let i = 0; for (;;) { i++; if (i > 100) break; } console.log(i);",
    // GUARD BAIL: a string flows through the loop-carried binding — the loop
    // must stay generic (or bail) and concatenate exactly.
    "let s = 0; for (let i = 0; i < 5; i++) { if (i === 3) s = '' + s; s += i; } console.log(s);",
    "let x = 'a'; for (let i = 0; i < 3; i++) { x += i; } console.log(x);",
    // LATE ENTRY: binding starts undefined (guard fails on iteration 1),
    // becomes a number, kernel may take over — result must be identical.
    "let t; let s = 0; for (let i = 0; i < 10; i++) { t = (t || 0) + i; s = t; } console.log(s, t);",
    // Calls / property access / arrays in the body disable kernels entirely.
    "let s = 0; for (let i = 0; i < 10; i++) { s += Math.max(i, 5); } console.log(s);",
    "const a = [1, 2, 3]; let s = 0; for (let i = 0; i < a.length; i++) { s += a[i]; } console.log(s);",
    // Loop condition via function call each iteration (header not eligible).
    "let i = 0; function lim() { return 5; } let s = 0; while (i < lim()) { s += i; i++; } console.log(s);",
    // Captured binding inside the loop -> cells, not locals: stays generic.
    "const fs = []; let s = 0; for (let i = 0; i < 3; i++) { fs.push(() => i); s += i; } console.log(s, fs.map(f => f()).join(','));",
    // try/catch enclosing the loop (handlers OUTSIDE the region are fine).
    "try { let s = 0; for (let i = 0; i < 10; i++) { s += i; } console.log(s); } catch (e) { console.log('no'); }",
    // try/catch INSIDE the loop body (handlers in-region: stays generic).
    "let s = 0; for (let i = 0; i < 5; i++) { try { s += i; } catch (e) {} } console.log(s);",
    // Throw from a loop that LOOKS numeric until it isn't: division by a
    // string-tainted binding after bail.
    "let d = 2; let s = 0; for (let i = 0; i < 6; i++) { if (i === 4) d = '0'; s += i / d; } console.log(s);",
    // Sequence/comma expressions and grouped arithmetic.
    "let s = 0; for (let i = 0, j = 10; i < j; i++, j--) { s += i * j; } console.log(s);",
    // Unary minus / plus on loop values.
    "let s = 0; for (let i = 0; i < 8; i++) { s += -i + +i * 2; } console.log(s);",
    // A loop whose body reassigns the LOOP BOUND (loop-carried compare operand).
    "let n = 10, s = 0; for (let i = 0; i < n; i++) { if (i === 5) n = 8; s += 1; } console.log(s);",
    // Number.MAX_SAFE_INTEGER-scale accumulation (precision at the edge).
    "let s = 9007199254740980; for (let i = 0; i < 20; i++) { s += 1; } console.log(s);",
    // Loop inside a FUNCTION (kernels apply per-proto, not just top level).
    "function hot(n) { let s = 0; for (let i = 0; i < n; i++) { s = (s * 3 + i) % 1000003; } return s; } console.log(hot(1000), hot(0), hot(1));",
    // Generator containing a numeric loop between yields (frame suspension
    // around — never inside — the kernel region).
    "function* g() { let s = 0; for (let i = 0; i < 100; i++) { s += i; } yield s; for (let i = 0; i < 10; i++) { s -= i; } yield s; } const it = g(); console.log(it.next().value, it.next().value);",
    // Async function with a kernel-able loop after an await.
    "(async () => { await 0; let s = 0; for (let i = 0; i < 50; i++) { s += i * i; } console.log('async', s); })();",
    // Switch dispatch inside a loop (CompletionJump/complex flow: generic).
    "let s = 0; for (let i = 0; i < 12; i++) { switch (i % 3) { case 0: s += 1; break; case 1: s += 10; break; default: s += 100; } } console.log(s);",
    // Deeply chained expression stressing canonical stack depth.
    "let s = 0; for (let i = 1; i < 20; i++) { s += ((i + 1) * (i + 2) - (i + 3)) / ((i % 5) + 1) + ((i << 2) ^ (i >> 1)); } console.log(s);",
    // ---- dense-array element access (kernel v2) ----
    // Read loop with `a.length` condition.
    "const a = [1,2,3,4,5]; let s = 0; for (let i = 0; i < a.length; i++) { s += a[i]; } console.log(s);",
    // In-place write loop; values visible after.
    "const a = [1,2,3]; for (let i = 0; i < a.length; i++) { a[i] = a[i] * 10 + i; } console.log(a.join(','));",
    // Compound element update, reversed iteration, index arithmetic.
    "const a = [5,4,3,2,1]; let s = 0; for (let i = a.length - 1; i >= 0; i--) { a[i] += i; s += a[i]; } console.log(s, a.join(','));",
    // Dot product across two arrays.
    "const x = [1,2,3,4], y = [10,20,30,40]; let d = 0; for (let i = 0; i < x.length; i++) { d += x[i] * y[i]; } console.log(d);",
    // ALIASED bases: writes through one visible through the other.
    "const a = [1,2,3]; const b = a; let s = 0; for (let i = 0; i < a.length; i++) { b[i] = a[i] + 1; s += a[i]; } console.log(s, a.join(','));",
    // Nested indexing a[b[i]].
    "const idx = [2,0,1], v = [10,20,30]; let s = 0; for (let i = 0; i < idx.length; i++) { s = s * 100 + v[idx[i]]; } console.log(s);",
    // HOLES: element read falls back to the prototype chain.
    "Array.prototype[1] = 99; const a = [1,,3]; let s = 0; for (let i = 0; i < a.length; i++) { s += a[i]; } delete Array.prototype[1]; console.log(s);",
    // Hole WRITE (creates a property — non-extensible interactions aside,
    // plain arrays fill the hole; kernel must bail and match).
    "const a = [1,,3]; for (let i = 0; i < a.length; i++) { a[i] = (a[i] || 0) + 1; } console.log(a.join(','), 1 in a);",
    // Out-of-bounds read (undefined -> NaN via arithmetic; loop bound lies).
    "const a = [1,2]; let s = 0; for (let i = 0; i < 4; i++) { s += a[i] === undefined ? 100 : a[i]; } console.log(s);",
    // Non-number elements: strings force per-access bail; result exact.
    "const a = [1,'x',3]; let s = ''; for (let i = 0; i < a.length; i++) { s += a[i]; } console.log(s);",
    // Float / negative / huge indices take the generic path mid-kernel.
    "const a = [1,2,3]; a[1.5] = 7; let s = 0; for (let i = 0; i < 3; i += 0.5) { s += a[i] || 0; } console.log(s, a['1.5']);",
    "const a = [9]; let s = 0; for (let i = -1; i < 2; i++) { s += a[i] || 0; } console.log(s);",
    // Frozen / sealed arrays: reified props make every access bail; sloppy
    // writes are silently ignored, exactly like the generic path.
    "const a = Object.freeze([1,2,3]); let s = 0; for (let i = 0; i < a.length; i++) { s += a[i]; a[i] = 0; } console.log(s, a.join(','));",
    "const a = Object.seal([1,2,3]); for (let i = 0; i < a.length; i++) { a[i] = a[i] * 2; } console.log(a.join(','));",
    // Accessor element (defineProperty): getter must fire on every read.
    "const a = [1,2,3]; let got = 0; Object.defineProperty(a, 1, { get() { got++; return 50; } }); let s = 0; for (let i = 0; i < a.length; i++) { s += a[i]; } console.log(s, got);",
    // Array GROWTH inside the loop (appends bail; length re-read each pass).
    "const a = [1]; for (let i = 0; i < a.length && i < 5; i++) { a[a.length] = a[i] + 1; } console.log(a.join(','));",
    // A reified Array.prototype index ACCESSOR intercepts loop APPENDS (the
    // own property is absent, so OrdinarySet consults the chain): the kernel
    // entry guard must decline and route through the setter every iteration.
    "let calls = 0; Object.defineProperty(Array.prototype, 3, { set(v) { calls += v; }, configurable: true }); const a = [0, 1, 2]; for (let i = 1; i <= 3; i++) { a[3] = i; } delete Array.prototype[3]; console.log(calls, a.length, a[3]);",
    // ... and HOLE FILLS (same chain consult for an absent own property).
    "let calls = 0; Object.defineProperty(Array.prototype, 1, { set(v) { calls++; }, configurable: true }); const a = [7, , 9]; for (let i = 0; i < 2; i++) { a[1] = i; } delete Array.prototype[1]; console.log(calls, 1 in a, a.length);",
    // A dense proto ELEMENT (plain writable data, no reified entry) must NOT
    // decline: the spec creates the property on the receiver anyway.
    "Array.prototype[2] = 99; const a = [0, 1]; for (let i = 0; i < 3; i++) { a[2] = i; } delete Array.prototype[2]; console.log(a[2], a.length, a.join(','));",
    // ---- pinned-native `a.push(x)` (KOp::ArrayPush) ----
    // The canonical push loop; result (new length) used numerically.
    "const a = []; let n = 0; for (let i = 0; i < 50; i++) { n = a.push(i * 2); } console.log(n, a.length, a[0], a[49]);",
    // Push interleaved with reads, length, and a second array.
    "const a = [], b = [9]; let s = 0; for (let i = 0; i < 20; i++) { a.push(i); b.push(a[i] + b[0]); s += a.length + b.length; } console.log(s, a[19], b[20]);",
    // Argument with a SIDE EFFECT (post-increment) — no replay on any path.
    "const a = []; let j = 0; for (let i = 0; i < 5; i++) { a.push(j++); } console.log(j, a.join(','));",
    // Conditional push (skipped iterations).
    "const a = []; for (let i = 0; i < 10; i++) { if (i % 3 === 0) { a.push(i); } } console.log(a.join(','));",
    // MONKEYPATCHED Array.prototype.push: the entry guard must decline and
    // run the patch every iteration.
    "const orig = Array.prototype.push; let calls = 0; Array.prototype.push = function (x) { calls++; return orig.call(this, x + 100); }; const a = []; for (let i = 0; i < 4; i++) { a.push(i); } Array.prototype.push = orig; console.log(calls, a.join(','));",
    // OWN `push` property shadowing the prototype's: declines, custom runs.
    "const a = []; a.push = function (x) { this[this.length] = x * 10; return this.length; }; for (let i = 0; i < 4; i++) { a.push(i); } console.log(a.join(','), a.length);",
    // Receiver with a CUSTOM prototype (not %Array.prototype%): declines.
    "const a = []; Object.setPrototypeOf(a, { push(x) { Array.prototype.push.call(this, x + 5); return this.length; } }); for (let i = 0; i < 3; i++) { a.push(i); } console.log(a.join(','));",
    // Non-extensible receiver: sloppy push throws (spec Set semantics) via
    // the generic path — the entry guard declines.
    "const a = [1]; Object.preventExtensions(a); let err = ''; try { for (let i = 0; i < 3; i++) { a.push(i); } } catch (e) { err = e.constructor.name; } console.log(err, a.length);",
    // Non-Number argument: the region rejects; generic push runs.
    "const a = []; for (let i = 0; i < 3; i++) { a.push('s' + i); } console.log(a.join(','));",
    // Method extracted, not called: the region rejects; still correct.
    "const a = [1]; let t = ''; for (let i = 0; i < 2; i++) { const f = a.push; t = typeof f; } console.log(t, a.length);",
    // ---- pinned-native `a.pop()` (KOp::ArrayPop) ----
    // Drain loop: pop while non-empty (length re-read per iteration).
    "const a = [1, 2, 3, 4, 5]; let s = 0; while (a.length > 0) { s += a.pop(); } console.log(s, a.length);",
    // Pop past empty: undefined result arrives via the generic bail.
    "const a = [7]; let r = 0; for (let i = 0; i < 3; i++) { const v = a.pop(); r += v === undefined ? 100 : v; } console.log(r, a.length);",
    // Trailing HOLE reads through the prototype on the generic path.
    "Array.prototype[1] = 55; const a = [9, , ]; const v = a.pop(); delete Array.prototype[1]; console.log(v, a.length);",
    // Non-Number last element: per-op bail, exact value via generic.
    "const a = [1, 'two', 3]; let s = ''; for (let i = 0; i < 3; i++) { s += a.pop() + '|'; } console.log(s, a.length);",
    // MONKEYPATCHED pop declines at entry.
    "const orig = Array.prototype.pop; let calls = 0; Array.prototype.pop = function () { calls++; return orig.call(this); }; const a = [1, 2, 3]; let s = 0; for (let i = 0; i < 3; i++) { s += a.pop(); } Array.prototype.pop = orig; console.log(calls, s, a.length);",
    // push + pop mixed in one region.
    "const a = []; let s = 0; for (let i = 0; i < 10; i++) { a.push(i); if (i % 2) { s += a.pop(); } } console.log(s, a.length, a.join(','));",
    // Base REASSIGNED inside the loop: translation must reject (store to a
    // base local) and the generic loop must swap arrays mid-flight.
    "let a = [1,2,3,4]; const b = [100,200,300,400]; let s = 0; for (let i = 0; i < a.length; i++) { s += a[i]; if (i === 1) a = b; } console.log(s);",
    // The base local holding a non-array (typed later): guard declines.
    "let a = 5; let s = 0; for (let i = 0; i < 3; i++) { s += a; } console.log(s);",
    // Fully-kernelized nested loops inside a function (incl. 2D array walk).
    "function grid(n) { let m = 0; for (let i = 0; i < n; i++) { for (let j = 0; j < n; j++) { m += i ^ j; } } return m; } console.log(grid(20));",
    "function sum2d(g) { let s = 0; for (let i = 0; i < g.length; i++) { const row = g[i]; for (let j = 0; j < row.length; j++) { s += row[j]; } } return s; } console.log(sum2d([[1,2],[3,4],[5,6]]));",
    // Element values feeding branches and short-circuits.
    "const a = [0,1,NaN,3]; let c = 0; for (let i = 0; i < a.length; i++) { if (a[i]) c += 1; c += a[i] || 10; } console.log(c);",
    // Writing NaN/-0/Infinity through the kernel store.
    "const a = [0,0,0]; for (let i = 0; i < 3; i++) { a[i] = i === 0 ? -0 : i === 1 ? NaN : 1/0; } console.log(Object.is(a[0], -0), a[1] !== a[1], a[2]);",
    // ---- Math intrinsics (kernel v3) ----
    // The supported set, exercised across sign/NaN/-0/half-way edges.
    "let s = 0; for (let i = -5; i < 6; i++) { s += Math.abs(i) + Math.max(i, 2) + Math.min(i, -2); } console.log(s);",
    "let s = ''; for (let i = 0; i < 5; i++) { const x = i - 2.5; s += Math.round(x) + '/' + Math.floor(x) + '/' + Math.ceil(x) + '/' + Math.trunc(x) + ';'; } console.log(s);",
    "console.log((() => { let r = 0; for (let i = 0; i < 4; i++) { r += Math.round(-0.5 - i) * 2 + Math.sign(i - 2); } return r; })());",
    "let z = 0; for (let i = 0; i < 3; i++) { z = Math.min(0, -0) + Math.max(0, -0) + z; } console.log(Object.is(Math.min(0,-0), -0), Object.is(Math.max(-0,0), 0), z);",
    "let s = 0; for (let i = 1; i <= 10; i++) { s += Math.sqrt(i) + Math.pow(i, 1.5); } console.log(s);",
    "let h = 0; for (let i = 0; i < 200; i++) { h = (Math.imul(h, 31) + i) | 0; } console.log(h);",
    "let f = 0; for (let i = 0; i < 8; i++) { f += Math.fround(0.1 * i); } console.log(f);",
    "let n = 0; for (let i = 0; i < 4; i++) { n += Math.max(i === 2 ? NaN : i, 1); } console.log(n, n === n);",
    // Math constants fold (non-writable, non-configurable on the canonical).
    "let c = 0; for (let i = 0; i < 5; i++) { c += Math.PI * i + Math.E - Math.LN2 + Math.SQRT2 * Math.LOG2E; } console.log(c);",
    // Math mixed with array access (bail shapes carrying Math entries).
    "const a = [3,-1,4,-1,5]; let s = 0; for (let i = 0; i < a.length; i++) { s += Math.abs(a[i]); } console.log(s);",
    "const a = [1,'x',3]; let s = 0; for (let i = 0; i < a.length; i++) { s += Math.max(+a[i] || 0, 1); } console.log(s);",
    // MONKEYPATCHED Math.max: the guard must decline and run the patch.
    "let calls = 0; const orig = Math.max; Math.max = function(a, b) { calls++; return orig(a, b) + 100; }; let s = 0; for (let i = 0; i < 3; i++) { s += Math.max(i, 1); } Math.max = orig; console.log(s, calls);",
    // Math REPLACED wholesale / deleted mid-program.
    "const RealMath = Math; let s = 0; globalThis.Math = { max: () => 7 }; for (let i = 0; i < 3; i++) { s += Math.max(i, 1); } globalThis.Math = RealMath; console.log(s);",
    // Patch BETWEEN two activations of the same kernelized function.
    "function f() { let s = 0; for (let i = 0; i < 3; i++) { s += Math.abs(i - 1); } return s; } const first = f(); const orig = Math.abs; Math.abs = () => 42; const second = f(); Math.abs = orig; console.log(first, second);",
    // Accessor on globalThis.Math must fire per LoadGlobal (guard declines).
    "const RealMath = Math; let gets = 0; Object.defineProperty(globalThis, 'Math', { get() { gets++; return RealMath; }, configurable: true }); let s = 0; for (let i = 0; i < 3; i++) { s += Math.abs(-i); } Object.defineProperty(globalThis, 'Math', { value: RealMath, writable: true, configurable: true }); console.log(s, gets >= 3);",
    // Unsupported arities / methods stay generic but correct.
    "let s = 0; for (let i = 0; i < 4; i++) { s += Math.max(i, 1, 2) + Math.min(i) + Math.hypot(i, 4); } console.log(s);",
    "let s = 0; for (let i = 1; i < 5; i++) { s += Math.log(i) + Math.atan2(i, 2); } console.log(s);",
    // ---- in-body block-scoped declarations (TDZ-init elision) ----
    // Multiple consts per iteration, chained.
    "function f(n) { let s = 0; for (let i = 0; i < n; i++) { const a = i * 2; const b = a + 1; s += b - a; } return s; } console.log(f(50));",
    // A REAL TDZ read on one path must still throw identically (region has
    // a conditional read before the init -> stays generic).
    "try { for (let i = 1; i >= 0; i--) { if (i === 0) { y; } const y = i; } } catch (e) { console.log('tdz', e.constructor.name); }",
    // const inside the loop feeding Math and array access.
    "const arr = [4,1,3,2]; let s = 0; for (let i = 0; i < arr.length; i++) { const v = arr[i]; s += Math.max(v, 2); } console.log(s);",
    // ---- materialized booleans (kernel v4) ----
    // A stored comparison stays a BOOLEAN across write-back (typeof!).
    "let ok = false; for (let i = 0; i < 10; i++) { ok = i > 4; } console.log(ok, typeof ok);",
    "function f(n) { let even = true; for (let i = 0; i < n; i++) { even = !even; } return [even, typeof even]; } console.log(f(7).join(','), f(8).join(','));",
    // Boolean fed to arithmetic coerces to 0/1; result is a NUMBER.
    "let c = 0; for (let i = 0; i < 20; i++) { const big = i >= 10; c += big; } console.log(c, typeof c);",
    // Strict equality between a boolean and a number is ALWAYS false.
    "let hits = 0; for (let i = 0; i < 5; i++) { const t = i < 3; if (t === 1) hits += 100; if (t == 1) hits += 1; if (t === true) hits += 10; } console.log(hits);",
    "let s = 0; for (let i = 0; i < 6; i++) { const b = i % 2 === 0; s += b !== 1 ? 1 : 0; s += b === (i < 100) ? 10 : 0; } console.log(s);",
    // !x / !!x chains on numbers and booleans.
    "let n = 0; for (let i = -3; i < 4; i++) { n += !i ? 100 : 0; n += !!i ? 1 : 0; } console.log(n);",
    // Boolean as ARRAY INDEX reads the \"true\"/\"false\" properties, not 0/1.
    "const a = [10, 20]; a[true] = 77; let s = 0; for (let i = 0; i < 4; i++) { const b = i % 2 === 1; s += a[b] || 0; } console.log(s, a['true']);",
    // Boolean STORED INTO an element must stay a boolean element.
    "const a = [0, 0, 0]; for (let i = 0; i < 3; i++) { a[i] = i > 0; } console.log(a.join(','), typeof a[0], typeof a[2]);",
    // Late entry: undefined -> boolean transition.
    "let f; let c = 0; for (let i = 0; i < 6; i++) { if (f) c++; f = i % 2 === 0; } console.log(c, typeof f);",
    // Loop-carried toggle driving control flow.
    "let flip = false, s = 0; for (let i = 0; i < 9; i++) { if (flip) s += i; flip = !flip; } console.log(s, flip);",
    // Booleans crossing an exit shape (break with a live comparison).
    "let last = false; for (let i = 0; i < 10; i++) { last = i > 7; if (last) break; } console.log(last, typeof last);",
    // Boolean local compared with relational operators (coerces to 0/1).
    "let s = 0; for (let i = 0; i < 6; i++) { const b = i > 2; if (b < 1) s += 1; if (b >= 1) s += 10; } console.log(s);",
    // A local that is SOMETIMES number, sometimes boolean: stays generic.
    "let m = 0; for (let i = 0; i < 6; i++) { m = i % 2 ? (i > 2) : i; } console.log(m, typeof m);",
    // ---- dense appends (kernel v4) ----
    // The classic fill-by-append loop.
    "const a = []; for (let i = 0; i < 100; i++) { a[a.length] = i * 2; } console.log(a.length, a[0], a[99]);",
    // Fill of a `new Array(n)` (in-bounds hole fills).
    "const a = new Array(50); for (let i = 0; i < a.length; i++) { a[i] = i * i; } console.log(a.length, a[49], 0 in a);",
    // Append with the length read live in the condition (bounded growth).
    "const a = [1]; for (let i = 0; i < a.length && a.length < 20; i++) { a[a.length] = a[i] + 1; } console.log(a.length, a.join(','));",
    // Append blocked by preventExtensions (generic path: silent in sloppy).
    "const a = [1]; Object.preventExtensions(a); for (let i = 0; i < 3; i++) { a[a.length] = 9; } console.log(a.length, a.join(','));",
    // ... and throwing in strict mode.
    "'use strict'; const a = [1]; Object.preventExtensions(a); try { for (let i = 0; i < 3; i++) { a[a.length] = 9; } } catch (e) { console.log('strict', e.constructor.name); } console.log(a.length);",
    // Append far past the end leaves holes (generic path).
    "const a = []; for (let i = 0; i < 4; i++) { a[i * 2] = i; } console.log(a.length, 1 in a, a.join('|'));",
    // ---- function kernels (frameless tiny callees) ----
    // The canonical sort comparators, ascending/descending/ternary/bitmask.
    "const a = [5,3,8,1,9,2,7]; a.sort((x, y) => x - y); console.log(a.join(','));",
    "const a = [5,3,8,1,9,2,7]; a.sort((x, y) => y - x); console.log(a.join(','));",
    "const a = [3,1,2,1,3]; a.sort((x, y) => x < y ? -1 : x > y ? 1 : 0); console.log(a.join(','));",
    "const f = (a, b) => (a & 15) - (b & 15); const xs = [30, 7, 22, 13]; xs.sort(f); console.log(xs.join(','));",
    // A BOOLEAN-returning comparator (ToNumber(true/false) inside sort).
    "const f = (a, b) => a > b; console.log([3,1,2].sort(f).join(','), f(1, 2), typeof f(1, 2));",
    // Declared function with a body-local temporary.
    "function f(a, b) { const d = a - b; return d; } console.log(f(9, 4), typeof f(9, 4), f(0.5, 0.25));",
    // HOF callbacks: map / filter / reduce / every / findIndex.
    "const f = (x) => x % 2 === 0; console.log([1,2,3,4,5,6].filter(f).join(','));",
    "console.log([1,2,3].map((x) => x * x + 1).join(','));",
    "console.log([1,2,3,4].reduce((acc, v) => acc + v * 2, 0));",
    "console.log([2,4,6].every((x) => x % 2 === 0), [1,2].findIndex((x) => x > 1));",
    // Captured numeric upvalue (guarded snapshot) — and a non-number one
    // (guard declines; the generic path concatenates).
    "const k = 3; console.log([1,2,3].map(x => x * k).join(','));",
    "let k = 'no'; const g = x => x + k; console.log(g(1));",
    // Missing / extra / non-number arguments decline per CALL, not per fn.
    "function f(a, b) { return a + b; } console.log(f(1), f(1, 2), f(1, 2, 3), f('x', 'y'));",
    // Math intrinsics inside a function kernel; then monkeypatched (decline).
    "const f = x => Math.abs(x) + Math.max(x, 0); console.log(f(-5), f(5));",
    "const orig = Math.abs; Math.abs = () => 42; const f = x => Math.abs(x); console.log(f(-5)); Math.abs = orig;",
    // Boolean returns and typeof pins.
    "const f = x => !x; console.log(f(0), f(1), f(NaN), typeof f(0));",
    "const f = n => n !== n; console.log(f(NaN), f(1), typeof f(NaN));",
    // Exact float semantics through the frameless path: -0 and NaN.
    "const f = (x, y) => x * y; console.log(Object.is(f(-0, 5), -0), Object.is(f(0, -5), -0), f(NaN, 1) !== f(NaN, 1) === false);",
    "const a = [1e-9, -0, 0, 2]; a.sort((x, y) => 1 / x - 1 / y); console.log(a.map(v => Object.is(v, -0) ? '-0' : String(v)).join(','));",
    // Short-circuit predicate (&& across blocks) and a loop INSIDE the body.
    "const f = x => x > 0 && x < 10; console.log(f(5), f(-1), f(20), typeof f(5));",
    "function f(x) { let s = 0; for (let i = 0; i < x; i++) s += i; return s; } console.log(f(10), f(0), f(1));",
    // Recursion is a call op — never kernelized, still correct.
    "function fact(n) { return n <= 1 ? 1 : n * fact(n - 1); } console.log(fact(6));",
    // Comparator called through .call / .apply (generic entry paths).
    "const f = (a, b) => a - b; console.log(f.call(null, 5, 2), f.apply(null, [5, 2]));",
    // `new` on a kernel-carrying function takes [[Construct]] (an object!).
    "function f(a, b) { return a - b; } const o = new f(1, 2); console.log(typeof o, f(1, 2));",
    // Default parameter: supplied-numbers kernelize; the default fires only
    // via the guard-declined generic call.
    "const f = (a, b = 10) => a - b; console.log(f(3, 1), f(3));",
    // Strict-mode body (different `this` prologue shape).
    "'use strict'; function f(a, b) { return a * b; } console.log(f(6, 7));",
    // Boolean ARGUMENT declines (guard is Number-only) — generic coercion.
    "const f = (a, b) => a - b; console.log(f(true, 1), f(5, false));",
    // ---- upvalue-WRITING function kernels (buffered cell writes) ----
    // The PRNG idiom (the sort workload's `rnd`): write a captured cell,
    // return it. Cell state must advance identically call over call.
    "let seed = 123456789; function rnd() { seed = (seed * 1103515245 + 12345) >>> 0; return seed; } let s = 0; for (let i = 0; i < 50; i++) s = (s + rnd()) >>> 0; console.log(s, seed);",
    // Generic code reads the cell BETWEEN kernel calls (per-call flush).
    "let acc = 0; const bump = x => { acc = acc + x; return acc; }; bump(1); const mid = acc; bump(2); console.log(mid, acc);",
    // Two kernels sharing one cell: each entry re-reads the other's flush.
    "let s = 10; const inc = () => { s = s + 1; return s; }; const dec = () => { s = s - 2; return s; }; console.log(inc(), dec(), inc(), s);",
    // Conditional store: the skipped path leaves the cell untouched (the
    // flush writes the entry snapshot back — same value, unobservable).
    "let hi = 0; const f = x => { if (x > 10) hi = x; return hi; }; console.log(f(5), f(20), f(7), hi);",
    // Write-only cell (no read in the body).
    "let last = -1; const f = x => { last = x * 2; return x; }; f(3); f(4); console.log(last);",
    // Store then read-back within the body (register forwarding).
    "let t = 1; const f = x => { t = t * x; return t + t; }; console.log(f(3), f(5), t);",
    // Self-assignment (a dead store — the flush is value-identical anyway).
    "let v = 7; const f = x => { v = v; return v + x; }; console.log(f(1), v);",
    // -0 and NaN round through the cell bit-exactly.
    "let z = 0; const f = x => { z = x * -0; return 1 / z; }; console.log(f(5), f(-5), Object.is(z, -0));",
    "let n = 0; const f = x => { n = n + x; return n; }; f(NaN); console.log(n === n, typeof n);",
    // Non-Number stores decline (the generic path must store the actual
    // boolean/undefined — a flushed Number would change typeof).
    "let b = 0; const f = x => { b = x > 0; return 1; }; console.log(f(5), b, typeof b);",
    "let u = 0; const f = x => { u = undefined; return x; }; console.log(f(1), u, typeof u);",
    // TDZ at call time: the cell isn't a Number yet — the guard declines and
    // the generic path throws the spec ReferenceError.
    "try { const f = () => { w = 1; return w; }; f(); let w; } catch (e) { console.log('tdz', e instanceof ReferenceError); }",
    // A cell-writing COMPARATOR: the prepared sort path declines per-sort,
    // results and the final call-count cell state stay exact.
    "let calls = 0; const a = [5,3,8,1]; a.sort((x, y) => { calls = calls + 1; return x - y; }); console.log(a.join(','), calls > 0);",
    // A cell-writing HOF callback (prepared map path declines per-run).
    "let sum = 0; console.log([1,2,3,4].map(x => { sum = sum + x; return sum; }).join(','), sum);",
    // Cell-writing SELF-RECURSION declines the recursion tier, stays exact.
    "let depth = 0; function down(n) { depth = depth + 1; return n <= 0 ? depth : down(n - 1); } console.log(down(5), depth);",
    // A cell-writing callee inside a hot numeric LOOP (the fill idiom).
    "let seed2 = 42; function r2() { seed2 = (seed2 * 31 + 7) % 1000003; return seed2; } const arr = new Array(20); for (let i = 0; i < 20; i++) arr[i] = r2(); console.log(arr[0], arr[19], seed2);",
    // ---- pinned GLOBAL callees in loop kernels ----
    // Plain global callee with arguments, result consumed numerically.
    "function twice(x) { return x * 2; } let s = 0; for (let i = 0; i < 40; i++) { s += twice(i) - 1; } console.log(s);",
    // Two distinct global callees in one region.
    "function inc(x) { return x + 1; } function sq(x) { return x * x; } let s = 0; for (let i = 0; i < 25; i++) { s += sq(inc(i)); } console.log(s);",
    // The same global callee at two call sites (one window, min_argc).
    "function h(a, b) { return a - b; } let s = 0; for (let i = 0; i < 20; i++) { s += h(i, 1) + h(2 * i, i); } console.log(s);",
    // UNDER-supplied global callee: args_used > min_argc declines the
    // activation; the generic loop computes the NaN coercions.
    "function add(a, b) { return a + b; } let s = 0; for (let i = 0; i < 5; i++) { s += add(i); } console.log(s, s !== s);",
    // REBINDING the global between loop executions: each activation
    // re-guards, so run 2 must call the NEW closure.
    "function r() { return 1; } function fill() { let s = 0; for (let i = 0; i < 10; i++) { s += r(); } return s; } console.log(fill()); globalThis.r = () => 5; console.log(fill());",
    // Rebound to a NON-function mid-program: run 2 throws generically.
    "var q = function () { return 2; }; function go() { let s = 0; for (let i = 0; i < 5; i++) { s += q(); } return s; } console.log(go()); q = 7; try { go(); } catch (e) { console.log('ok', e instanceof TypeError); }",
    // ACCESSOR global: the guard declines (own DATA property only), and the
    // generic loop calls the getter once per iteration — the count proves it.
    "let gets = 0; Object.defineProperty(globalThis, 'gf', { get() { gets++; return () => 3; } }); let s = 0; for (let i = 0; i < 4; i++) { s += gf(); } console.log(s, gets);",
    // Cell-writing GLOBAL callee where generic code reads the cell right
    // after the loop (per-call flush must have landed the final state).
    "let acc2 = 0; function step(x) { acc2 = acc2 + x; return acc2; } let last = 0; for (let i = 1; i <= 10; i++) { last = step(i); } console.log(last, acc2);",
    // Cell-writing callee + a mid-loop BAIL (the store target goes
    // string-tainted): the generic tail keeps calling the callee, so the
    // cell must be current at the bail point.
    "let n2 = 0; function bump() { n2 = n2 + 1; return n2; } let a = [0, 0, 0, 0, 0]; for (let i = 0; i < 5; i++) { if (i === 3) a = { 3: 0, 4: 0 }; a[i] = bump(); } console.log(a[4], n2);",
    // The callee's written cell is ALSO read by generic code inside the
    // loop-adjacent expression (loop kernel itself must not snapshot it).
    "let c3 = 100; function dec3() { c3 = c3 - 1; return c3; } let s = 0; for (let i = 0; i < 6; i++) { s += dec3(); } console.log(s + c3);",
    // ALIAS DECLINE: the caller's loop reads the same cell the callee
    // writes (both capture `seed3` as an upvalue) — the caller's snapshot
    // would go stale after the first flush, so the activation must stay
    // generic and see every intermediate value.
    "let seed3 = 1; function stir() { seed3 = seed3 * 3 + 1; return seed3; } function fill3() { let s = 0; for (let i = 0; i < 8; i++) { s += stir() + seed3; } return s; } console.log(fill3(), seed3);",
    // ---- self-recursive function kernels (SelfCall) ----
    // The canonical fib shape (global function declaration).
    "function fib(n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); } console.log(fib(15), fib(0), fib(1));",
    // Two arguments, self-call feeding a self-call argument (Ackermann).
    "function ack(m, n) { return m === 0 ? n + 1 : n === 0 ? ack(m - 1, 1) : ack(m - 1, ack(m, n - 1)); } console.log(ack(2, 3));",
    // Euclid: argument expressions evaluated at the call site.
    "function gcd(a, b) { return b === 0 ? a : gcd(b, a % b); } console.log(gcd(1071, 462), gcd(3, 7), gcd(0, 5));",
    // Anonymous function expression recursing through its global `var`.
    "var f = function (n) { return n <= 0 ? 0 : n + f(n - 1); }; console.log(f(10));",
    // REBINDING the global mid-program: the old closure's self-call must see
    // the NEW binding (guard declines; generic LoadGlobal resolves it).
    "function g(n) { return n <= 0 ? 0 : 1 + g(n - 1); } const orig = g; console.log(orig(5)); globalThis.g = (n) => 100; console.log(orig(5));",
    // Math intrinsics inside a recursive kernel.
    "function h(n) { return n < 2 ? n : Math.max(h(n - 1), h(n - 2)) + 1; } console.log(h(10));",
    // Mutual recursion is NOT a self-call — stays generic, still correct.
    "function even(n) { return n === 0 ? 1 : odd(n - 1); } function odd(n) { return n === 0 ? 0 : even(n - 1); } console.log(even(10), odd(7));",
    // A boolean-returning recursive function must stay generic (a bool
    // result would land in a Number-typed caller register).
    "function tob(n) { return n <= 0 ? true : tob(n - 1); } console.log(tob(5), typeof tob(5), tob(0));",
    // Named function EXPRESSION: the inner name is a lexical binding, not a
    // global — no self-fusion, still correct.
    "const k = function inner(n) { return n <= 0 ? 0 : n + inner(n - 1); }; console.log(k(6));",
    // Non-number argument at the top call (per-call decline; the inner
    // numeric self-calls still kernelize mid-recursion).
    "function s(n) { return n < 2 ? n : s(n - 1) + s(n - 2); } console.log(s(8), s('4'));",
    // ---- named-property access on pinned objects (LoadProp/StoreProp) ----
    // The canonical get/set loop (mirrors the property_access workload).
    "const o = { a: 0, b: 0, c: 0 }; for (let i = 0; i < 100; i++) { o.a = i; o.b = o.a + 1; o.c = o.b + o.a; } console.log(o.a, o.b, o.c);",
    // ALIASED bases: writes through one binding read through the other.
    "const o = { v: 0 }; const p = o; let s = 0; for (let i = 0; i < 10; i++) { o.v = i * 2; s += p.v; } console.log(s, p.v);",
    // GETTER on the receiver: entry declines; the getter fires per read.
    "let gets = 0; const o = { n: 3, get x() { gets++; return this.n; } }; let s = 0; for (let i = 0; i < 5; i++) { s += o.x; } console.log(s, gets);",
    // SETTER: entry declines; the setter observes every write.
    "let sets = 0; const o = { n: 0, set v(x) { sets++; this.n = x * 2; } }; for (let i = 0; i < 4; i++) { o.v = i; } console.log(o.n, sets);",
    // Frozen receiver: sloppy silent no-op / strict TypeError, generically.
    "const o = Object.freeze({ k: 1 }); let s = 0; for (let i = 0; i < 3; i++) { o.k = i; s += o.k; } console.log(s, o.k);",
    "'use strict'; const o = Object.freeze({ k: 1 }); try { for (let i = 0; i < 3; i++) { o.k = i; } } catch (e) { console.log('frozen', e.constructor.name); }",
    // Single non-writable property via defineProperty.
    "const o = { a: 0 }; Object.defineProperty(o, 'b', { value: 9, writable: false, enumerable: true }); let s = 0; for (let i = 0; i < 3; i++) { o.a = i; o.b = i; s += o.a + o.b; } console.log(s, o.b);",
    // PROTOTYPE-inherited read (no own property): stays generic.
    "const proto = { k: 7 }; const o = Object.create(proto); let s = 0; for (let i = 0; i < 4; i++) { s += o.k; } console.log(s);",
    // Property CREATED by the loop's first iteration (late entry after).
    "const o = {}; for (let i = 0; i < 10; i++) { o.d = (o.d || 0) + i; } console.log(o.d);",
    // Non-number property value: per-iteration decline, exact semantics.
    "const o = { s: '' }; for (let i = 0; i < 3; i++) { o.s = o.s + i; } console.log(o.s);",
    // `delete` inside the loop rejects the region; still correct.
    "const o = { a: 1, b: 2 }; let s = 0; for (let i = 0; i < 4; i++) { o.a = i; s += o.a; if (i === 1) { delete o.b; } } console.log(s, 'b' in o);",
    // Shape changed BETWEEN activations (slots re-resolve per entry).
    "function f(o, n) { let s = 0; for (let i = 0; i < n; i++) { o.x = i; s += o.x + o.y; } return s; } const o = { x: 0, y: 10 }; console.log(f(o, 5)); delete o.x; o.z = 1; o.x = 0; console.log(f(o, 5));",
    // Non-Ordinary receiver (Date): declines, generic path.
    "const d = new Date(0); d.foo = 0; let s = 0; for (let i = 0; i < 3; i++) { d.foo = i; s += d.foo; } console.log(s);",
    // Props mixed with dense-element access in one region.
    "const o = { sum: 0 }; const a = [5, 6, 7]; for (let i = 0; i < a.length; i++) { o.sum = o.sum + a[i]; } console.log(o.sum);",
    // CONDITIONAL store: iterations that skip the store must leave the
    // property untouched (prop localization writes the entry-loaded value
    // back through the register).
    "const o = { a: 5 }; for (let i = 0; i < 6; i++) { if (i % 2) { o.a = i * 10; } } console.log(o.a);",
    "const o = { a: 5 }; for (let i = 0; i < 6; i++) { if (i > 99) { o.a = i; } } console.log(o.a);",
    // Mid-loop BAIL (non-Number element) with a prop store already executed
    // this activation: the bail must write the prop register back before
    // the generic interpreter resumes and reads the property normally.
    "const o = { t: 0 }; const a = [1, 'x', 3]; let s = ''; for (let i = 0; i < a.length; i++) { o.t = o.t + i; s += a[i]; } console.log(o.t, s);",
    // Store-only class whose CURRENT value is a non-Number: declines (the
    // register must carry the entry value for conditional stores).
    "const o = { v: 'init' }; for (let i = 0; i < 3; i++) { o.v = i; } console.log(o.v);",
    // -0 / NaN through property writes; typeof pins.
    "const o = { z: 1, n: 1 }; for (let i = 0; i < 3; i++) { o.z = -0 * i; o.n = i === 1 ? NaN : i; } console.log(Object.is(o.z, -0), o.n !== o.n, typeof o.z);",
    // `length` as a plain object property takes the array bail path per
    // access (LoadLen on a non-array) — correct, just generic.
    "const o = { length: 4 }; let s = 0; for (let i = 0; i < o.length; i++) { s += i; } console.log(s);",
    // ---- pinned-closure calls inside loop kernels (CallKernel) ----
    // The closures workload shape: capturing adder called per iteration.
    "function adder(n) { return function (x) { return x + n; }; } const f = adder(5); let s = 0; for (let i = 0; i < 100; i++) s = f(s) - 4; console.log(s);",
    // Arrow callee, two args, result feeding compound arithmetic.
    "const mul = (a, b) => a * b + 1; let s = 0; for (let i = 1; i <= 20; i++) { s += mul(i, s % 7); } console.log(s);",
    // TWO distinct callees in one region.
    "const inc = x => x + 1; const dbl = x => x * 2; let s = 0; for (let i = 0; i < 10; i++) { s = dbl(inc(s)); } console.log(s);",
    // Callee with a NON-number captured upvalue: declines, generic concat.
    "function tag(t) { return x => x + t; } const g = tag('!'); let s = ''; for (let i = 0; i < 3; i++) { s = g(s); } console.log(s);",
    // Callee REASSIGNED inside the loop: base-local store rejects the
    // region; the generic loop swaps functions mid-flight.
    "let f = x => x + 1; const g = x => x * 10; let s = 0; for (let i = 0; i < 6; i++) { s = f(s); if (i === 2) f = g; } console.log(s);",
    // Callee changed BETWEEN activations of a kernelized loop.
    "function run(f, n) { let s = 0; for (let i = 0; i < n; i++) { s = f(s) + 1; } return s; } console.log(run(x => x + 2, 5), run(x => x * 2, 5));",
    // BOOLEAN-returning callee declines (result register is Number-typed).
    "const isPos = x => x > 0; let c = 0; for (let i = -3; i < 4; i++) { if (isPos(i)) c++; const t = isPos(i); c += typeof t === 'boolean' ? 10 : 0; } console.log(c);",
    // Callee without a function kernel (touches a property): generic.
    "const o = { v: 2 }; const get = x => o.v + x; let s = 0; for (let i = 0; i < 5; i++) { s = get(s); } console.log(s);",
    // NATIVE callee (not a bytecode function): declines.
    "const f = Math.sqrt; let s = 0; for (let i = 0; i < 5; i++) { s += f(i * i); } console.log(s);",
    // RECURSIVE callee (has a self-kernel): declines the loop tier; the
    // recursive kernel still runs per call through the generic loop.
    "function fib(n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); } let s = 0; for (let i = 0; i < 8; i++) { s += fib(i); } console.log(s);",
    // Fewer args than the callee consumes: guard declines (undefined param).
    "const add = (a, b) => a + b; let s = 0; for (let i = 0; i < 4; i++) { s = add(i); s = typeof s; } console.log(s);",
    // Extra args are ignored on both paths.
    "const one = a => a + 1; let s = 0; for (let i = 0; i < 5; i++) { s = one(s, i, 99); } console.log(s);",
    // Callee with Math intrinsics; then a monkeypatched Math declines.
    "const clamp = x => Math.max(Math.min(x, 10), 0); let s = 0; for (let i = -5; i < 15; i++) { s += clamp(i); } console.log(s);",
    "const orig = Math.abs; const f = x => Math.abs(x); let s = 0; Math.abs = () => 7; for (let i = -2; i < 2; i++) { s += f(i); } Math.abs = orig; console.log(s);",
    // Declared-function callee (this/new.target prologue) with -0/NaN pins.
    "function m(x, y) { return x * y; } let z = 1; for (let i = 0; i < 3; i++) { z = m(-0, i); } console.log(Object.is(z, -0), Object.is(m(0, -1), -0));",
    // Callee result stored through kernel props and elements.
    "const step = x => (x * 3 + 1) % 97; const o = { v: 5 }; const a = [0, 0, 0]; for (let i = 0; i < a.length; i++) { o.v = step(o.v); a[i] = o.v; } console.log(a.join(','), o.v);",
    // --- TYPED ARRAYS as kernel element/length bases -----------------------
    // Float64Array fill + sum + in-place transform.
    "const a = new Float64Array(8); for (let i = 0; i < a.length; i++) a[i] = i * 1.5; let s = 0; for (let i = 0; i < a.length; i++) s += a[i]; for (let i = 0; i < a.length; i++) a[i] = a[i] / 2 + 0.25; console.log(s, a[3], a[7]);",
    // Float32 store rounds to f32 per write (visible on read-back).
    "const f = new Float32Array(4); for (let i = 0; i < f.length; i++) f[i] = 0.1 * (i + 1); let s = 0; for (let i = 0; i < f.length; i++) s += f[i]; console.log(s, f[0]);",
    // Int32 wrap on store, truncation of fractions.
    "const n = new Int32Array(6); for (let i = 0; i < n.length; i++) n[i] = 2147483646 + i; let s = 0; for (let i = 0; i < n.length; i++) s += n[i]; console.log(s, n[3]);",
    "const n = new Int32Array(4); for (let i = 0; i < n.length; i++) n[i] = -(i + 0.75); console.log(n.join(','));",
    // NaN / infinities store as 0 in integer kinds.
    "const n = new Int16Array(3); const src = [NaN, Infinity, -Infinity]; for (let i = 0; i < n.length; i++) n[i] = src[i]; console.log(n.join(','));",
    // Uint8Clamped: clamp + round-half-to-even.
    "const c = new Uint8ClampedArray(6); const v = [-5, 0.5, 1.5, 2.5, 254.5, 300]; for (let i = 0; i < c.length; i++) c[i] = v[i]; console.log(c.join(','));",
    // Uint32 negative wrap.
    "const u = new Uint32Array(3); for (let i = 0; i < u.length; i++) u[i] = -1 - i; let s = 0; for (let i = 0; i < u.length; i++) s = (s + u[i]) % 1000000007; console.log(s);",
    // OOB read: undefined flows through + (NaN), exactly as generic.
    "const a = new Float64Array(3); a[0] = 1; a[1] = 2; a[2] = 3; let s = 0; for (let i = 0; i < 5; i++) { s += a[i]; } console.log(s, s === s);",
    // OOB write: silent no-op; in-bounds part persists.
    "const a = new Float64Array(2); for (let i = 0; i < 4; i++) { a[i] = i + 1; } console.log(a.join(','), a.length);",
    // Two views aliasing one buffer: writes through one visible via the other.
    "const buf = new ArrayBuffer(32); const x = new Float64Array(buf); const y = new Float64Array(buf); for (let i = 0; i < x.length; i++) { x[i] = i; y[i] = y[i] + 10; } console.log(x.join(','));",
    // Different-kind views over one buffer (byte-level aliasing).
    "const buf = new ArrayBuffer(8); const i8 = new Int8Array(buf); const i32 = new Int32Array(buf); for (let i = 0; i < i8.length; i++) i8[i] = i + 1; let s = 0; for (let i = 0; i < i32.length; i++) s ^= i32[i]; console.log(s >>> 0);",
    // Byte-offset subarray view.
    "const buf = new ArrayBuffer(64); const v = new Float64Array(buf, 16, 4); for (let i = 0; i < v.length; i++) v[i] = i * 2; console.log(v.join(','), v.length);",
    // Own `length` shadow: kernel declines, generic observes the shadow.
    "const a = new Float64Array(5); Object.defineProperty(a, 'length', { value: 2 }); let s = 0; for (let i = 0; i < a.length; i++) { s += 1; } console.log(s);",
    // Patched %TypedArray%.prototype length getter: declines, patch observed.
    "const proto = Object.getPrototypeOf(Object.getPrototypeOf(new Float64Array(1))); const desc = Object.getOwnPropertyDescriptor(proto, 'length'); Object.defineProperty(proto, 'length', { get() { return 2; }, configurable: true }); const a = new Float64Array(5); let s = 0; for (let i = 0; i < a.length; i++) s++; Object.defineProperty(proto, 'length', desc); console.log(s);",
    // Null proto: `length` is undefined (0 iterations); elements still read.
    "const a = new Float64Array(3); Object.setPrototypeOf(a, null); let s = 0; for (let i = 0; i < a.length; i++) s++; console.log(s, a[1] === 0);",
    // BigInt-element kinds stay generic (elements aren't Numbers).
    "const b = new BigInt64Array(3); b[0] = 1n; b[1] = 2n; b[2] = 3n; let s = 0; for (let i = 0; i < b.length; i++) { s += Number(b[i]); } console.log(s);",
    // Length-tracking view on a resizable buffer, resized between loop runs.
    "const buf = new ArrayBuffer(16, { maxByteLength: 64 }); const v = new Float64Array(buf); function sum() { let s = 0; for (let i = 0; i < v.length; i++) s += v[i]; return s; } v[0] = 1; v[1] = 2; const s1 = sum(); buf.resize(32); v[2] = 3; v[3] = 4; console.log(s1, sum());",
    // Mixed dense-array and typed-array bases in one region.
    "const d = [1, 2, 3, 4]; const t = new Float64Array(4); for (let i = 0; i < d.length; i++) { t[i] = d[i] * 2; } let s = 0; for (let i = 0; i < t.length; i++) s += t[i]; console.log(s);",
    // --- RECURSION: mutual, boolean-returning, captured-binding self ------
    // Mutual recursion with boolean returns (the isEven/isOdd family).
    "function isEven(n) { return n === 0 ? true : isOdd(n - 1); } function isOdd(n) { return n === 0 ? false : isEven(n - 1); } let c = 0; for (let i = 0; i < 30; i++) { if (isEven(i)) c++; } console.log(c, isEven(40), isOdd(7));",
    // typeof / strict-eq observe REAL booleans from the recursion.
    "function isEven(n) { return n === 0 ? true : isOdd(n - 1); } function isOdd(n) { return n === 0 ? false : isEven(n - 1); } const r = isEven(6); console.log(typeof r, r === true, isOdd(6) === false);",
    // Numeric mutual recursion, multiple arguments.
    "function a2(m, n) { return m <= 0 ? n : b2(m - 1, n + m); } function b2(m, n) { return m <= 0 ? n : a2(m - 1, n + 2 * m); } console.log(a2(20, 0), b2(20, 0));",
    // Self-recursion through a captured `const` binding (arrow).
    "const gcd = (a, b) => (b === 0 ? a : gcd(b, a % b)); console.log(gcd(48, 18), gcd(17, 5), gcd(0, 9));",
    // Named function expression: self-reference through its own binding.
    "const k = function inner(n) { return n <= 0 ? 0 : n + inner(n - 1); }; console.log(k(40));",
    // Boolean-returning SELF recursion.
    "function tob(n) { return n <= 0 ? true : tob(n - 2); } console.log(tob(10), typeof tob(10));",
    // Mixed-type returns stay generic (number on one path, boolean on the other).
    "function mx(n) { if (n <= 0) return true; return n * mx(n - 1); } console.log(mx(3), mx(0));",
    // Rebinding the mutual-recursion partner mid-program: the entry guard
    // declines and the patched binding is observed.
    "function ev(n) { return n === 0 ? true : od(n - 1); } function od(n) { return n === 0 ? false : ev(n - 1); } console.log(ev(4)); od = function () { return true; }; console.log(ev(4));",
    // Rebinding the captured self binding: recursion dispatches to the NEW fn.
    "let fr = (n) => (n <= 0 ? 0 : n + fr(n - 1)); const keep = fr; console.log(keep(5)); fr = () => 42; console.log(keep(5));",
    // A family member whose body can't kernelize (strings) declines the family.
    "function ping(n) { return n <= 0 ? 0 : pong(n - 1) + 1; } function pong(n) { return ('' + n).length > 9 ? 0 : ping(n - 1); } console.log(ping(9));",
    // Mutual recursion past any single window's worth of calls. Depths in
    // this corpus stay ~40: the kernels-OFF differential run holds real
    // interpreter frames on the test thread's DEFAULT stack (debug frames
    // are fat); the dedicated depth-overflow test owns the deep case on a
    // big-stack thread.
    "function e2(n) { return n === 0 ? true : o2(n - 1); } function o2(n) { return n === 0 ? false : e2(n - 1); } console.log(e2(40));",
    // Short-arg self-call: translation declines (undefined parameter path).
    "function sh(n, m) { return n <= 0 ? m : sh(n - 1); } console.log(sh(3, 7));",
    // Short-arg MUTUAL call site: entry cross-check declines the family.
    "function p2(n) { return n <= 0 ? 0 : q2(n - 1); } function q2(n, m) { return (m || 0) + (n <= 0 ? 1 : p2(n - 1)); } console.log(p2(9), q2(4, 2));",
    // -0 propagation through recursive returns.
    "function nz(n) { return n === 0 ? -0 : nz(n - 1) * -1; } const r = nz(3); console.log(Object.is(r, -0), Object.is(r, 0), 1 / nz(2));",
    // Math intrinsics inside a recursive kernel.
    "function h2(n) { return n <= 0 ? 0 : Math.max(n % 7, h2(n - 1)); } console.log(h2(40));",
    // Captured numeric upvalue inside a recursive const arrow.
    "const LIM = 3; const f2 = (n) => (n <= LIM ? n : f2(n - 2) + 1); console.log(f2(21));",
    // ---- pinned-string charCodeAt/length (KOp::StrLen / KOp::CharCodeAt) ----
    // The canonical tokenizer hash loop over a flat ASCII string.
    "const s = \"hello world, kernel strings!\"; let h = 0; for (let i = 0; i < s.length; i++) { h = (h * 31 + s.charCodeAt(i)) % 1000000007; } console.log(h);",
    // Rope-built accumulator (flattened once at kernel entry).
    "let s = \"\"; for (let i = 0; i < 200; i++) s += \"ab\"; let h = 0; for (let i = 0; i < s.length; i++) h += s.charCodeAt(i); console.log(h, s.length);",
    // ToIntegerOrInfinity edges computed in-kernel: negative, OOB, NaN,
    // fractional, negative-fraction indices.
    "const s = \"abc\"; let out = \"\"; for (let i = -2; i < 6; i++) out += s.charCodeAt(i + 0.5) + \",\"; console.log(out, s.charCodeAt(NaN));",
    // Non-ASCII receiver: the entry guard declines, the loop runs generic.
    "const s = \"héllo wörld\"; let h = 0; for (let i = 0; i < s.length; i++) h = h * 3 + s.charCodeAt(i); console.log(h, s.length);",
    // Astral (surrogate pair) receiver: WTF-16 code units via the generic path.
    "const s = \"x𝒳y\"; let h = 0; for (let i = 0; i < s.length; i++) h = h * 7 + s.charCodeAt(i); console.log(h, s.length);",
    // Monkeypatched charCodeAt: canonical check declines, the patch runs.
    "const orig = String.prototype.charCodeAt; String.prototype.charCodeAt = function () { return 42; }; const s = \"abcdef\"; let h = 0; for (let i = 0; i < s.length; i++) h += s.charCodeAt(i); String.prototype.charCodeAt = orig; console.log(h);",
    // String local reassigned between activations (re-guarded each entry).
    "let t = \"abc\"; let h = 0; for (let r = 0; r < 3; r++) { for (let i = 0; i < t.length; i++) h += t.charCodeAt(i); t = t + \"z\"; } console.log(h);",
    // Non-string in the local: guard declines to the generic path (TypeError
    // class behavior must be identical).
    "let s = \"ok\"; let h = 0; for (let r = 0; r < 2; r++) { for (let i = 0; i < s.length; i++) h += s.charCodeAt(i); s = \"next\"; } console.log(h);",
    // charCodeAt result feeding arithmetic, compares, and a stored boolean.
    "const s = \"mixed13chars\"; let digits = 0; for (let i = 0; i < s.length; i++) { const c = s.charCodeAt(i); const isd = c >= 48 && c <= 57; if (isd) digits++; } console.log(digits);",
    // ---- Register-tier kernel embedding (docs §6.10.2 / §6.18) ----
    // A kernelized numeric loop NESTED inside a for-of: the enclosing
    // iterator lives BELOW the loop on the operand stack, so kernel exits
    // resume at a non-zero base depth in the register program.
    "let t = 0; for (const r of [[1, 2, 3], [4], [5, 6]]) { let s = 0; for (let i = 0; i < r.length; i++) { s += r[i]; } t += s * 10; } console.log(t);",
    // Same shape, but the inner loop BAILS mid-run: a row switches to
    // object elements, so the access op resumes generically at base depth.
    "let t = ''; for (const r of [[1, 2], [{ v: 3 }, 4], [5]]) { let s = 0; for (let i = 0; i < r.length; i++) { s += r[i].v ?? r[i]; } t += s + '|'; } console.log(t);",
    // Bail-heavy glue: object elements make the kernel bail EVERY iteration
    // (and, past the futility latch, stop being attempted) — results must
    // stay identical throughout, including well past the latch threshold.
    "const items = []; for (let i = 0; i < 40; i++) items.push({ id: i, w: i % 7 }); let acc = 0; for (let round = 0; round < 30; round++) { for (let i = 0; i < items.length; i++) { acc += items[i].w; } } console.log(acc);",
    // Futility latch must not disturb a HEALTHY kernel compiled from the
    // same program: the object loop latches, the numeric loop keeps
    // kernelling; both answers are exact.
    "const objs = [{ n: 1 }, { n: 2 }]; let a = 0, b = 0; for (let round = 0; round < 25; round++) { for (let i = 0; i < objs.length; i++) a += objs[i].n; let s = 0; for (let i = 0; i < 100; i++) s += i; b = s; } console.log(a, b);",
    // Latched-past-warming: the guard declines for the first 20 activations
    // (string-typed local) and the latch keeps the loop generic even after
    // it would qualify; output must be identical either way.
    "let out = 0; for (let round = 0; round < 24; round++) { let x = round < 20 ? 'p' : 0; let s = 0; for (let i = 0; i < 5; i++) { s = x === 'p' ? s + 1 : s + i; } out += s; } console.log(out);",
];

#[test]
fn kernel_differential_corpus() {
    // On its own thread with a roomy stack: the kernels-OFF runs hold real
    // interpreter frames, and an unoptimized build's frames are fat enough
    // (~50 KB per JS call) that the corpus's ~40-deep recursions sit right
    // at the default 2 MB test-thread stack.
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            for (n, src) in CORPUS.iter().enumerate() {
                let with = run(src, true);
                let without = run(src, false);
                assert_eq!(
                    with, without,
                    "kernels changed observable behavior for corpus[{n}]:\n{src}"
                );
            }
        })
        .expect("spawn corpus thread")
        .join()
        .expect("corpus thread");
}

/// The production compile of the canonical counting loop actually installs a
/// kernel (guards the pass against silently regressing to "never eligible").
#[test]
fn canonical_loop_gets_a_kernel() {
    fn count_kernels(p: &FuncProto) -> usize {
        let mut n = p.kernels.len();
        for c in &p.consts {
            if let Const::Func(f) = c {
                n += count_kernels(f);
            }
        }
        n
    }
    let proto =
        compile_script("{ let s = 0; for (let i = 0; i < 10; i++) { s += i * 2 - (i % 3); } s; }")
            .expect("compiles");
    assert!(
        count_kernels(&proto) >= 1,
        "expected at least one kernel in the canonical loop"
    );
    assert!(
        proto.code.iter().any(|op| matches!(op, Op::LoopKernel(_))),
        "expected a LoopKernel op at the loop header"
    );
}

/// Array-access loops and function-level nested loops actually kernelize
/// (pins v2 eligibility against silent regressions).
#[test]
fn array_and_nested_loops_get_kernels() {
    fn kernels_in(src: &str) -> usize {
        fn count(p: &FuncProto) -> usize {
            let mut n = p.kernels.len();
            for c in &p.consts {
                if let Const::Func(f) = c {
                    n += count(f);
                }
            }
            n
        }
        count(&compile_script(src).expect("compiles"))
    }
    // `s += a[i]` with an `a.length` bound: one kernel.
    assert!(
        kernels_in("function f(a) { let s = 0; for (let i = 0; i < a.length; i++) { s += a[i]; } return s; }") >= 1,
        "array read loop must kernelize"
    );
    // In-place write loop: one kernel.
    assert!(
        kernels_in("function f(a) { for (let i = 0; i < a.length; i++) { a[i] = a[i] * 2; } }")
            >= 1,
        "array write loop must kernelize"
    );
    // Nested numeric loops in a function: TWO kernels (inner on its own, and
    // the outer subsuming it via the inner header's fallback).
    assert!(
        kernels_in("function g(n) { let m = 0; for (let i = 0; i < n; i++) { for (let j = 0; j < n; j++) { m += i ^ j; } } return m; }") >= 2,
        "nested loops must both kernelize"
    );
}

/// Boolean, append, and captured-bound loops actually kernelize (pins v4).
#[test]
fn v4_loops_get_kernels() {
    fn kernels_in(src: &str) -> usize {
        fn count(p: &FuncProto) -> usize {
            let mut n = p.kernels.len();
            for c in &p.consts {
                if let Const::Func(f) = c {
                    n += count(f);
                }
            }
            n
        }
        count(&compile_script(src).expect("compiles"))
    }
    // Materialized boolean local (stored comparison + toggle + branch).
    assert!(
        kernels_in("function f(n) { let flip = false, s = 0; for (let i = 0; i < n; i++) { const hi = i > 5; if (hi !== flip) s++; flip = !hi; } return s; }") >= 1,
        "boolean loop must kernelize"
    );
    // Append-fill loop.
    assert!(
        kernels_in("function f(n) { const a = []; for (let i = 0; i < n; i++) { a[a.length] = i; } return a.length; }") >= 1,
        "append loop must kernelize"
    );
    // Loop bound captured from the enclosing scope (upvalue snapshot).
    assert!(
        kernels_in("const N = 100; function f() { let s = 0; for (let i = 0; i < N; i++) { s += i; } return s; } f();") >= 1,
        "upvalue-bound loop must kernelize"
    );
    // Typed-array element/length loop (bases are runtime-checked, so the
    // translation is the same as a dense array's — pin that it still fires).
    assert!(
        kernels_in("function f(t) { let s = 0; for (let i = 0; i < t.length; i++) { s += t[i]; } return s; } f(new Float64Array(4));") >= 1,
        "typed-array loop must kernelize"
    );
}

/// Tiny pure-scalar functions get a FUNCTION kernel (frameless call path) —
/// and frame-dependent bodies never do (pins fn-kernel eligibility).
#[test]
fn tiny_functions_get_fn_kernels() {
    fn fn_kernels(p: &FuncProto) -> usize {
        let mut n = usize::from(p.fn_kernel.is_some());
        for c in &p.consts {
            if let Const::Func(f) = c {
                n += fn_kernels(f);
            }
        }
        n
    }
    for src in [
        "const f = (a, b) => a - b;",
        "const f = (a, b) => a < b ? -1 : a > b ? 1 : 0;",
        "const f = x => x % 2 === 0;",
        "const f = x => Math.abs(x) + Math.max(x, 0);",
        "const k = 2; const f = x => x * k;",
        "function f(a, b) { const d = a - b; return d; }",
        "const f = x => x > 0 && x < 10;",
    ] {
        let proto = compile_script(src).expect("compiles");
        assert!(
            fn_kernels(&proto) >= 1,
            "expected a function kernel in {src:?}"
        );
    }
    for src in [
        // `arguments` needs a real frame.
        "function f() { return arguments.length; }",
        // Property access needs a frame to bail into.
        "const f = (a) => a.length;",
        // Calls (incl. recursion) are off the allowlist.
        "function f(a, b) { return f(a) - b; }",
        // Allocation is off the allowlist.
        "const f = (a) => [a];",
        // Falling off the end returns `undefined` — not a scalar `Return`.
        "const f = (a) => { a - 1; };",
    ] {
        let proto = compile_script(src).expect("compiles");
        assert_eq!(
            fn_kernels(&proto),
            0,
            "expected NO function kernel in {src:?}"
        );
    }
}

/// The fill idiom — a numeric loop whose body calls a GLOBAL function —
/// kernelizes as one loop kernel with a pinned global callee (pins the
/// `KCalleeSrc::Global` shape).
#[test]
fn global_callee_loops_get_kernels() {
    fn kernels_in(p: &FuncProto) -> usize {
        let mut n = p.kernels.len();
        for c in &p.consts {
            if let Const::Func(f) = c {
                n += kernels_in(f);
            }
        }
        n
    }
    // The sort workload's fill loop: a cell-writing global callee.
    let src = "{ let seed = 1; function rnd() { seed = (seed * 1103515245 + 12345) >>> 0; return seed; } const a = new Array(10); for (let i = 0; i < 10; i++) a[i] = rnd(); console.log(a[9]); }";
    let proto = compile_script(src).expect("compiles");
    assert!(
        kernels_in(&proto) >= 1,
        "fill loop with a global callee must kernelize"
    );
    let has_call_kernel = proto
        .kernels
        .iter()
        .any(|k| k.code.iter().any(|op| matches!(op, KOp::CallKernel { .. })));
    assert!(
        has_call_kernel,
        "the fill loop's kernel must carry a CallKernel to the global callee"
    );
}

/// Cell-writing scalar bodies (the PRNG idiom) get a function kernel with
/// `uv_writes` populated; non-Number stores and cell-writing recursion stay
/// generic (pins the upvalue write-back shape).
#[test]
fn cell_writing_functions_get_fn_kernels() {
    /// (fn kernels found, of which with non-empty uv_writes, of which rec)
    fn scan(p: &FuncProto) -> (usize, usize, usize) {
        let mut t = match &p.fn_kernel {
            Some(k) => (
                1,
                usize::from(!k.uv_writes.is_empty()),
                usize::from(k.rec.is_some()),
            ),
            None => (0, 0, 0),
        };
        for c in &p.consts {
            if let Const::Func(f) = c {
                let s = scan(f);
                t = (t.0 + s.0, t.1 + s.1, t.2 + s.2);
            }
        }
        t
    }
    // The PRNG idiom kernelizes WITH a recorded cell write.
    for src in [
        "let seed = 1; function rnd() { seed = (seed * 1103515245 + 12345) >>> 0; return seed; }",
        "let acc = 0; const f = x => { acc = acc + x; return acc; };",
        "let hi = 0; const f = x => { if (x > 10) hi = x; return hi; };",
    ] {
        let (kernels, writing, rec) = scan(&compile_script(src).expect("compiles"));
        assert!(
            kernels >= 1 && writing >= 1 && rec == 0,
            "expected a non-recursive cell-writing fn kernel in {src:?}"
        );
    }
    // Non-Number stores and cell-writing recursion stay generic.
    for src in [
        // Boolean store: a flushed Number would change typeof.
        "let b = 0; const f = x => { b = x > 0; return 1; };",
        // Undefined store: unrepresentable in a register.
        "let u = 0; const f = x => { u = undefined; return x; };",
        // Self-recursion + cell write: the recursion tier's entry resolution
        // treats cells as activation constants.
        "let d = 0; function f(n) { d = d + 1; return n <= 0 ? d : f(n - 1); }",
    ] {
        let (kernels, _, _) = scan(&compile_script(src).expect("compiles"));
        assert_eq!(kernels, 0, "expected NO fn kernel in {src:?}");
    }
}

/// Recursive numeric functions get a RECURSIVE function kernel
/// (`Kernel::rec` set) — including boolean-returning predicates, mutual
/// recursion (resolved at entry), and self-reference through a captured
/// binding — and non-recursive/argument-fed shapes never do.
#[test]
fn recursive_functions_get_self_kernels() {
    fn rec_kernels(p: &FuncProto) -> usize {
        let mut n = usize::from(p.fn_kernel.as_ref().is_some_and(|k| k.rec.is_some()));
        for c in &p.consts {
            if let Const::Func(f) = c {
                n += rec_kernels(f);
            }
        }
        n
    }
    for src in [
        "function fib(n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); }",
        "function gcd(a, b) { return b === 0 ? a : gcd(b, a % b); }",
        "function ack(m, n) { return m === 0 ? n + 1 : n === 0 ? ack(m - 1, 1) : ack(m - 1, ack(m, n - 1)); }",
        "var f = function (n) { return n <= 0 ? 0 : n + f(n - 1); };",
        // Boolean-returning recursion (result registers typed Bool).
        "function tob(n) { return n <= 0 ? true : tob(n - 1); }",
        // Mutual recursion: the partner resolves at entry.
        "function even(n) { return n === 0 ? 1 : odd(n - 1); }",
        // Self-reference through the captured `const` binding.
        "const g = (a, b) => (b === 0 ? a : g(b, a % b));",
    ] {
        let proto = compile_script(src).expect("compiles");
        assert!(
            rec_kernels(&proto) >= 1,
            "expected a recursive kernel in {src:?}"
        );
    }
    for src in [
        // Plain non-recursive body.
        "function add(a, b) { return a + b; }",
        // Recursion through a PARAMETER is a plain argument (not Number).
        "function apply(f, n) { return n <= 0 ? 0 : f(f, n - 1); }",
    ] {
        let proto = compile_script(src).expect("compiles");
        assert_eq!(
            rec_kernels(&proto),
            0,
            "expected NO recursive kernel in {src:?}"
        );
    }
}

/// Depth-limit fidelity for recursive kernels: overflowing the limit must
/// abandon the (pure) kernel activation and rerun generically, raising the
/// exact spec RangeError — byte-identical to the kernels-off run. Uses a
/// tiny `max_call_depth` so the generic recursion fits a test-thread stack.
#[test]
fn self_kernel_depth_overflow_reruns_generic() {
    // A dedicated big-stack thread: 60+ generic interpreter levels don't fit
    // a default 2 MiB test thread in DEBUG builds (production runs the VM on
    // 16 MiB stacks; the JS depth limit is sized for release frames).
    std::thread::Builder::new()
        .stack_size(32 * 1024 * 1024)
        .spawn(|| {
            for src in [
                "function rec(n) { return n <= 0 ? 0 : 1 + rec(n - 1); } \
                 try { console.log(rec(1000)); } catch (e) { console.log('deep', e.constructor.name); } \
                 console.log(rec(10));",
                // Same contract for the MUTUAL-recursion windowed path.
                "function me(n) { return n === 0 ? true : mo(n - 1); } \
                 function mo(n) { return n === 0 ? false : me(n - 1); } \
                 try { console.log(me(1001)); } catch (e) { console.log('deep', e.constructor.name); } \
                 console.log(me(10));",
            ] {
                let mut outs = Vec::new();
                for kernels in [true, false] {
                    let proto = Rc::new(compile_script_kernels(src, kernels).expect("compiles"));
                    let mut engine = Engine::new();
                    engine.vm.max_call_depth = 64;
                    let func = engine.vm.make_closure(proto, Vec::new());
                    let res = engine.vm.call(Value::Object(func), Value::Undefined, &[]);
                    assert!(res.is_ok(), "caught in-script (kernels={kernels})");
                    outs.push(engine.console().to_vec());
                }
                assert_eq!(outs[0], outs[1], "depth overflow diverged:\n{src}");
                assert_eq!(outs[0][0], "deep RangeError");
            }
        })
        .expect("spawns")
        .join()
        .expect("no panic");
}

/// Named-property get/set loops on plain objects actually kernelize
/// (pins the LoadProp/StoreProp tier against silent regressions).
#[test]
fn property_loops_get_kernels() {
    fn count(p: &FuncProto) -> usize {
        let mut n = p.kernels.len();
        for c in &p.consts {
            if let Const::Func(f) = c {
                n += count(f);
            }
        }
        n
    }
    let proto = compile_script(
        "{ const o = { a: 0, b: 0, c: 0 }; for (let i = 0; i < 10; i++) { o.a = i; o.b = o.a + 1; o.c = o.b + o.a; } o.c; }",
    )
    .expect("compiles");
    assert!(count(&proto) >= 1, "property get/set loop must kernelize");
}

/// Loops calling a pinned tiny closure actually kernelize (pins the
/// CallKernel tier — the whole region rejects if the call can't fuse).
#[test]
fn closure_call_loops_get_kernels() {
    fn count(p: &FuncProto) -> usize {
        let mut n = p.kernels.len();
        for c in &p.consts {
            if let Const::Func(f) = c {
                n += count(f);
            }
        }
        n
    }
    for src in [
        "{ function adder(n) { return function (x) { return x + n; }; } const f = adder(5); let s = 0; for (let i = 0; i < 10; i++) s = f(s) - 4; s; }",
        "{ const inc = x => x + 1; const dbl = x => x * 2; let s = 0; for (let i = 0; i < 10; i++) { s = dbl(inc(s)); } s; }",
    ] {
        let proto = compile_script(src).expect("compiles");
        assert!(
            count(&proto) >= 1,
            "closure-call loop must kernelize in {src:?}"
        );
    }
}

/// Math-using loops actually kernelize (pins v3 eligibility).
#[test]
fn math_loops_get_kernels() {
    let proto = compile_script(
        "function f(n) { let s = 0; for (let i = 0; i < n; i++) { s += Math.max(Math.abs(i - 5), 1) * Math.PI; } return s; }",
    )
    .expect("compiles");
    fn count(p: &FuncProto) -> usize {
        let mut n = p.kernels.len();
        for c in &p.consts {
            if let Const::Func(f) = c {
                n += count(f);
            }
        }
        n
    }
    assert!(count(&proto) >= 1, "Math loop must kernelize");
}

/// Deterministic fuzz: generate random numeric loops (random arithmetic,
/// comparisons, short-circuits, breaks, and occasional type pollution to
/// force guard bails) and require kernel-on/off equivalence on every one.
#[test]
fn kernel_fuzz_differential() {
    // Tiny LCG — the test must be deterministic (fixed seed, no host RNG).
    let mut state: u64 = 0x2545F4914F6CDD1D;
    let mut rnd = move |n: u64| -> u64 {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (state >> 33) % n
    };

    for case in 0..300 {
        let nvars = 2 + rnd(3) as usize; // v0..v{n}
        let mut body = String::new();
        let stmts = 1 + rnd(5);
        for _ in 0..stmts {
            let v = rnd(nvars as u64);
            let w = rnd(nvars as u64);
            let konst = [0.0, 1.0, 2.5, -3.0, 7.0, 0.1, 1e9][rnd(7) as usize];
            let ops = ["+", "-", "*", "/", "%", "&", "|", "^", "<<", ">>", ">>>"];
            let op = ops[rnd(ops.len() as u64) as usize];
            match rnd(6) {
                0 => body.push_str(&format!("v{v} = v{v} {op} v{w};\n")),
                1 => body.push_str(&format!("v{v} = v{w} {op} {konst};\n")),
                2 => body.push_str(&format!("v{v} += i {op} {konst};\n")),
                3 => {
                    let cmps = ["<", "<=", ">", ">=", "===", "!=="];
                    let c = cmps[rnd(6) as usize];
                    body.push_str(&format!("if (v{v} {c} v{w}) v{v} = v{w} {op} i;\n"));
                }
                4 => body.push_str(&format!("v{v} = i % 2 ? v{w} : -v{v};\n")),
                _ => body.push_str(&format!("v{v} = (v{v} {op} i) || v{w};\n")),
            }
        }
        // A few cases break early or pollute a variable with a string to
        // exercise exits and guard bails.
        if case % 11 == 0 {
            body.push_str("if (i === 13) break;\n");
        }
        if case % 17 == 0 {
            body.push_str(&format!("if (i === 7) v{} = 'x';\n", rnd(nvars as u64)));
        }
        // Some cases carry a BOOLEAN variable: stored comparisons, negation,
        // use in conditions and arithmetic (differential must preserve
        // boolean-ness through write-back).
        if case % 4 == 0 {
            let v = rnd(nvars as u64);
            let w = rnd(nvars as u64);
            match rnd(3) {
                0 => body.push_str(&format!("bfz = v{v} < v{w};\n")),
                1 => body.push_str(&format!("bfz = !bfz; if (bfz) v{v} += 1;\n")),
                _ => body.push_str(&format!("v{v} += bfz; bfz = v{w} % 2 === 0;\n")),
            }
        }
        // Some cases route a value through a supported Math intrinsic.
        if case % 5 == 0 {
            let v = rnd(nvars as u64);
            let w = rnd(nvars as u64);
            let m = [
                "Math.abs(v{W})",
                "Math.max(v{W}, i)",
                "Math.min(v{W}, 10)",
                "Math.floor(v{W} / 3)",
                "Math.imul(v{W}, 7)",
                "Math.round(v{W} * 0.3)",
            ][rnd(6) as usize];
            body.push_str(&format!("v{v} = {};\n", m.replace("{W}", &w.to_string())));
        }
        // A third of the cases mix in dense-array reads/writes (in-bounds,
        // hole-adjacent, and occasionally out-of-bounds — all must bail or
        // fast-path to identical results).
        let use_array = case % 3 == 0;
        if use_array {
            let v = rnd(nvars as u64);
            match rnd(4) {
                0 => body.push_str(&format!("v{v} += arr[i % arr.length];\n")),
                1 => body.push_str(&format!("arr[i % arr.length] = v{v} + i;\n")),
                2 => body.push_str(&format!("v{v} = arr[i] === undefined ? 1 : arr[i];\n")),
                _ => body.push_str(&format!(
                    "arr[i % arr.length] += v{v}; v{v} = arr[(i + 1) % arr.length];\n"
                )),
            }
        }
        let decls: Vec<String> = (0..nvars)
            .map(|v| format!("let v{v} = {};", [0, 1, -1, 42][v % 4]))
            .collect();
        let prints: Vec<String> = (0..nvars).map(|v| format!("v{v}")).collect();
        let arr_decl = if use_array {
            match case % 9 {
                0 => "const arr = [3,,7,1];\n",         // holey
                3 => "const arr = [0.5, 2, 'k', 4];\n", // string element
                _ => "const arr = [2,4,6,8,10];\n",
            }
        } else {
            ""
        };
        let arr_print = if use_array { ", arr.join('|')" } else { "" };
        let bool_decl = if case % 4 == 0 {
            "let bfz = false; "
        } else {
            ""
        };
        let bool_print = if case % 4 == 0 {
            ", bfz, typeof bfz"
        } else {
            ""
        };
        let src = format!(
            "{}\n{bool_decl}{arr_decl}for (let i = 0; i < 25; i++) {{\n{body}}}\nconsole.log({}{arr_print}{bool_print});",
            decls.join(" "),
            prints.join(", ")
        );
        let with = run(&src, true);
        let without = run(&src, false);
        assert_eq!(with, without, "fuzz case {case} diverged:\n{src}");
    }
}

/// Kernels must not run under an op budget (exact per-op accounting), and the
/// budget must observe the SAME counts as the generic path.
#[test]
fn op_budget_identical_with_kernels() {
    for src in [
        "let s = 0; for (let i = 0; i < 100; i++) { s += i; }",
        // Call-heavy: function kernels must also be disabled under a budget.
        "const f = (a, b) => a - b; let s = 0; for (let i = 0; i < 40; i++) { s += f(i, 2 * i); }",
    ] {
        // Find the exact op count via a generous budget on a kernel-on engine.
        let mut probe = Engine::new();
        probe.vm.op_budget = Some(1_000_000);
        probe.eval(src).expect("runs");
        let used = 1_000_000 - probe.vm.op_budget.unwrap();

        // Exhaustion one op short must throw on BOTH compilations.
        for kernels in [true, false] {
            let proto = Rc::new(compile_script_kernels(src, kernels).expect("compiles"));
            let mut engine = Engine::new();
            engine.vm.op_budget = Some(used - 1);
            let func = engine.vm.make_closure(proto, Vec::new());
            let res = engine.vm.call(Value::Object(func), Value::Undefined, &[]);
            assert!(
                res.is_err(),
                "budget exhaustion must throw (kernels={kernels})"
            );
        }
    }
}

/// The cleanup/fusion pipeline actually produces the new superinstructions
/// (const-propagated K-forms, the fused loop-header test, and the fused
/// element-load accumulations) on the canonical shapes — pins the
/// masked-window round's dispatch counts.
#[test]
fn kernel_superinstructions_fire() {
    fn kernel_ops(src: &str) -> Vec<KOp> {
        fn collect(p: &FuncProto, out: &mut Vec<KOp>) {
            for k in &p.kernels {
                out.extend(k.code.iter().copied());
            }
            for c in &p.consts {
                if let Const::Func(f) = c {
                    collect(f, out);
                }
            }
        }
        let proto = compile_script(src).expect("compiles");
        let mut out = Vec::new();
        collect(&proto, &mut out);
        out
    }
    // `i < a.length` header: one fused LenBrCmp dispatch.
    let ops = kernel_ops(
        "function f(a) { let s = 0; for (let i = 0; i < a.length; i++) { s += a[i]; } return s; }",
    );
    assert!(
        ops.iter().any(|op| matches!(op, KOp::LenBrCmp { .. })),
        "length header must fuse: {ops:?}"
    );
    // `s += a[i]`: one fused LoadElemAdd dispatch.
    assert!(
        ops.iter().any(|op| matches!(op, KOp::LoadElemAdd { .. })),
        "element accumulation must fuse: {ops:?}"
    );
    // Constant operands reach the immediate forms: no materialized `Const`
    // feeding an `Arith`/`BrCmp` survives in the canonical modular loop.
    let ops = kernel_ops(
        "function f(n) { let s = 0; for (let i = 0; i < n; i++) { s += (i * 7919) % 10007; } return s; }",
    );
    assert!(
        ops.iter()
            .any(|op| matches!(op, KOp::ArithK { .. } | KOp::ArithKAdd { .. })),
        "constant arithmetic must use K-forms: {ops:?}"
    );
    assert!(
        !ops.iter().any(|op| matches!(op, KOp::Const { .. })),
        "no stranded Const feeding const-propagated ops: {ops:?}"
    );
}

/// The masked-window executors run kernels correctly at the register-count
/// CAP boundary (KWIN registers is the translation limit; a body needing
/// more must decline and stay generic — never corrupt).
#[test]
fn kernel_register_cap() {
    // Many distinct live locals in one loop body push the register count up;
    // whether or not this kernelizes, the RESULT must be exact.
    let mut body = String::new();
    let mut sum = String::new();
    for i in 0..24 {
        body.push_str(&format!("let v{i} = i + {i}; "));
        sum.push_str(&format!("+ v{i} "));
    }
    let src = format!(
        "let s = 0; for (let i = 0; i < 100; i++) {{ {body} s = (s {sum}) % 1000003; }} console.log(s);"
    );
    let (threw_on, con_on, err_on) = run(&src, true);
    let (threw_off, con_off, err_off) = run(&src, false);
    assert_eq!(
        (threw_on, &con_on, &err_on),
        (threw_off, &con_off, &err_off),
        "cap-boundary loop must behave identically"
    );
}

/// The canonical charCodeAt scan loop actually kernelizes with the
/// pinned-string ops (pins the string tier).
#[test]
fn char_code_loops_get_kernels() {
    fn kernel_ops(src: &str) -> Vec<KOp> {
        fn collect(p: &FuncProto, out: &mut Vec<KOp>) {
            for k in &p.kernels {
                out.extend(k.code.iter().copied());
            }
            for c in &p.consts {
                if let Const::Func(f) = c {
                    collect(f, out);
                }
            }
        }
        let proto = compile_script(src).expect("compiles");
        let mut out = Vec::new();
        collect(&proto, &mut out);
        out
    }
    let ops = kernel_ops(
        "function f(s) { let h = 0; for (let i = 0; i < s.length; i++) { h = (h * 31 + s.charCodeAt(i)) % 1000000007; } return h; }",
    );
    assert!(
        ops.iter().any(|op| matches!(op, KOp::CharCodeAt { .. })),
        "charCodeAt scan must kernelize: {ops:?}"
    );
    assert!(
        ops.iter().any(|op| matches!(op, KOp::StrLen { .. })),
        "string length must use StrLen: {ops:?}"
    );
}
