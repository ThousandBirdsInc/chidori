# chidori-js performance patches

One file per engine change made against the performance spec (run the
console workload as fast as Bun), in order, each with its measured effect.
Numbers are medians from `crates/chidori-js/bench/bench.sh` on one machine;
"mount + edit" is the full run minus load.

| Patch | Change | Measured effect |
| --- | --- | --- |
| 0001 | Console-UI benchmark and `bench.sh` | Baseline: load 38 ms, full run 6451 ms (Bun 240 ms; Bun with its JIT off 930 ms) |
| 0002 | Cycle collector hashes addresses with one multiply instead of SipHash | Not isolated in wall time; removes 12–20% of instructions on allocation-heavy loops (callgrind) |
| 0003 | Every object shaped; shared closure layouts; polymorphic caches for prototype chains, getters, absent keys, non-plain receivers and property adds | Full run 6356 → about 6100–6240 ms (−3%); closure loop 2880 → 1906 ms; linked-node build 941 → 661 ms; constructor + method 796 → 547 ms; `Object.assign` / `Object.keys` about 7% slower |

Every patch passed the chidori-js, chidori-wasm and chidori test suites and
the Test262 gate (no regressions) and renders the same output as Bun.

## Where the spec stands

| Spec item | Status |
| --- | --- |
| Rule 1: compile a function on first call | Not done. Load is 37 ms here against Bun's 12 ms; compiling at load is most of the difference |
| Rule 1: detect `eval` from the syntax tree | Not done (the workload contains no `eval` text, so it does not affect these numbers) |
| Rule 2: shape every object, closures and built-ins included | Done (0003) |
| Rule 2: cache own, prototype-chain, getter, missing-key, string-method and property-adding accesses | Done (0003) |
| Rule 2: native path for `String.prototype.replace` with a RegExp | Not done; it is about 1% of this run |
| Rule 3 step 1: measure value sizes | Done: `Value` 32 bytes, property slot 72, object header 144, frame 488 |
| Rule 3 step 2: stop avoidable reference counting | Not done |
| Rule 3 step 3: traced heap (safe Rust, index handles) | Not done |
| Rule 3 step 4: one-word values | Not done |

The goal is not met: the full run is 6.2 s against Bun's 0.21 s and 0.88 s
for Bun with its JIT off. After 0003 the profile is flat — no single
function is above 5% of instructions apart from the interpreter loop — so
the remaining factor of seven is the cost of each operation, which is what
rule 3 steps 2–4 address. Garbage that forms cycles (every `function`
expression and its `prototype`, every DOM-style parent/child pair) is only
reclaimed at quiescence, so a long synchronous run grows to 310 MB here
against Bun's 98 MB; the traced heap is the fix for that as well.
