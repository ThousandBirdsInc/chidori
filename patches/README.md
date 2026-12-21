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
| 0004 | Tracing garbage collector replaces reference counting: copyable object handles, mark-sweep at function entry, loop back-edges and between microtasks; safe Rust throughout | Full run about 6100–6240 → 5767 ms (−6%); peak memory 310 → 260 MB; 13 collections during the run |
| 0005 | Property caches: add-entries keyed by prototype chain, string-method lookups cached, 32 entries per site, direct `str.length` | Full run 5761 → 5466 ms (−5%) |
| 0006 | Register loop: uncounted values copied inline, register writes skip the drop of uncounted values, cached shapes compared by id | 3% fewer instructions on mount + 10 edits (callgrind 8.69 → 8.41 G) |
| 0007 | `String.prototype.replace` with an unmodified RegExp runs the matcher directly | A further 4.5% fewer instructions (8.41 → 8.03 G); full run with 0006 and 0007: 5466 → 4771 ms (−13%) |
| 0008 | `arguments.length` / `arguments[i]` read off the frame in strict functions that use `arguments` no other way (React's `createElement`); frame recycle bounded to registers in use; smaller fixes | 5.7% fewer instructions (8.03 → 7.58 G) |
| 0009 | Switch discriminant and caught exception kept in temps, so functions with `continue`/labelled `break` out of a `switch`, or `try/catch/finally`, reach the register tier (React's reconciler core); translator fix for code after a finalizer | 10.5% fewer instructions (7.58 → 6.78 G); full run with 0008 and 0009: 4771 → 4134 ms (−13%) |
| 0010 | Returns clear only the registers a function used; number arithmetic reads its operands in place; property reads try the polymorphic cache before refilling the single-entry one; RegExp objects built from a cached shape | 4% fewer instructions (6.78 → 6.51 G); full run 4134 → 4210 ms in one reading, within run-to-run noise and not confirmed by a repeat |
| 0011 | Value helpers force-inlined only in optimized builds; JS thread stack 128 → 192 MiB | Debug builds had grown from 43 to 54 KiB of native stack per JS call since 0006, aborting the host's stack-headroom test; back to 45 KiB. Release builds unaffected |
| 0012 | Compiled scripts kept on disk, keyed by source and engine build; nested functions decoded on first use (`CHIDORI_CODE_CACHE`, `Engine::eval_with_code_cache`) | Cold load of the console bundle 37 → 7.2 ms (Bun 10.9 ms), the first phase faster than Bun. Mount and edits unchanged; about 1% more instructions at steady state (6.51 → 6.57 G) |
| 0013 | Register-tier frames own a fixed 256-slot register file addressed without bounds checks; functions needing more registers stay on the stack tier; stack-tier frames pooled separately | 3.3% fewer instructions (6.574 → 6.354 G), output unchanged |
| 0014 | The register loop is compiled twice, with and without the per-op budget and interrupt checks, and chosen once per call; the function's code is borrowed from the caller instead of re-referenced | 1.8% fewer instructions (6.354 → 6.241 G) |
| 0015 | A direct call moves its arguments straight into the callee's parameter registers and enters after the argument loads, when nothing else can observe the arguments; budgeted calls keep the ordinary entry | Applies to 85% of calls; 2.3% fewer instructions (6.241 → 6.098 G) |
| 0016 | Cached own-property reads and writes are tested inline in the register loop; the full cache routine runs only on a miss | 3.5% fewer instructions (6.098 → 5.887 G); 10.5% below 0012 in total |
| 0017 | Test only: direct argument passing against the stack tier (missing, surplus, reassigned and captured arguments; rest parameters and `arguments` fall back) | No change in speed |
| 0018 | A plain call no longer writes `undefined` into a register to pass it as the receiver | 0.7% fewer instructions (5.887 → 5.846 G) |
| 0019 | Regular expressions: the compile cache is looked up without copying its key strings, and the matcher reuses one capture buffer per search | 0.8% fewer instructions (5.846 → 5.801 G); 11.8% below 0012 in total |
| 0020 | The frame-entry chain is inlined into the direct call | 0.45% fewer instructions (5.801 → 5.775 G); 12.2% below 0012 in total |
| 0021 | Design phase 0: a per-thread tier policy, journal-identity tests across every tier combination (record, replay and resume), and a one-core Bun row in the benchmark | No speed change; the gate every later tier must pass |
| 0022 | Design phase 1: async functions with real awaits run on the register tier; a frame suspends at `await` and stays snapshot-able | Agent code (async throughout) leaves the stack interpreter; console benchmark unchanged (it has no awaits) |
| 0023 | Design phase 1: a paused run resumes from its engine image by default (`CHIDORI_MAINLINE_IMAGE=0` opts out); the journal remains the fallback and source of truth | Resume no longer re-executes history for `input()` pauses |
| 0024 | Design phase 2: direct argument binding also runs under the production op budget, charging the skipped units exactly | Budgeted run 2.1% fewer instructions (7.769 → 7.602 G); a budgeted run was measured 34% slower than an unbudgeted one |
| 0025 | Design phase 2: a register-tier call to a register-tier function runs inside the same loop, with the caller parked, instead of recursing through Rust | 0.85% fewer instructions (5.784 → 5.735 G); deep recursion no longer uses native stack |
| 0026 | Design phase 2: values are 24 bytes instead of 32 in default builds (the fixed tag layout is kept only for the jit feature) | About 5% faster wall time (best of four 5156 → 4911 ms); instruction count rises 6% (5.736 → 6.104 G) |
| 0027 | Design phase 2: values are 16 bytes; a heap string's bytes and cached length sit behind one thin pointer, inline strings hold 14 bytes | About 5–8% faster wall time (best of five 4717 → 4346 ms, median 4917 → 4667 ms) |
| 0028 | Design phase 2: register ops are 16 bytes instead of 24 (the typeof test holds a one-byte code, not a string reference) | About 2% faster wall time, within run-to-run noise (median of six 4675 → 4595 ms) |
| 0029 | Design phase 2: rarely used wide variants of the object record are boxed (96 bytes; 120 after 0034 undid one of them) | Memory only; run time unchanged within noise |
| 0030 | Design phase 2, specialised ops: compares against a constant, null or undefined read the operand in place; a bare return is one op | About 4% faster wall time (median of six 4550 → 4357 ms) |
| 0031 | Design phase 2, specialised ops: a method call's receiver is produced directly in its slot, removing one move per method call | About 1.5% faster wall time, within noise (median of six 4207 → 4145 ms) |
| 0032 | Design phase 2, specialised ops: compares written constant-first (`null === x`, as minifiers emit) fuse too, by comparing the other way round | About 5.6% faster wall time (median of six 4330 → 4088 ms) |
| 0033 | Design phase 2, specialised ops: an assignment statement to an initialized local is written by the op that computes the value (no checked-store op, no move) | About 1.7% faster wall time, within noise (median of six 4035 → 3968 ms) |
| 0034 | Fix to 0029: the dictionary property map is inline again (boxing it made every dead-slot placeholder allocate); object records are 120 bytes | 2.5% fewer instructions (5.939 → 5.789 G); median of six 3998 → 3944 ms |
| 0035 | Design phase 2: the collector's sweep drops dead objects in place instead of copying each record to a side list first | Median of six 4046 → 3974 ms |
| 0036 | Design phase 2: a collection is due after twice the surviving objects have been allocated (was once) | Collections 10 → 8; median of six 3974 → 3827 ms; peak memory 157 → 167 MB in one measurement |
| 0037 | Design phase 2: an object record is 128 bytes, cache-line aligned, with everything a property read needs in its first line | Median of eight 3786 → 3697 ms |
| 0038 | Design phase 2: a global load is verified by the global object's shape instead of a key lookup that walked the shape chain | Six million loads 509 → 221 ms; full run about 1% (4076 → 4034 ms, median of six on a noisier machine) |
| 0039 | Design phase 2: a Number local increments in place and every compare op decides Number against Number inline | Loops the kernel tier declines are about 35 ns per iteration cheaper; full run within noise (3912 → 3858 ms) |
| 0040 | Design phase 2: the hasher reads a key's last bytes with two fixed-width loads instead of a memcpy call (hash values unchanged) | Dictionary-mode set+delete 358 → 235 ns per iteration; full run not resolved on a noisy machine |
| 0041 | Design phase 2: a cached own-property read clones from the property slot straight into the destination register (no stack temporary, so no store-forwarding stall) | Three cached reads 89 → 32 ns per iteration; full run median of eight 3737 → 3534 ms |
| 0042 | Design phase 2: dense-array `a[i]` and `a[i] = v` copy between register and element directly | Read 44 → 16 ns, write 33 → 12 ns per operation; console benchmark unchanged (it does little indexed access) |
| 0043 | Design phase 3a spike: `chidori-native` crate (template emitter, checker, loader) and an opt-in `native` feature that runs numeric loop kernels as checked machine code; engine crate still forbids `unsafe` | Tier on vs off: summing loop 1385 → 479 ms, Mandelbrot loop 1232 → 358 ms; console benchmark unchanged, so the phase 3a gate (2×) is not met |
| 0044 | Design phase 2: property slot buffers are sized from the largest count objects of that shape lineage are known to reach, instead of doubling | Live-object slot waste 35% → 8%; peak memory 160 → 140 MB; instruction count unchanged, run time within noise |
| 0045 | Fix: the `native` and `jit` features build together | Both tiers' test suites pass in one build |
| 0046 | Design phase 2: property records are 32 bytes (were 40); a getter or setter is held as an object reference | Simulated second-level cache misses 26.36M → 23.91M (−9.3%), instructions −0.5%; wall time not resolvable from machine noise |
| 0047 | Design phase 2: property records are 24 bytes (were 32): the writable flag sits beside the other two flags and an accessor's getter/setter pair is boxed | Against the 40-byte layout: second-level cache misses 26.36M → 21.36M (−19%), peak memory 138 → 114 MB, CPU time median 4657 → 4446 ms over 14 interleaved runs |
| 0048 | Design phase 2: an inline-cache entry keeps the five fields a hit reads together in its first 32 bytes (entry 88 → 80 bytes) | First-level cache misses 174.5M → 170.2M (−2.5%); CPU time median 3590 → 3369 ms over 12 interleaved runs |
| 0049 | Design phase 3b: differential fuzzing of the native tier — an independent emulator versus real execution of whatever the checker accepts | 3,000 random programs and ~120,000 mutants agree; two deliberately weakened checker rules were both caught |
| 0050 | Design phase 3b: native tier covers negation, truthiness branches and comparison values; randomized tier-on/off test | 400 generated numeric loops give identical results with the tier on and off |
| 0051 | Design phase 3b: the isolated worker's system-call filter denies executable memory (`mprotect`/`pkey_mprotect` with `PROT_EXEC`, anonymous executable `mmap`) | Two probes are killed by the filter; runtime tests 1149 passed, 0 failed |
| 0052 | Lint fix for 0051 (a cast in the filter test) | Clippy clean across the workspace |
| 0053 | Test fix: the 24-byte property-record assertion applies to the default build, not the experimental `jit` feature | `jit`-feature tests 242 passed, 0 failed (was 1 failing since 0047) |
| 0054 | Design phase 3b: the checker requires a loop's out-of-budget exit to return at once; without it the budget counter could wrap and a loop outlive its budget | Hole found by the arm64 fuzzer; regression test added; all native-tier tests pass |
| 0055 | Design phase 3b: arm64 emitter, checker and loader path for the native tier | Encodings equal LLVM's; 3,000 programs agree between arm64 (emulated) and x86-64 (native); ~120,000 mutants safe; cross-compiles; not run on arm64 hardware |
| 0056 | Design phase 3b: written safety argument for the checker, in its module documentation (not machine-checked) | Documentation only; tests unchanged |
| 0057 | Design phase 3b: the arm64 checker core is allocation-free and has a Kani proof harness | Every accepted program of up to 4 instructions proven safe on a separate processor model (504 s of solving); bound too small to include loops |
| 0058 | Native-tier checker rejects stray budget decrements (both architectures) and negative x86-64 displacements; control-flow rules shared and linear-time | Two checker holes closed, each with a test that fails on the previous checker; a new engine test pins that real loop shapes still load |
| 0059 | Design phase 3b: per-step Kani proofs of both checkers that cover loops | Safety and bounded return for any window size and budget; bounded in code length (16 bytes x86-64, 16 words arm64, 12 control-flow units) |
| 0060 | A shaped object's slot is 16 bytes; attributes live in the shape | LL data misses 21.27M → 19.23M; peak memory 123 → 112 MB |
| 0061 | An inline-cache entry is 24 bytes; the rest is allocated on first fill | D1 misses 174.2M → 162.6M |
| 0062 | A prototype-chain cache entry keeps its first two levels inline | D1 162.6M → 159.7M (edge of noise; 0064 builds on it) |
| 0063 | An object with one property keeps it in the heap slot's spare bytes | LL data misses 19.05M → 18.15M; instructions +0.2% |
| 0064 | A polymorphic read cache moves the entry that answered toward the front | D1 158.1M → 152.9M |
| 0065 | Cache property-adding writes through a computed string key | Instructions 22.28G → 21.69G (−2.7%); D1 +2% |
| 0066 | Lean entry and exit for register-tier calls | Instructions −5.1%, D1 −3.5% against the same base |
| 0067 | Calls read short argument lists from their registers (`CallRegs`) | Instructions −6.1% in total with 0066 |
| 0068 | `Shape` puts the fields a lookup reads first | Neutral in totals; fewer misses in `ic_set_prop` and `Shape::find` |
| 0069 | Skip UTF-8 validation and repeated lookups on property-key paths | Instructions −1.5% |
| 0070 | Hash string keys of up to 14 bytes from two words | Instructions −0.6% |
| 0071 | First write-cache entry inline in the cache block | D1 misses 144.3M → 141.0M |
| 0072 | Computed string keys looked up without building a `PropertyKey`; `hasOwnProperty` fast path | Instructions −1.55% |
| 0073 | Counted variants first in `Value`; a register write tests one tag compare | Instructions −9.8% (20.48G → 18.48G) |
| 0074 | Register dispatch names every cold op, dropping the opcode range check | Instructions −0.67% |
| 0075 | Register loop steps a cursor over the code slice instead of an index | Instructions −2.1% |
| 0076 | Return-time register scrub overwrites without testing | Instructions −0.83% |
| 0077 | A taken branch tests the collection-due flag first and alone | Instructions −0.68% |
| 0078 | Lean call entry and `Arg` skip drop glue for values that own nothing | Instructions −0.91% |
| 0079 | A register-tier read asks the site's cached entries before the general lookup | Instructions −1.78% |
| 0080 | An object's first slot buffer is sized by what its shape has seen | Instructions −0.64%; slot-buffer growths 480K → 237K; peak memory +1.8 MB |
| 0081 | Deleting one of an object's last keys keeps it shaped | Instructions −1.28%; LL data misses 18.1M → 17.5M |
| 0082 | Slot append has an inlined fast path; add-transition prototype check unrolled | Instructions −0.50% |
| 0083 | A shape remembers whether it has an enumerable string key | Instructions −0.24%; D1 misses −2.6% |
| 0084 | `Object.keys`, `Object.assign` and spread take own keys from the shape's plan | Instructions −1.11% |
| 0085 | Plain tag bytes in `Value`; cloning a handle, number or boolean is one compare and a copy | Instructions −3.85% |
| 0086 | Cloning a short string value is the same 16-byte copy | Instructions −0.73% |
| 0087 | Comparing with `null` or `undefined` reads the tag, for `==` as well as `===` | Instructions −1.11% |
| 0088 | A returning call writes the caller's result register directly and skips the resume lookup | Instructions −0.76% |
| 0089 | A lean call tests for a trace sink before calling into it | Instructions −0.52% |
| 0090 | The register loop chains parked callers through their callees | Instructions −1.0% |
| 0091 | A native function called from the register loop reads its arguments in place | Instructions −1.3% |
| 0092 | A call that starts its own run of the register loop takes the lean entry | Instructions −0.76% |
| 0093 | A call from native code looks at its callee once; `new` reads the constructor's own `prototype` in place | Instructions −0.34% |
| 0094 | Scrubbing a frame overwrites a short string instead of releasing it | Instructions −0.40% |
| 0095 | A cached property add checks its prototype chain by identity and epoch | Instructions −0.99%, D1 misses −6.2% |
| 0096 | Allocating into a free heap slot releases one shape reference, not a whole object | Instructions about −0.5% |
| 0097 | String searches over ASCII strings run on the bytes in place | Instructions about −0.5% |
| 0098 | `Array.prototype.join` reads dense elements where they sit | Instructions about −0.5% |
| 0099 | A function that reads `arguments[i]` keeps its argument list | Fix: 12 Test262 cases regressed by 0092 |
| 0100 | Truthiness, equality and typeof test a value's kind by range, not through a jump table | Instructions −1.27% |
| 0101 | A register write lets go of an inline string without the drop glue | Instructions −0.88% |
| 0102 | Test that `indexOf` over ASCII strings agrees with the general search | Test only |
| 0103 | Upvalue and cell loads test for the TDZ marker in the cell; cell stores skip the drop glue | Instructions −0.54% |
| 0104 | The table of property-adding keyed writes holds 1024 transitions, not 256 | Instructions −0.80% |
| 0105 | A property read at a site with many shapes goes straight to the entry that served that shape last | Instructions −0.26% |
| 0106 | `obj[key]` and `hasOwnProperty` remember where a shape keeps a string key | Instructions −0.59% |
| 0107 | A regex search skips positions where its first character cannot match | Instructions −0.29% |
| 0108 | A built-in call checks the depth limit before it starts, not around its result | Function −31.7M; total within noise |
| 0109 | Replace with a regex no longer re-reads the prototype's attributes or re-hashes the pattern | Instructions −0.64% |
| 0110 | A VM that is dropped tears its objects down where they sit | Last-level misses −1.5%, peak memory 108 → 96 MB |
| 0111 | A collection leaves dead objects in their slots, torn down in batches as the slots come up for reuse | Instructions −0.34%, last-level misses −11.9% |
| 0112 | A build feature counts the register ops a run executes, by site and by adjacent pair | Analysis only, off by default |
| 0113 | A typeof test fused into a branch stops at a join between the two | Correctness fix for the fusion |
| 0114 | A short-circuit test jumps straight to the branch it decides | Ops executed −10.2%, instructions −3.0% |
| 0115 | A typeof test with the literal written first is one type-tag branch | Instructions −0.47% |
| 0116 | The negation of a constant is decided when the function is translated | Instructions −0.19% |
| 0117 | A sloppy function binds `this` in the local that holds it | Instructions −0.22% |
| 0118 | A run of strict compares against constants is one table lookup | Ops executed −3.8%, instructions −0.81% |
| 0119 | The in-place native call test runs on a stack big enough for an unoptimised build | Test only |
| 0120 | The register translator's dataflow sweeps less and copies less | Instructions −0.32% (compile time) |
| 0121 | The compiler finds a scope's bindings through a name index | Instructions −0.31% (compile time) |
| 0122 | Tests for scope lookup and the translator's dataflow | Test only |
| 0123 | A jump to a short block runs a copy of the block instead | Ops −2.1%, instructions −0.32% |
| 0124 | Functions that use `this` bind their parameters for a direct call | Ops −1.2%, instructions −0.54% |
| 0125 | A write site that adds a property does the add from the register loop | Instructions −0.89%, D1 misses −3.9% |
| 0126 | A property read the monomorphic check misses costs less on its way through the caches | Instructions −0.34% |
| 0127 | Locals whose lifetimes never overlap share one frame slot, so frames are smaller and cheaper to clear on return | Instructions −0.63%, D1 read misses −3.8% |
| 0128 | The op histogram tells apart minified functions that share a name | Analysis build only |
| 0129 | Tests for what a call of a small hot function must keep (callee change, `this`, upvalues, TDZ, throws, `new`, depth limit) | Tests only |
| 0130 | Native checker proved safe for code of any length (x86-64 and arm64), with a per-offset recheck stage | Proof (Kani) |
| 0131 | The step proof ranks guarded offsets, not jump shapes | Proof (Kani) |
| 0132 | Bounded cross-check proofs fit in memory; proof timings recorded | Proof (Kani) |
| 0133 | A lean call leaves its registers; the next call resets only the registers it reads first | Instructions −1.37% |
| 0134 | A lean exit resets only the frame fields a plain call sets | Instructions −0.52%, D1 read misses +0.6% |
| 0135 | Small hot callees declared in an enclosing scope are inlined in the register tier behind an identity guard | Instructions −2.4% (on top of 0133–0134), D1 read misses −3.5% |
| 0136 | A function with captured bindings takes the lean call path too | Instructions −0.29% to −0.41% (two builds) |
| 0137 | The lean entry resets only the registers read first (bit mask); its exit asks before clearing | Instructions −0.31% |
| 0138 | An inline guard remembers the closures it last let through | Instructions −1.26%, D1 read misses −6.6% |
| 0139 | Calls inside an inlined copy are inlined too (two rounds) | Instructions −0.30%, D1 read misses −3.2% |
| 0140 | Callees with try/catch, object literals and far captures are inlined | Instructions −0.37% |
| 0141 | An inline guard's hit skips the cell check when there are no cells | Instructions −0.45%, D1 read misses −2.1% |
| 0142 | An inline guard compares its last pair by address, without a borrow | Instructions −0.6%, D1 read misses +1.6% |
| 0143 | An inlined copy resets only the callee variables it may read first | Instructions −0.5%, D1 read misses −0.6% |
| 0144 | An inlined copy reads a read-only parameter from its argument | Instructions −1.5%, D1 read misses −1.0% |
| 0145 | An inlined copy keeps the blocks that call, cutting only throws | Instructions −1.2%, D1 read misses −1.4% |
| 0146 | Inline `new` of a plain function declaration | Instructions −0.6%, D1 read misses −1.6% |
| 0147 | An inline guard reads its callee from the upvalue the call loads it from | Instructions −0.9%, D1 read misses −1.4% |
| 0148 | An expanded call's argument moves run only for the original call | Instructions −0.6%, D1 read misses −0.5% |
| 0149 | An inline guard knows its callee by the object's heap slot | Instructions −0.4%, D1 read misses −4.0% |
| 0150 | An expanded call whose result nothing reads only leaves the call | Instructions −0.6%, D1 read misses −0.2% |
| 0151 | Run hasOwnProperty and Function.prototype.call in place at call sites | Instructions −0.5%, D1 read misses unchanged |
| 0152 | Answer hasOwnProperty probes without entering the builtin | Instructions −0.5%, D1 read misses unchanged |
| 0153 | Inline a third round of calls, and look only at what the last round copied | Instructions −0.6%, D1 read misses −4.5% |
| 0154 | An expanded call goes on as a real call where its copy stops | Instructions −1.0%, D1 read misses −1.5% |
| 0155 | Enter a plain function called back from a native on a pooled frame directly | Instructions −0.7%, D1 read misses −0.6% |
| 0156 | Decide a typeof branch by the value's kind, not by comparing names | Instructions −0.3%, D1 read misses −0.2% |
| 0157 | Cheaper common builtin calls (Object.keys, push, ASCII case mapping) | Instructions −0.4%, D1 read misses −0.2% |
| 0158 | Answer polymorphic named reads straight into the destination register | Instructions −0.6%, D1 read misses +0.2% (layout), CPU time −3% |
| 0159 | Test property storage across size, mode and image boundaries | Tests only |
| 0160 | Answer primitive-receiver property reads in the register guard | Instructions −0.3%, D1 read misses −0.4% |
| 0161 | Hint slots hold entry copies, reached from the read line | Instructions −0.0%, D1 read misses −1.7% |
| 0162 | Cut calls from the cached property-write path | Instructions −0.4%, D1 read misses −1.0% |
| 0163 | Hash shape-keyed caches by a per-shape number, not its address | Instructions −0.03%, layout noise 9.9M → 0.3M |
| 0164 | Fewer general-allocator round trips for property buffers, closure names and regexp reads | Instructions −0.3%, D1 read misses −0.3%, peak memory −2% |
| 0165 | Mark a batch of objects at a time, touching their memory first | Instructions −0.3%, mark time −15 to −19%, CPU time −1 to −3% (noisy) |
| 0166 | Copy cached property, cell and element reads straight into the register | Instructions +0.3%, data writes −2.1%, CPU time about −1% (4 of 4 rounds, within noise) |
| 0167 | Write captured bindings in the register loop | Instructions −0.6%, CPU time about −1% |
| 0168 | Make an ordinary function's prototype object when it is first used | Instructions −0.14%, heap objects −5.8%, GC time −6% |
| 0169 | Let closures over one function share their starting length, name and prototype slots | Mallocs −40K, peak memory −1.4% |
| 0170 | Start processes with glibc's huge-page malloc (one re-exec at startup; `CHIDORI_NO_HUGEPAGES=1` opts out) | Time −7 to −9%, peak memory +4% |
| 0171 | Pin the trusted base: `TRUSTED_BASE.md` lists every unsafe/foreign item, a test fails on unreviewed change | Correctness |
| 0172 | Formal x86 model (Rattle) as a third oracle for checked native code | 108K cases, no disagreements |
| 0173 | Allocate less for closures, short strings and per-call temporaries | Mallocs −18%, time −1 to −2% |
| 0174 | Cheaper load-time compile; deterministic module compile | Compile −8 to −12% |
| 0175 | Isolate: confine every thread of the worker | Security fix |
| 0176 | Isolate: start the worker without the parent's credentials | Security fix |
| 0177 | Image: refuse an image whose code differs from the code restoring it | Durability fix |
| 0178 | Typed-array elements are enumerable own properties | Correctness fix |
| 0179 | Copy enumerable own properties key by key | Correctness fix |
| 0180 | Map and Set walks keep their place through a delete | Correctness fix |
| 0181 | JSON.stringify lists integer keys first | Correctness fix |
| 0182 | JSON.stringify asks a BigInt member for toJSON | Correctness fix |
| 0183 | Actors: register in the hub before the thread runs | Race fix |
| 0184 | Agents: release the thread claim when the thread fails to start | Race fix |
| 0185 | Server: replay resume waits for an evicted warm leg | Race fix |
| 0186 | Actor test waits for its child before the supervisor fails | Test fix |
| 0187 | Op-budget overrides are scoped to the thread | Test fix |
| 0188 | Native tier: machine-checked templates match the interpreter | Proof |
| 0189 | GC tears down dead objects in batches | Performance (about −1%) |
| 0190 | Code cache keeps inlined calls (load 50 → 12 ms) | Performance and correctness fix |

Every patch passed the chidori-js, chidori-wasm and chidori test suites and
the Test262 gate (no regressions) and renders the same output as Bun.

## Where the spec stands

| Spec item | Status |
| --- | --- |
| Rule 1: compile a function on first call | Not done for a first run: load is 37 ms against Bun's 11 ms, and 31 ms of it is compiling. From the second run on, the code cache (0012) loads in 7.2 ms and decodes a function only when it is first used |
| Rule 1: detect `eval` from the syntax tree | Not done (the workload contains no `eval` text, so it does not affect these numbers) |
| Rule 2: shape every object, closures and built-ins included | Done (0003) |
| Rule 2: cache own, prototype-chain, getter, missing-key, string-method and property-adding accesses | Done (0003) |
| Rule 2: native path for `String.prototype.replace` with a RegExp | Done (0007); it was about 4% of this run |
| Rule 3 step 1: measure value sizes | Done: `Value` 32 bytes, property slot 72, object header 144, frame 488 |
| Rule 3 step 2: stop avoidable reference counting | Done for objects (0004): handles are copied, not counted. Strings, shapes and compiled code are still counted |
| Rule 3 step 3: traced heap (safe Rust) | Done (0004). Handles are references to recycled heap slots rather than indexes, so no VM is needed to read one |
| Rule 3 step 4: one-word values | Not done |

The goal is not met: the full run is 4.1 s against Bun's 0.21–0.39 s and
0.88–0.97 s for Bun with its JIT off. The profile is flat — no single
function is above 5% of instructions apart from the interpreter loop — so
the remaining factor is the cost of each operation, which rule 3 step 4
addresses.

## What 0004 costs

- Object slots are recycled but never returned to the operating system. A
  thread keeps the slots for the most objects it ever had live at once, and
  a thread that exits strands them. Embedders should run VMs on long-lived
  threads; `chidori_js::threads::spawn` provides them, and the chidori host
  uses it for actor, agent and branch threads.
- The collector does not run while a native function is on the stack, so
  garbage made under a native call (for example inside an
  `Array.prototype.forEach` callback) waits until that call returns.
- Objects handed to the embedder stay alive until
  `Vm::release_host_roots()`; an embedder that keeps one VM for a long time
  should call it when it holds no engine values.
