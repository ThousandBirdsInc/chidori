# Trusted base

Chidori's safety argument rests on the Rust compiler's checks for everything
except the items listed here. This file follows the idea, from verified
toolchains such as Anthropic's Rattle, that a build should *print the
assumptions it rests on*, so that a change to them cannot pass unnoticed.

The generated section below is pinned by the test
`crates/chidori-native/tests/trusted_base.rs`: CI fails if any `unsafe`
code, foreign block, global allocator, exported symbol, build script or a
crate's `unsafe_code` lint changes without this file changing with it. After
reviewing such a change, re-bless with

```sh
CHIDORI_BLESS_TRUSTED_BASE=1 cargo test -p chidori-native --test trusted_base
```

## What is trusted, by layer

- **The JavaScript engine (`chidori-js`)** has no `unsafe` in default builds
  (`forbid(unsafe_code)`, checked by the same test). Only the opt-in `jit`
  feature (not shipped) carries audited `unsafe`.
- **The native tier (`chidori-native`)**: machine code runs only after the
  checker (`check.rs`, safe Rust, machine-checked with Kani for code of any
  length) accepts it. The loader's `unsafe` (map, copy, protect, call, unmap)
  is trusted. The checker's model of the processor (the instruction subset it
  accepts) is trusted, and is cross-checked by an independent emulator in
  differential fuzzing.
- **OS isolation (`chidori` crate, `runtime/isolate/`)**: the `libc` calls that
  set resource limits, unshare the network namespace and install the
  sandbox (seccomp/Landlock on Linux, `sandbox_init` on macOS) are trusted, as
  is the kernel's enforcement of them.
- **Memory accounting (`mem_guard.rs`)**: a counting `GlobalAlloc` wrapper
  around the system allocator.
- **Startup**: the binary re-executes itself once with
  `GLIBC_TUNABLES=glibc.malloc.hugetlb=1` on Linux/glibc
  (`chidori-js/src/hugepage_malloc.rs`, safe Rust). This trusts glibc's
  tunable handling; opt out with `CHIDORI_NO_HUGEPAGES=1`.
- **Below Rust**: the Rust compiler and standard library, `libc`, the system
  allocator (glibc malloc), the operating system kernel and the processor. Third-party
  crates are trusted as built; `cargo deny`/advisory checks run in CI
  (`security.yml`).

## Assumptions about the environment

As in Rattle's threat model, nothing checks these at run time:

- No debugger is attached and no other process writes the process's memory
  (including through `/proc/<pid>/mem`).
- File descriptors 0, 1 and 2 are open at start; the isolate worker's frame
  protocol owns its stdout.
- The kernel implements the system calls the sandbox relies on as documented
  (Linux: seccomp-bpf, Landlock, namespaces, `setrlimit`).
- No hostile build files, caches or code-cache directories: a code cache
  (`CHIDORI_CODE_CACHE`) is trusted input to the engine's loader.

## Generated list

<!-- BEGIN GENERATED: trusted-base -->

Totals:

- build script: 1
- crate lint: 4
- extern block: 1
- global allocator: 4
- unsafe block: 30
- unsafe fn: 1
- unsafe fn pointer type: 1
- unsafe impl: 2

### `crates/chidori-js/benches/memory.rs`

- unsafe impl: `unsafe impl GlobalAlloc for TrackingAlloc {` `64642aff07c56d88`
- global allocator: `#[global_allocator] static ALLOC: TrackingAlloc = TrackingAlloc;` `6c714e079ced3ae6`

### `crates/chidori-js/build.rs`

- build script (runs at build time) `000eae72c0c44822`

### `crates/chidori-js/examples/run.rs`

- global allocator: `#[global_allocator] static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;` `235b8610ef865370`

### `crates/chidori-js/src/bin/chidori_js_jit.rs`

- global allocator: `#[global_allocator] static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;` `235b8610ef865370`

### `crates/chidori-js/src/jit.rs`

