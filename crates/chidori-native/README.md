# chidori-native

Template machine code for `chidori-js` numeric kernels: a safe emitter
(`asm.rs`, `a64.rs`), a safe checker (`check.rs`) that must accept every
buffer, and the one small `unsafe` loader (`load.rs`). See `src/lib.rs` for
the design and the safety argument.

## Testing

`cargo test --release -p chidori-native` runs, among others:

- `tests/fuzz.rs`: checker-accepted programs (emitter output, byte-level
  mutants, truncations, random bytes) run natively through the loader and on
  our own emulator of the template set (`src/emu.rs`, the semantics the
  tier's correctness proofs use; driven through `tests/x86_common`); both must agree.
- `tests/a64.rs`: the arm64 emitter against LLVM's assembler and an arm64
  emulator.
- `tests/x86_model.rs`, native half: the ELF wrapper used by the oracle below,
  run natively and compared with the emulator and the loader.

### Formal x86 model oracle

A third, independent x86-64 oracle: the executable formal x86 model from
Anthropic's Rattle research repository (`x86-model`, Lean 4, Apache-2.0),
whose `x86-run` runs a Linux ELF on the model. Nothing from it is vendored
here; the test only executes the built runner.

```sh
# Once: Lean at the version in x86-model/lean-toolchain (elan, or the
# release tarball), then build only the runner (~15 min on 4 cores,
# ~0.5 GB of build output; the model directory must be writable).
(cd /path/to/x86-model/x86-run && lake build x86-run)

X86_RUN=/path/to/x86-model/x86-run/.lake/build/bin/x86-run \
  cargo test --release -p chidori-native --test x86_model -- --ignored --nocapture
# or: crates/chidori-native/tests/x86_model.sh /path/to/x86-model
```

`ORACLE_CASES` (default 4000; about 30 s), `ORACLE_BATCH` (cases per ELF,
100), `ORACLE_SEED` and `ORACLE_JOBS` (parallel runs, 2) tune it. Needs x86-64
Linux 6.7 or later.

What it does: generates checker-accepted buffers (emitter programs, and
accepted mutants, prefixes and random byte strings), wraps each batch in a
minimal static ELF whose driver calls each buffer the way the loader does
(`rdi` = window, `rsi` = poll budget, `edx` = entry, return address on the
stack), with known start values in `rax`, both 128-bit `xmm0`/`xmm1` and the
flags. The window ends at a page with nothing mapped after it, and buffers are
separated by `int3`. After each call the driver writes `rax`, `rsi`, the
arithmetic flags, `xmm0`, `xmm1` and the window. The ELF runs natively and on
`x86-run`: the outputs must be identical bit for bit, NaN payloads and upper
`xmm` lanes included. Both are also compared with our emulator (low lanes,
any NaN equals any NaN) and, for programs that read no leftover register,
with `Unit::run` in process.

What it does not cover: only the template set and the generator's shapes
(window of 6 slots, budgets 1..=40, entries 0..=3); it says nothing about
the arm64 checker, about code the checker rejects, or about the loader's
mapping and W^X handling beyond what the native in-process comparison
exercises. MXCSR is left at Linux's default (round to nearest, exceptions
masked). The model is tested against hardware rather than proved to match
it, so agreement is evidence, not proof; and `x86-run` is not a sandbox (the
ELFs here make only `write` and `exit`).
