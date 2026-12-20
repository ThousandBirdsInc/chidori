#!/bin/sh
# Run the formal x86 model oracle (tests/x86_model.rs) against x86-run from
# Anthropic's Rattle repository (x86-model, Apache-2.0).
#
#   crates/chidori-native/tests/x86_model.sh /path/to/rattle/x86-model [cargo test args...]
#
# Builds x86-run with `lake` if it is not built yet (Lean from the model's
# `lean-toolchain` must be on PATH; about 15 minutes on four cores), then
# runs the ignored oracle test. Tune with ORACLE_CASES, ORACLE_BATCH,
# ORACLE_SEED and ORACLE_JOBS. Needs x86-64 Linux 6.7 or later and a C
# compiler. The model directory must be writable (lake builds in place).
set -eu
model=${1:?usage: $0 /path/to/x86-model [cargo test args...]}
shift
runner="$model/x86-run/.lake/build/bin/x86-run"
if [ ! -x "$runner" ]; then
    (cd "$model/x86-run" && lake build x86-run)
fi
X86_RUN=$(cd "$(dirname "$runner")" && pwd)/x86-run
export X86_RUN
exec cargo test --release -p chidori-native --test x86_model "$@" -- --ignored --nocapture