- unsafe fn pointer type: `type NativeFn = unsafe extern "C" fn(*mut f64, *const u8, *mut JitCtx) -> i64;` `71e13ba27375df07`
- unsafe block: `let (tag, payload) = unsafe {` `062c71b634aac0ee`
- unsafe block: `unsafe {` `7e8ec15a3578b90f`
- unsafe block: `unsafe {` `1c99f73e3adb48f4`
- unsafe fn: `unsafe fn ctx_parts<'a>(ctx: *mut JitCtx) -> (&'a mut JitCtx, &'a [crate::value::JsObject]…` `f97c1ed673bca884`
- unsafe block: `let (ctx, objs) = unsafe { ctx_parts(ctx) }` `a807cc089020ee89`
- unsafe block: `let (_, objs) = unsafe { ctx_parts(ctx) }` `f381a5508e15b3c9`
- unsafe block: `let (ctx, objs) = unsafe { ctx_parts(ctx) }` `a807cc089020ee89` (#2)
- unsafe block: `let (ctx, objs, proto) = unsafe {` `464766ea11a28b8a`
- unsafe block: `let (ctx, objs) = unsafe { ctx_parts(ctx) }` `a807cc089020ee89` (#3)
- unsafe block: `let entry: NativeFn = unsafe { std::mem::transmute(code) }` `7e8bc958f422f685`
- unsafe block: `let entry: NativeFn = unsafe { std::mem::transmute(code) }` `7e8bc958f422f685` (#2)

### `crates/chidori-js/src/lib.rs`

- crate lint: `#![cfg_attr(not(feature = "jit"), forbid(unsafe_code))]` `d4e174af35f3a883`
- crate lint: `#![cfg_attr(feature = "jit", deny(unsafe_code))]` `4dd67314eaa42bcb`

### `crates/chidori-js/src/value.rs`

- unsafe block: `return unsafe { std::str::from_utf8_unchecked(bytes) }` `dffa87de50fa9a08`

### `crates/chidori-kspec/src/lib.rs`

- crate lint: `#![forbid(unsafe_code)]` `1ac66e371b73deac`

### `crates/chidori-native/src/lib.rs`

- crate lint: `#![deny(unsafe_code)]` `be5a8b421668d4e0`

### `crates/chidori-native/src/load.rs`

- unsafe block: `let ptr = unsafe {` `bf207e6cdae4fa50`
- unsafe block: `unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), ptr.cast::<u8>(), code.len()) }` `da0e5a5b23a4de58`
- unsafe block: `if unsafe { libc::mprotect(ptr, map_len, libc::PROT_READ | libc::PROT_EXEC) }` `6e7513bcc815b764`
- unsafe block: `unsafe { libc::munmap(ptr, map_len) }` `ae7e75a121826048`
- unsafe block: `unsafe {` `776ad558b692f4f6`
- unsafe block: `unsafe { libc::munmap(self.ptr, self.map_len) }` `ef20f05298764578`

### `crates/chidori/src/main.rs`

- global allocator: `#[global_allocator] static GLOBAL: mem_guard::CountingAllocator = mem_guard::CountingAlloc…` `9d15e3c755418246`

### `crates/chidori/src/mem_guard.rs`

- unsafe impl: `unsafe impl GlobalAlloc for CountingAllocator {` `5757c466241fcbed`

### `crates/chidori/src/runtime/isolate/limits.rs`

- unsafe block: `let rc = unsafe { libc::setrlimit(resource, &rlim) }` `e78dd6bfaeedebda`
- unsafe block: `let rc = unsafe { libc::getrlimit(resource, &mut rlim) }` `1cc38a3347a4f288`

### `crates/chidori/src/runtime/isolate/sandbox.rs`

- unsafe block: `let rc = unsafe { libc::unshare(libc::CLONE_NEWNET) }` `ef9135d85e2f920e`
- extern block: `extern "C" {` `9967e9d600ffbab9`
- unsafe block: `let rc = unsafe { sandbox_init(profile.as_ptr(), 0, &mut err_ptr) }` `57da98d6051f79a6`
- unsafe block: `let msg = unsafe { CStr::from_ptr(err_ptr) }` `552dcb60fc9dd9ca`
- unsafe block: `unsafe { sandbox_free_error(err_ptr) }` `0c98050e366349c1`

### `crates/chidori/src/runtime/isolate/supervisor.rs`

- unsafe block: `unsafe {` `1397ec187ff1c967`

### `crates/chidori/src/runtime/isolate/worker.rs`

- unsafe block: `let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) }` `3525044ae56dee5a`
- unsafe block: `let fd = unsafe {` `f3b4ba56868c853c`
- unsafe block: `unsafe { libc::close(fd) }` `b732320256175300`
- unsafe block: `let p = unsafe {` `30180ac547f1d125`
- unsafe block: `unsafe { libc::mprotect(p, 4096, libc::PROT_READ | libc::PROT_EXEC) }` `456479b29d3bccfc`

### `crates/chidori/src/runtime/rust_engine.rs`

- unsafe block: `(unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) }` `b2b32ff525178a0a`

<!-- END GENERATED: trusted-base -->
